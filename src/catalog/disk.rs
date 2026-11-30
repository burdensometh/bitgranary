use super::Manifest;
use crate::cursor::Retention;
use crate::wire::{Encoder, frame, read, sync_directory, unframe, write_new};
use crate::{Error, Generation, Result};
use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const CURRENT: &str = "CURRENT";
const STAGED_CURRENT: &str = "CURRENT.next";
const HEAD: [u8; 4] = *b"BGHD";
const MAX_HISTORY: usize = 65_536;

pub(super) struct Storage {
    root: PathBuf,
    artifacts: PathBuf,
    manifests: PathBuf,
    retentions: PathBuf,
    _lock: File,
}

impl Storage {
    fn lock(root: &Path) -> Result<File> {
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("LOCK"))?;
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(TryLockError::WouldBlock) => Err(Error::Busy),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn at_root(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let lock = Self::lock(&root)?;
        Ok(Self {
            artifacts: root.join("objects"),
            manifests: root.join("generations"),
            retentions: root.join("retentions"),
            root,
            _lock: lock,
        })
    }

    pub fn create(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let storage = Self::at_root(root)?;
        if storage.root.join(CURRENT).try_exists()?
            || storage.artifacts.try_exists()?
            || storage.manifests.try_exists()?
            || storage.retentions.try_exists()?
        {
            return Err(Error::invalid(
                "database location already contains database files",
            ));
        }
        fs::create_dir(&storage.artifacts)?;
        fs::create_dir(&storage.manifests)?;
        fs::create_dir(&storage.retentions)?;
        sync_directory(&storage.root)?;
        if let Some(parent) = storage.root.parent() {
            sync_directory(parent)?;
        }
        Ok(storage)
    }

    pub fn open(root: &Path) -> Result<Self> {
        let storage = Self::at_root(root)?;
        if !storage.artifacts.is_dir() || !storage.manifests.is_dir() {
            return Err(Error::corrupt("missing database directories"));
        }
        if !storage.retentions.try_exists()? {
            // Databases written before durable retentions gain the directory on open.
            fs::create_dir(&storage.retentions)?;
            storage.sync_root()?;
        }
        Ok(storage)
    }

    pub fn artifacts(&self) -> &Path {
        &self.artifacts
    }

    pub fn manifests(&self) -> &Path {
        &self.manifests
    }

    pub fn sync_artifacts(&self) -> Result<()> {
        sync_directory(&self.artifacts)?;
        Ok(())
    }

    pub fn sync_manifests(&self) -> Result<()> {
        sync_directory(&self.manifests)?;
        Ok(())
    }

    pub fn sync_root(&self) -> Result<()> {
        sync_directory(&self.root)?;
        Ok(())
    }

    pub fn read_head(&self) -> Result<Head> {
        Head::decode(&read(&self.root.join(CURRENT))?)
    }

    pub fn replace_head(&self, head: &Head) -> Result<()> {
        let staged = self.root.join(STAGED_CURRENT);
        let bytes = head.encode()?;
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&staged)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(staged, self.root.join(CURRENT))?;
        sync_directory(&self.root).map_err(|source| Error::CommitUncertain {
            generation: head.visible,
            source,
        })?;
        Ok(())
    }

    pub fn load_manifest(&self, generation: Generation) -> Result<Manifest> {
        let bytes = read(&self.manifests.join(manifest_name(generation)))?;
        let manifest = Manifest::decode(&bytes)?;
        if manifest.generation != generation {
            return Err(Error::corrupt(
                "manifest generation differs from its reference",
            ));
        }
        for files in &manifest.segments {
            for path in files.paths() {
                let file = self.artifacts.join(&path);
                if !file.metadata()?.is_file() {
                    return Err(Error::corrupt(format!(
                        "artifact {} is not a file",
                        path.display()
                    )));
                }
            }
        }
        Ok(manifest)
    }

    pub fn write_manifest(&self, manifest: &Manifest) -> Result<()> {
        let bytes = manifest.encode()?;
        let name = manifest_name(manifest.generation);
        write_new(&self.manifests.join(name), &bytes)?;
        self.sync_manifests()?;
        Ok(())
    }

    pub fn write_retention(&self, retention: &Retention) -> Result<()> {
        let bytes = retention.encode()?;
        let name = retention_name(retention.id());
        write_new(&self.retentions.join(name), &bytes)?;
        sync_directory(&self.retentions)?;
        Ok(())
    }

    pub fn remove_retention(&self, id: u64) -> Result<()> {
        match fs::remove_file(self.retentions.join(retention_name(id))) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        sync_directory(&self.retentions)?;
        Ok(())
    }

    pub fn retention_inventory(&self) -> Result<Vec<Retention>> {
        let mut retentions = Vec::new();
        for entry in fs::read_dir(&self.retentions)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(retention_id) else {
                continue;
            };
            let retention = Retention::decode(&read(&entry.path())?)?;
            if retention.id() != id {
                return Err(Error::corrupt(
                    "retention id differs from its file reference",
                ));
            }
            retentions.push(retention);
        }
        retentions.sort_unstable_by_key(|retention| retention.id());
        Ok(retentions)
    }

    pub fn object_inventory(&self) -> Result<Vec<StoredFile>> {
        inventory(&self.artifacts, object_generation)
    }

    pub fn manifest_inventory(&self) -> Result<Vec<StoredFile>> {
        inventory(&self.manifests, manifest_generation)
    }

    pub fn next_after(&self, visible: Generation) -> Result<Generation> {
        let mut highest = visible;
        for entry in self
            .manifest_inventory()?
            .into_iter()
            .chain(self.object_inventory()?)
        {
            highest = highest.max(entry.generation);
        }
        highest
            .checked_add(1)
            .ok_or_else(|| Error::invalid("generation space exhausted"))
    }
}

fn manifest_name(generation: Generation) -> String {
    format!("manifest-{generation:020}.v1")
}

fn manifest_generation(name: &str) -> Option<Generation> {
    let number = name.strip_prefix("manifest-")?.strip_suffix(".v1")?;
    parse_number(number, 20)
}

fn retention_name(id: u64) -> String {
    format!("retention-{id:020}.v1")
}

fn retention_id(name: &str) -> Option<u64> {
    let number = name.strip_prefix("retention-")?.strip_suffix(".v1")?;
    parse_number(number, 20).filter(|id| *id != 0)
}

fn object_generation(name: &str) -> Option<Generation> {
    let mut parts = name.strip_suffix(".v1")?.split('-');
    let kind = parts.next()?;
    let id = parse_number(parts.next()?, 20)?;
    let generation = parse_number(parts.next()?, 20)?;
    if id == 0 || generation == 0 {
        return None;
    }
    match kind {
        "segment" | "live" if parts.next().is_none() => Some(generation),
        "index" if parse_number(parts.next()?, 2).is_some() && parts.next().is_none() => {
            Some(generation)
        }
        _ => None,
    }
}

fn parse_number(number: &str, width: usize) -> Option<u64> {
    if number.len() != width || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

#[derive(Debug)]
pub(super) struct StoredFile {
    pub generation: Generation,
    pub name: PathBuf,
    pub bytes: u64,
}

fn inventory(
    root: &Path,
    get_generation: fn(&str) -> Option<Generation>,
) -> Result<Vec<StoredFile>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(generation) = name.to_str().and_then(get_generation) else {
            continue;
        };
        files.push(StoredFile {
            generation,
            name: PathBuf::from(name),
            bytes: entry.metadata()?.len(),
        });
    }
    files.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    Ok(files)
}

#[derive(Clone)]
pub(super) struct Head {
    pub visible: Generation,
    pub retained: BTreeSet<Generation>,
}

impl Head {
    pub fn initial() -> Self {
        Self {
            visible: 0,
            retained: BTreeSet::from([0]),
        }
    }

    pub fn advance(&self, generation: Generation) -> Result<Self> {
        if generation <= self.visible {
            return Err(Error::invalid("visible generation must advance"));
        }
        if self.retained.len() >= MAX_HISTORY {
            return Err(Error::invalid(
                "v1 generation history is full; collect old generations",
            ));
        }
        let mut head = self.clone();
        head.visible = generation;
        head.retained.insert(generation);
        Ok(head)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut output = Encoder::default();
        output.u64(self.visible);
        output.count(self.retained.len())?;
        for generation in &self.retained {
            output.u64(*generation);
        }
        frame(HEAD, output)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut input = unframe(bytes, HEAD, "CURRENT")?;
        let visible = input.u64()?;
        let count = input.count(MAX_HISTORY, 8)?;
        let mut retained = BTreeSet::new();
        for _ in 0..count {
            let generation = input.u64()?;
            if retained
                .last()
                .is_some_and(|previous| generation <= *previous)
            {
                return Err(input.error("unordered committed generation"));
            }
            retained.insert(generation);
        }
        if retained.last() != Some(&visible) {
            return Err(input.error("visible generation differs from committed history"));
        }
        input.finish()?;
        Ok(Self { visible, retained })
    }
}
