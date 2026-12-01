//! Self-contained export of one readable generation into a fresh database directory.
use super::disk::{Head, Storage, manifest_name};
use super::write::{Checkpoint, Fault};
use super::{Engine, Snapshot};
use crate::wire::{Encoder, frame, read, sync_directory, unframe, write_new};
use crate::{Error, Generation, Result, RowId};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// A completed or resumed export of exactly one source generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportReport {
    pub generation: Generation,
    pub next_row: RowId,
    pub segments: u64,
    pub objects: u64,
    pub bytes_written: u64,
}

/// Marks a target directory whose export has started but has not been finalized.
///
/// The marker is written and synchronized before any artifact is copied, so a
/// retry can tell its own incomplete output apart from an unrelated target.
pub(super) const MARKER: &str = "EXPORT";
const MARKER_STAGED: &str = "EXPORT.next";
const MARKER_MAGIC: [u8; 4] = *b"BGEX";

impl Engine {
    /// Copies one retained generation into `target` as an independent v1 database.
    ///
    /// The source snapshot is leased for the whole call, so appends and sweeps in
    /// this engine cannot reclaim the selected artifacts while they are copied.
    /// The target becomes openable only after its `CURRENT` head is published.
    pub fn export(
        &self,
        generation: Generation,
        target: impl AsRef<Path>,
        fault: Fault<'_>,
    ) -> Result<ExportReport> {
        let view = self.snapshot_at(generation)?;
        export_snapshot(&view, target.as_ref(), fault)
    }
}

fn export_snapshot(view: &Snapshot, target: &Path, fault: Fault<'_>) -> Result<ExportReport> {
    // Refuse to start from a generation whose structure or posting semantics do
    // not read cleanly, so a completed target is known to be a valid database.
    view.verify()?;
    let manifest = view.manifest();
    let generation = manifest.generation;
    prepare_target(target, generation)?;

    let storage = Storage::open(target)?;
    let source_root = view.artifacts();
    let target_root = target.join("objects");
    let mut bytes_written = 0;
    let mut objects = 0u64;
    for files in &manifest.segments {
        for name in files.paths() {
            copy_or_verify(
                &source_root.join(&name),
                &target_root.join(&name),
                &mut bytes_written,
            )?;
            objects += 1;
        }
    }
    let manifest_bytes = manifest.encode()?;
    let target_manifest = target.join("generations").join(manifest_name(generation));
    put_or_verify(&target_manifest, &manifest_bytes, &mut bytes_written)?;

    sync_directory(&target_root)?;
    sync_directory(&target.join("generations"))?;

    let desired = Head {
        visible: generation,
        retained: BTreeSet::from([generation]),
    };
    let published = match target.join("CURRENT").try_exists()? {
        true => {
            let head = storage.read_head()?;
            if head.visible != desired.visible || head.retained != desired.retained {
                return Err(Error::invalid(
                    "export target already contains a different database",
                ));
            }
            true
        }
        false => false,
    };
    if !published {
        fault.reach(Checkpoint::AfterArtifacts)?;
        fault.reach(Checkpoint::BeforePublish)?;
        storage.replace_head(&desired)?;
        fault.reach(Checkpoint::AfterPublish)?;
    }
    // The target is only openable from here on; the marker is now only cleanup.
    match fs::remove_file(target.join(MARKER)) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    sync_directory(target)?;
    Ok(ExportReport {
        generation,
        next_row: manifest.next_row,
        segments: manifest.segments.len() as u64,
        objects,
        bytes_written,
    })
}

/// Accepts a missing directory, an empty directory, or this export's own
/// partially written directory. Anything else is an existing target.
fn prepare_target(target: &Path, generation: Generation) -> Result<()> {
    if !target.try_exists()? {
        fs::create_dir_all(target)?;
    } else if !target.is_dir() {
        return Err(Error::invalid("export target is not a directory"));
    }
    let marker = target.join(MARKER);
    if marker.try_exists()? {
        let found = decode_marker(&read(&marker)?)?;
        if found != generation {
            return Err(Error::invalid(format!(
                "export target is an interrupted export of generation {found}"
            )));
        }
    } else {
        let mut reserved = false;
        for entry in fs::read_dir(target)? {
            let name = entry?.file_name();
            if name == MARKER_STAGED && !reserved {
                reserved = true;
                continue;
            }
            return Err(Error::invalid(format!(
                "export target already exists: {}",
                target.display()
            )));
        }
        install_marker(target, generation)?;
    }
    fs::create_dir_all(target.join("objects"))?;
    fs::create_dir_all(target.join("generations"))?;
    Ok(())
}

fn install_marker(target: &Path, generation: Generation) -> Result<()> {
    let staged = target.join(MARKER_STAGED);
    let bytes = encode_marker(generation)?;
    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staged)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&staged, target.join(MARKER))?;
    sync_directory(target)?;
    Ok(())
}

fn encode_marker(generation: Generation) -> Result<Vec<u8>> {
    let mut payload = Encoder::default();
    payload.u64(generation);
    frame(MARKER_MAGIC, payload)
}

fn decode_marker(bytes: &[u8]) -> Result<Generation> {
    let mut input = unframe(bytes, MARKER_MAGIC, "export marker")?;
    let generation = input.u64()?;
    input.finish()?;
    Ok(generation)
}

fn copy_or_verify(source: &Path, target: &Path, written: &mut u64) -> Result<()> {
    let bytes = read(source)?;
    put_or_verify(target, &bytes, written)
}

/// Creates the file with `create_new`, or confirms an existing retry copy is
/// byte-identical. Existing content is never replaced.
fn put_or_verify(path: &Path, bytes: &[u8], written: &mut u64) -> Result<()> {
    match fs::read(path) {
        Ok(existing) => {
            if existing != bytes {
                return Err(Error::invalid(format!(
                    "export target file {} differs from the source",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            write_new(path, bytes)?;
            *written = written.saturating_add(bytes.len() as u64);
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}
