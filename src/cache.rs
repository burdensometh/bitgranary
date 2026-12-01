//! Shared decoded-artifact cache for readers of one database.
//!
//! Every artifact in a v1 database is immutable: a segment page is identified by
//! its creating generation, a live mask by its revision generation and a column
//! index by its own generation and column ordinal. Those identities are the
//! cache keys, so views pinned at different generations always observe the
//! artifact version named by their own manifest. Entries are handed out as
//! `Arc`s, which means dropping a cursor or evicting an entry never invalidates
//! a reader that already holds it.

use crate::Result;
use crate::bitmap::{Bitmap, ColumnIndex};
use crate::segments::{
    ColumnData, ColumnPage, IndexFile, IndexFileRef, LiveFile, Schema, SegmentFiles, read_segment,
};
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Default upper bound for cached artifact bytes (64 MiB).
pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Environment variable consulted by [`CacheConfig::from_env`].
pub const CACHE_BYTES_ENV: &str = "BITGRANARY_CACHE_BYTES";

/// Configures the shared artifact cache.
///
/// The capacity is measured in encoded artifact bytes: a page, live mask or
/// index occupies the number of bytes it was read from disk with. A capacity of
/// zero disables caching while leaving results correct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// Maximum number of artifact bytes kept decoded in memory.
    pub max_bytes: usize,
}

impl CacheConfig {
    pub const fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }

    pub const fn with_capacity(max_bytes: usize) -> Self {
        Self { max_bytes }
    }

    pub const fn with_max_bytes(max_bytes: usize) -> Self {
        Self { max_bytes }
    }

    pub const fn disabled() -> Self {
        Self { max_bytes: 0 }
    }

    pub const fn max_bytes(self) -> usize {
        self.max_bytes
    }

    /// Reads `BITGRANARY_CACHE_BYTES`, falling back to the default capacity.
    pub fn from_env() -> Self {
        let max_bytes = env::var(CACHE_BYTES_ENV)
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(DEFAULT_CACHE_BYTES);
        Self { max_bytes }
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

impl From<usize> for CacheConfig {
    fn from(max_bytes: usize) -> Self {
        Self::new(max_bytes)
    }
}

/// Point-in-time counters for the shared cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Configured capacity in encoded artifact bytes.
    pub capacity_bytes: u64,
    /// Encoded bytes currently held in memory.
    pub used_bytes: u64,
    /// Number of cached artifacts.
    pub entries: u64,
    /// Lookups answered without reading or decoding the artifact.
    pub hits: u64,
    /// Lookups that had to load an artifact.
    pub misses: u64,
    /// Entries dropped to respect the capacity.
    pub evictions: u64,
}

impl CacheStats {
    pub fn bytes(&self) -> u64 {
        self.used_bytes
    }

    pub fn capacity(&self) -> u64 {
        self.capacity_bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    Segment {
        id: u64,
        generation: u64,
    },
    Live {
        id: u64,
        generation: u64,
    },
    Index {
        id: u64,
        generation: u64,
        column: u16,
    },
}

#[derive(Clone)]
enum Value {
    Page(Arc<ColumnPage>),
    Live(Arc<Bitmap>),
    Index(Arc<ColumnIndex>),
}

struct Entry {
    value: Value,
    bytes: u64,
    used: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<Key, Entry>,
    used_bytes: u64,
    clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl Inner {
    fn insert(&mut self, key: Key, value: Value, bytes: u64, capacity: u64) {
        if bytes > capacity {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        if let Some(previous) = self.entries.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(previous.bytes);
        }
        self.entries.insert(key, Entry { value, bytes, used });
        self.used_bytes += bytes;
        self.trim(capacity);
    }

    fn trim(&mut self, capacity: u64) {
        while self.used_bytes > capacity {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key);
            let Some(key) = victim else {
                break;
            };
            let Some(entry) = self.entries.remove(&key) else {
                break;
            };
            self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
            self.evictions += 1;
        }
    }
}

/// A capacity-bounded cache of decoded segment artifacts shared by all readers
/// of one database handle.
pub(crate) struct ArtifactCache {
    capacity: AtomicU64,
    inner: Mutex<Inner>,
}

impl ArtifactCache {
    pub fn new(config: CacheConfig) -> Self {
        Self {
            capacity: AtomicU64::new(config.max_bytes as u64),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Acquire) as usize
    }

    /// Replaces the capacity and immediately evicts least-recently-used entries
    /// that no longer fit. Evicted entries stay usable by any reader holding an
    /// `Arc` clone.
    pub fn set_capacity(&self, max_bytes: usize) {
        let capacity = max_bytes as u64;
        self.capacity.store(capacity, Ordering::Release);
        self.lock().trim(capacity);
    }

    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.used_bytes = 0;
    }

    pub fn stats(&self) -> CacheStats {
        let inner = self.lock();
        CacheStats {
            capacity_bytes: self.capacity.load(Ordering::Acquire),
            used_bytes: inner.used_bytes,
            entries: inner.entries.len() as u64,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }

    /// Looks up `key`, or builds and stores the artifact. Returns the value with
    /// the number of bytes actually read from disk (zero on a hit).
    ///
    /// The lock is never held across an artifact read, so parallel cursors can
    /// load different artifacts concurrently. A concurrent reader of the same
    /// absent artifact may decode it twice; the cache keeps whichever lands
    /// first and both readers get an equivalent `Arc`.
    fn fetch(
        &self,
        key: Key,
        build: impl FnOnce() -> Result<(Value, u64)>,
    ) -> Result<(Value, u64, bool)> {
        if let Some(value) = self.lookup(key) {
            return Ok((value, 0, true));
        }
        let (value, bytes) = build()?;
        let capacity = self.capacity.load(Ordering::Acquire);
        if capacity > 0 {
            let mut inner = self.lock();
            // Another reader may have inserted the same key while we decoded.
            if !inner.entries.contains_key(&key) {
                inner.insert(key, value.clone(), bytes, capacity);
            }
        }
        Ok((value, bytes, false))
    }

    fn lookup(&self, key: Key) -> Option<Value> {
        let mut inner = self.lock();
        let capacity = self.capacity.load(Ordering::Acquire);
        let tick = {
            inner.clock = inner.clock.wrapping_add(1);
            inner.clock
        };
        if capacity == 0 {
            // A disabled cache still reports readers' lookups as misses.
            inner.misses += 1;
            return None;
        }
        let value = inner.entries.get(&key).map(|entry| entry.value.clone());
        match value {
            Some(value) => {
                if let Some(entry) = inner.entries.get_mut(&key) {
                    entry.used = tick;
                }
                inner.hits += 1;
                Some(value)
            }
            None => {
                inner.misses += 1;
                None
            }
        }
    }

    pub fn page(
        &self,
        root: &Path,
        files: &SegmentFiles,
        schema: &Schema,
    ) -> Result<(Arc<ColumnPage>, u64, bool)> {
        let key = Key::Segment {
            id: files.id,
            generation: files.created,
        };
        let (value, bytes, hit) = self.fetch(key, || {
            let (page, bytes) = read_segment(root, files, schema)?;
            Ok((Value::Page(Arc::new(page)), bytes))
        })?;
        match value {
            Value::Page(page) => Ok((page, bytes, hit)),
            _ => unreachable!("segment key holds a page"),
        }
    }

    pub fn live(&self, root: &Path, files: &SegmentFiles) -> Result<(Arc<Bitmap>, u64, bool)> {
        let key = Key::Live {
            id: files.id,
            generation: files.live,
        };
        let (value, bytes, hit) = self.fetch(key, || {
            let (live, bytes) = LiveFile::read(root, files)?;
            Ok((Value::Live(Arc::new(live)), bytes))
        })?;
        match value {
            Value::Live(live) => Ok((live, bytes, hit)),
            _ => unreachable!("live key holds a bitmap"),
        }
    }

    pub fn index(
        &self,
        root: &Path,
        files: &SegmentFiles,
        reference: IndexFileRef,
        column: &ColumnData,
    ) -> Result<(Arc<ColumnIndex>, u64, bool)> {
        let key = Key::Index {
            id: files.id,
            generation: reference.generation,
            column: reference.column as u16,
        };
        let (value, bytes, hit) = self.fetch(key, || {
            let (index, bytes) = IndexFile::read(root, files, reference, column)?;
            Ok((Value::Index(Arc::new(index)), bytes))
        })?;
        match value {
            Value::Index(index) => Ok((index, bytes, hit)),
            _ => unreachable!("index key holds an index"),
        }
    }
}
