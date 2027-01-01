//! A best-effort file cache whose entries expire.

use std::{
    fmt::Write as _,
    fs, io,
    io::Write as _,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use sha2::{Digest, Sha256};

/// Ends the name of every entry, so cleanup can tell them from other files.
const ENTRY_SUFFIX: &str = ".phaze-cache";
/// Starts the name of an entry still being written.
const TEMPORARY_PREFIX: &str = ".phaze-tmp-";
/// Cleanup keeps entries at least this long, as a later run may use a longer window than this one.
const MIN_RETENTION: Duration = Duration::from_hours(24);

/// Values stored on disk, one file per key, and served while younger than the time-to-live.
///
/// Every failure is a miss or a skipped write, so a broken cache never fails a run.
#[derive(Debug, Clone)]
pub struct Cache {
    dir: PathBuf,
    ttl: Duration,
}

impl Cache {
    /// Cache in `dir`, which is created when first written. A zero `ttl` only writes.
    pub fn new(dir: impl Into<PathBuf>, ttl: Duration) -> Self {
        Self {
            dir: dir.into(),
            ttl,
        }
    }

    /// The value stored for `key`, if it hasn't expired.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.path(key);
        if age(&fs::metadata(&path).ok()?)? >= self.ttl {
            return None;
        }
        fs::read(path).ok()
    }

    /// Store `value` for `key`, replacing any earlier one.
    pub fn put(&self, key: &str, value: &[u8]) {
        // An entry that can't be written is only fetched again.
        let _ = self.write(key, value);
    }

    /// Delete entries older than both the time-to-live and a day, leaving other files alone.
    pub fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let retention = self.ttl.max(MIN_RETENTION);
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(is_entry)
                // Unlike `fs::metadata`, this doesn't follow symlinks.
                && entry.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && age(&metadata).is_some_and(|age| age > retention)
                })
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Keys can hold credentials, so only their hash reaches the disk.
    fn path(&self, key: &str) -> PathBuf {
        let mut name = String::new();
        for byte in Sha256::digest(key) {
            // Writing to a string can't fail.
            let _ = write!(name, "{byte:02x}");
        }
        name.push_str(ENTRY_SUFFIX);
        self.dir.join(name)
    }

    /// Rename a finished file into place, so another process never reads part of one.
    fn write(&self, key: &str, value: &[u8]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(TEMPORARY_PREFIX)
            .tempfile_in(&self.dir)?;
        temporary.write_all(value)?;
        temporary.persist(self.path(key))?;
        Ok(())
    }
}

/// How long ago a file was written; `None` when that appears to be in the future.
fn age(metadata: &fs::Metadata) -> Option<Duration> {
    SystemTime::now()
        .duration_since(metadata.modified().ok()?)
        .ok()
}

fn is_entry(name: &str) -> bool {
    name.starts_with(TEMPORARY_PREFIX)
        || name.strip_suffix(ENTRY_SUFFIX).is_some_and(|hash| {
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Decode the value cached for `key`, or fetch one and store it once it has decoded.
///
/// Without a cache this only fetches and decodes. A cached value that no longer decodes is fetched
/// again, and errors are never stored.
pub async fn cached<T, E>(
    cache: Option<&Cache>,
    key: &str,
    fetch: impl Future<Output = Result<Vec<u8>, E>>,
    decode: impl Fn(&[u8]) -> Result<T, E>,
) -> Result<T, E> {
    if let Some(value) = cache
        .and_then(|cache| cache.get(key))
        .and_then(|stored| decode(&stored).ok())
    {
        return Ok(value);
    }
    let fetched = fetch.await?;
    let value = decode(&fetched)?;
    if let Some(cache) = cache {
        cache.put(key, &fetched);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const TTL: Duration = Duration::from_mins(10);

    fn age_entry(path: &Path, modified: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(modified))
            .expect("set mtime");
    }

    fn ago(seconds: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(seconds)
    }

    #[test]
    fn serves_an_entry_until_it_expires() {
        let directory = tempfile::tempdir().expect("directory");
        let cache = Cache::new(directory.path().join("nested"), TTL);
        assert_eq!(cache.get("key"), None);
        cache.put("key", b"old");
        cache.put("key", b"value");
        assert_eq!(cache.get("key").as_deref(), Some(b"value".as_slice()));
        assert_eq!(cache.get("other"), None);
        age_entry(&cache.path("key"), ago(601));
        assert_eq!(cache.get("key"), None);
        age_entry(
            &cache.path("key"),
            SystemTime::now() + Duration::from_secs(60),
        );
        assert_eq!(cache.get("key"), None, "a future mtime is stale");
    }

    #[test]
    fn a_zero_ttl_writes_without_reading() {
        let directory = tempfile::tempdir().expect("directory");
        Cache::new(directory.path(), Duration::ZERO).put("key", b"value");
        assert_eq!(
            Cache::new(directory.path(), Duration::ZERO).get("key"),
            None
        );
        assert!(Cache::new(directory.path(), TTL).get("key").is_some());
    }

    #[test]
    fn keys_are_not_written_to_disk() {
        let directory = tempfile::tempdir().expect("directory");
        let cache = Cache::new(directory.path(), TTL);
        cache.put("key holding a secret", b"value");
        let names: Vec<_> = fs::read_dir(directory.path())
            .expect("directory")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let name = names[0].to_str().expect("UTF-8");
        assert!(is_entry(name) && !name.contains("secret"), "{name}");
    }

    #[test]
    fn an_unusable_directory_is_a_miss() {
        let file = tempfile::NamedTempFile::new().expect("file");
        let cache = Cache::new(file.path(), TTL);
        cache.put("key", b"value");
        cache.prune();
        assert_eq!(cache.get("key"), None);
    }

    #[test]
    fn cleanup_removes_only_old_entries() {
        let directory = tempfile::tempdir().expect("directory");
        let cache = Cache::new(directory.path(), TTL);
        for key in ["old", "recent"] {
            cache.put(key, b"value");
        }
        let leftover = directory.path().join(".phaze-tmp-abc");
        let unrelated = ["notes.txt", "data.phaze-cache", &"a".repeat(64)]
            .map(|name| directory.path().join(name));
        for path in unrelated.iter().chain([&leftover]) {
            fs::write(path, "keep").expect("file");
            age_entry(path, ago(90_000));
        }
        age_entry(&cache.path("old"), ago(90_000));
        age_entry(&cache.path("recent"), ago(80_000));
        cache.prune();
        assert!(!cache.path("old").exists());
        assert!(!leftover.exists());
        assert!(cache.path("recent").exists());
        assert!(unrelated.iter().all(|path| path.exists()));

        // A window longer than a day also lengthens how long entries are kept.
        age_entry(&cache.path("recent"), ago(90_000));
        Cache::new(directory.path(), Duration::from_secs(100_000)).prune();
        assert!(cache.path("recent").exists());
    }
}
