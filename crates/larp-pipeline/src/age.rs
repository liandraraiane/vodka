//! Entries no run has used for a while leave the content-addressed caches.
//!
//! A cache key covers everything a result depends on (the translator's own
//! source for shaders, the driver for pipeline blobs), so an update leaves
//! the previous results under keys no later run asks for. Nothing removed
//! them: a translator change or a driver update added a full new set of
//! entries beside the old one each time.
//!
//! An entry's modification time is its last use. A hit refreshes it
//! ([`read_marking_use`]) when it is older than [`MARK_AFTER`], so a file is
//! written at most once every few days however often it is read. A run then
//! removes, in the background, the entries of the content-addressed folders
//! ([`prune_unused`]) not used for `LARP_CACHE_MAX_AGE_DAYS` days (default
//! [`DEFAULT_MAX_AGE_DAYS`], `0` keeps everything). A removed entry that is
//! wanted again is a miss: it is made again, as after an update.
//!
//! Two times in each root's [`MARKER`] keep that from removing entries that
//! are still in use:
//! - when marking began there: until it has run for the whole age, an old
//!   time only says an entry was written long ago, not that it went unused
//!   (a valid entry first read after the removal started would go), so
//!   nothing is removed before then;
//! - the previous run's start: the age counts back from it, not from now, so
//!   a player who comes back after months keeps what that run used.
//!
//! Only `<root>/<2 hex digits>/<hex digits>` entries and the temporary files
//! of [`crate::Cache::store`] beside them are considered, so the marker, lists
//! and manifests kept under the same roots are never touched.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A hit refreshes an entry's time only when it is older than this.
pub const MARK_AFTER: Duration = Duration::from_secs(3 * 24 * 3600);
/// Unused entries older than this many days are removed by default.
pub const DEFAULT_MAX_AGE_DAYS: u64 = 30;
/// How long a run waits before it starts removing: its startup reads the
/// caches hardest.
const START_AFTER: Duration = Duration::from_secs(90);
/// Each root's record of when marking began and when the last run started.
pub const MARKER: &str = ".larp-cache-age";

/// The whole entry at `path`, refreshing its modification time first when
/// it is older than [`MARK_AFTER`]. The refresh is best effort: a cache on
/// read-only storage still reads.
pub fn read_marking_use(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)?;
    drop(file);
    mark_use(path, meta.modified().ok(), SystemTime::now());
    Ok(bytes)
}

/// Sets `path`'s modification time to `now` if `modified` is older than
/// [`MARK_AFTER`] (or unknown).
fn mark_use(path: &Path, modified: Option<SystemTime>, now: SystemTime) {
    let stale = modified.is_none_or(|m| now.duration_since(m).is_ok_and(|age| age >= MARK_AFTER));
    if stale {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_modified(now));
    }
}

/// `LARP_CACHE_MAX_AGE_DAYS`: `None` when unused entries are kept.
pub fn max_age_from_env() -> Option<Duration> {
    max_age(std::env::var("LARP_CACHE_MAX_AGE_DAYS").ok().as_deref())
}

fn max_age(value: Option<&str>) -> Option<Duration> {
    let days = match value.map(str::trim) {
        None | Some("") => DEFAULT_MAX_AGE_DAYS,
        Some(v) => match v.parse::<u64>() {
            Ok(days) => days,
            Err(_) => {
                tracing::warn!(
                    value = v,
                    "LARP_CACHE_MAX_AGE_DAYS: not a number of days, using {DEFAULT_MAX_AGE_DAYS}"
                );
                DEFAULT_MAX_AGE_DAYS
            }
        },
    };
    (days > 0).then(|| Duration::from_secs(days.saturating_mul(24 * 3600)))
}

/// What one removal pass over a root did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    /// Entries removed, and their bytes.
    pub removed: u64,
    pub removed_bytes: u64,
    /// Entries left because they were used recently.
    pub kept: u64,
    /// Entries that could not be checked or removed (in use, permissions).
    pub failed: u64,
}

fn hex(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What [`prune_unused`] did in one root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing removed: marking began at `since` and has not covered the
    /// whole age yet (`since` is now on a root's first run).
    Marking { since: SystemTime },
    /// Entries last used before `cutoff` were removed.
    Pruned { cutoff: SystemTime, pruned: Pruned },
}

/// The [`MARKER`] times: when marking began and when the last run started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Marker {
    since: SystemTime,
    last_run: SystemTime,
}

impl Marker {
    fn read(root: &Path) -> Option<Marker> {
        let text = std::fs::read_to_string(root.join(MARKER)).ok()?;
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        };
        Some(Marker {
            since: field("marking_since")?,
            last_run: field("last_run")?,
        })
    }

    /// Written beside and renamed over, so a reader never sees half of it.
    fn write(self, root: &Path) -> io::Result<()> {
        let secs = |t: SystemTime| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        };
        let text = format!(
            "marking_since {}\nlast_run {}\n",
            secs(self.since),
            secs(self.last_run)
        );
        let part = root.join(format!("{MARKER}.{}", std::process::id()));
        std::fs::write(&part, text)?;
        std::fs::rename(&part, root.join(MARKER)).inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })
    }
}

/// Removes from `root` the content-addressed entries no run has used for
/// `max_age`, counted back from the previous run's start, once marking has
/// run there for that long (see the module documentation). Records this
/// run's start for the next one.
pub fn prune_unused(root: &Path, max_age: Duration, now: SystemTime) -> Outcome {
    let Some(marker) = Marker::read(root) else {
        // A root's first run with marking, or a damaged record: start over.
        let _ = Marker {
            since: now,
            last_run: now,
        }
        .write(root);
        return Outcome::Marking { since: now };
    };
    let _ = Marker {
        last_run: now,
        ..marker
    }
    .write(root);
    if now.duration_since(marker.since).unwrap_or_default() < max_age {
        return Outcome::Marking {
            since: marker.since,
        };
    }
    let reference = marker.last_run.min(now);
    let cutoff = reference
        .checked_sub(max_age)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    Outcome::Pruned {
        cutoff,
        pruned: remove_unused_before(root, cutoff),
    }
}

/// Removes from `root` the content-addressed entries last used before
/// `cutoff`.
fn remove_unused_before(root: &Path, cutoff: SystemTime) -> Pruned {
    let mut pruned = Pruned::default();
    let Ok(shards) = std::fs::read_dir(root) else {
        return pruned;
    };
    for shard in shards.flatten() {
        let name = shard.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() != 2 || !hex(name) || !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !(hex(file_name) || file_name.starts_with(".tmp-")) {
                continue;
            }
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            match remove_if_older(&entry.path(), cutoff) {
                Ok(Some(bytes)) => {
                    pruned.removed += 1;
                    pruned.removed_bytes += bytes;
                }
                Ok(None) => pruned.kept += 1,
                Err(_) => pruned.failed += 1,
            }
        }
        // An emptied shard folder goes too; one still in use stays.
        let _ = std::fs::remove_dir(shard.path());
    }
    pruned
}

/// Removes the file at `path` if it was last modified before `cutoff`;
/// `Some(its length)` when it was removed. The time is checked on the same
/// handle the file is removed through, so an entry that a writer published
/// under this name since the scan (a new file, with a new time) is never
/// the one removed.
#[cfg(windows)]
fn remove_if_older(path: &Path, cutoff: SystemTime) -> io::Result<Option<u64>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileDispositionInfo, SetFileInformationByHandle,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.modified()? >= cutoff {
        return Ok(None);
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: a handle opened above with DELETE access, and a disposition
    // record of the size given, both alive for the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // The file goes when this, its last handle of ours, closes.
    Ok(Some(meta.len()))
}

#[cfg(not(windows))]
fn remove_if_older(path: &Path, cutoff: SystemTime) -> io::Result<Option<u64>> {
    let meta = std::fs::metadata(path)?;
    if meta.modified()? >= cutoff {
        return Ok(None);
    }
    std::fs::remove_file(path)?;
    Ok(Some(meta.len()))
}

/// Starts a background thread that, after the run's startup, removes the
/// unused entries of `roots` (see the module documentation). Does nothing
/// when `LARP_CACHE_MAX_AGE_DAYS=0`.
pub fn prune_in_background(roots: Vec<PathBuf>) {
    let Some(max_age) = max_age_from_env() else {
        tracing::info!("cache: unused entries are kept (LARP_CACHE_MAX_AGE_DAYS=0)");
        return;
    };
    let spawned = std::thread::Builder::new().name("larp-cache-prune".into()).spawn(move || {
        std::thread::sleep(START_AFTER);
        background_io();
        let days = max_age.as_secs() / (24 * 3600);
        for root in roots {
            match prune_unused(&root, max_age, SystemTime::now()) {
                Outcome::Pruned { pruned: p, .. } if p.removed > 0 || p.failed > 0 => tracing::info!(
                    root = %root.display(),
                    removed = p.removed,
                    mb = p.removed_bytes >> 20,
                    kept = p.kept,
                    failed = p.failed,
                    "cache: removed the entries no run used in the {days} days before the previous one (LARP_CACHE_MAX_AGE_DAYS)"
                ),
                Outcome::Pruned { pruned: p, .. } => {
                    tracing::debug!(root = %root.display(), kept = p.kept, "cache: no entry unused for {days} days");
                }
                Outcome::Marking { since } => {
                    let marked = SystemTime::now().duration_since(since).unwrap_or_default().as_secs() / (24 * 3600);
                    tracing::debug!(
                        root = %root.display(),
                        "cache: uses marked for {marked} of {days} days, nothing removed until then"
                    );
                }
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "cache: cannot start removing unused entries");
    }
}

/// Lowers this thread's I/O and memory priority, so the removal stays out
/// of the way of the game's own reads.
fn background_io() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // SAFETY: the pseudo handle of the calling thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cache, CacheKey};

    const DAY: Duration = Duration::from_secs(24 * 3600);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("larp-cache-age-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn set_age(path: &Path, now: SystemTime, age: Duration) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(now - age).unwrap();
    }

    fn entry(cache: &Cache, name: &[u8], bytes: &[u8]) -> PathBuf {
        let key = CacheKey::for_version("age", 1, name);
        cache.store(&key, bytes).unwrap();
        cache.path_for(&key)
    }

    /// [`prune_unused`] on a root whose uses have been marked for long and
    /// whose previous run started at `now`.
    fn prune_marked(root: &Path, max_age: Duration, now: SystemTime) -> Pruned {
        Marker {
            since: now - 1000 * DAY,
            last_run: now,
        }
        .write(root)
        .unwrap();
        match prune_unused(root, max_age, now) {
            Outcome::Pruned { pruned, .. } => pruned,
            other => panic!("expected a removal pass, got {other:?}"),
        }
    }

    #[test]
    fn the_first_run_only_starts_marking_and_removes_nothing() {
        let scratch = Scratch::new("first");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        // Written long ago and never marked: its age says nothing about its use.
        let old = entry(&cache, b"old", b"still used");
        set_age(&old, now, 400 * DAY);

        assert_eq!(
            prune_unused(&scratch.0, 30 * DAY, now),
            Outcome::Marking { since: now }
        );
        assert!(old.exists());
        // Later runs inside the first 30 days of marking remove nothing either.
        let later = now + 29 * DAY;
        assert!(matches!(
            prune_unused(&scratch.0, 30 * DAY, later),
            Outcome::Marking { .. }
        ));
        assert!(old.exists());
        // Once marking has covered the whole age, an entry no run marked goes.
        let ready = now + 31 * DAY;
        assert!(matches!(
            prune_unused(&scratch.0, 30 * DAY, ready),
            Outcome::Pruned {
                pruned: Pruned { removed: 1, .. },
                ..
            }
        ));
        assert!(!old.exists());
    }

    #[test]
    fn a_player_back_after_months_keeps_what_the_previous_run_used() {
        let scratch = Scratch::new("returning");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let previous_run = now - 90 * DAY;
        // Used by the previous run, and used only long before it.
        let used = entry(&cache, b"used", b"a");
        let abandoned = entry(&cache, b"abandoned", b"b");
        set_age(&used, now, 92 * DAY);
        set_age(&abandoned, now, 200 * DAY);
        Marker {
            since: now - 400 * DAY,
            last_run: previous_run,
        }
        .write(&scratch.0)
        .unwrap();

        let Outcome::Pruned { cutoff, pruned } = prune_unused(&scratch.0, 30 * DAY, now) else {
            panic!("marking has run for long enough");
        };
        // The marker keeps whole seconds.
        let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(
            secs(cutoff),
            secs(previous_run - 30 * DAY),
            "the age counts back from the previous run"
        );
        assert_eq!((pruned.removed, pruned.kept), (1, 1));
        assert!(used.exists() && !abandoned.exists());
        // And this run is the previous one for the next run.
        assert_eq!(secs(Marker::read(&scratch.0).unwrap().last_run), secs(now));
    }

    #[test]
    fn a_damaged_marker_starts_marking_over() {
        let scratch = Scratch::new("damaged");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let old = entry(&cache, b"old", b"x");
        set_age(&old, now, 400 * DAY);
        std::fs::write(scratch.0.join(MARKER), "marking_since soon\n").unwrap();

        assert!(matches!(
            prune_unused(&scratch.0, 30 * DAY, now),
            Outcome::Marking { .. }
        ));
        assert!(old.exists());
        assert!(Marker::read(&scratch.0).is_some(), "rewritten");
    }

    #[test]
    fn entries_unused_past_the_age_go_and_recent_ones_stay() {
        let scratch = Scratch::new("prune");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let old = entry(&cache, b"old", b"0123456789");
        let recent = entry(&cache, b"recent", b"abc");
        let edge = entry(&cache, b"edge", b"x");
        set_age(&old, now, 45 * DAY);
        set_age(&recent, now, 2 * DAY);
        set_age(&edge, now, 30 * DAY - Duration::from_secs(60));

        let p = prune_marked(&scratch.0, 30 * DAY, now);
        assert_eq!(
            p,
            Pruned {
                removed: 1,
                removed_bytes: 10,
                kept: 2,
                failed: 0
            }
        );
        assert!(!old.exists());
        assert!(recent.exists() && edge.exists());
        // The old entry's shard folder went with it unless another entry shares it.
        let shard = old.parent().unwrap();
        assert_eq!(
            shard.exists(),
            shard == recent.parent().unwrap() || shard == edge.parent().unwrap()
        );
    }

    #[test]
    fn only_content_addressed_entries_are_considered() {
        let scratch = Scratch::new("layout");
        let now = SystemTime::now();
        let keep = |p: &Path| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"kept").unwrap();
            set_age(p, now, 400 * DAY);
        };
        // A manifest beside the shards, a folder with a longer name, a
        // non-hex file name inside a shard, and a nested folder.
        let manifest = scratch.0.join("warm-manifest.bin");
        let not_shard = scratch.0.join("blobs").join("ab").join("cdef");
        let not_hex = scratch.0.join("ab").join("notes.txt");
        let nested = scratch.0.join("cd").join("ef").join("0123");
        for p in [&manifest, &not_shard, &not_hex, &nested] {
            keep(p);
        }
        let tmp = scratch.0.join("ab").join(".tmp-42-0");
        keep(&tmp);

        let p = prune_marked(&scratch.0, 30 * DAY, now);
        assert_eq!(
            p.removed, 1,
            "only the old temporary file beside the entries"
        );
        assert!(!tmp.exists());
        for p in [&manifest, &not_shard, &not_hex, &nested] {
            assert!(p.exists(), "{} was touched", p.display());
        }
    }

    #[test]
    fn a_hit_refreshes_an_old_entry_but_not_a_recent_one() {
        let scratch = Scratch::new("mark");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let old = entry(&cache, b"old", b"payload");
        let recent = entry(&cache, b"recent", b"payload");
        set_age(&old, now, 10 * DAY);
        set_age(&recent, now, DAY);
        let recent_before = std::fs::metadata(&recent).unwrap().modified().unwrap();

        assert_eq!(read_marking_use(&old).unwrap(), b"payload");
        assert_eq!(read_marking_use(&recent).unwrap(), b"payload");

        let old_after = std::fs::metadata(&old).unwrap().modified().unwrap();
        assert!(
            now.duration_since(old_after).unwrap_or_default() < DAY,
            "a used entry is young again"
        );
        assert_eq!(
            std::fs::metadata(&recent).unwrap().modified().unwrap(),
            recent_before,
            "no write for a recent one"
        );
        // So a used entry survives the next removal.
        assert_eq!(
            prune_marked(&scratch.0, 7 * DAY, SystemTime::now()).removed,
            0
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_old_entry_held_open_without_delete_sharing_is_left_and_counted() {
        use std::os::windows::fs::OpenOptionsExt;

        let scratch = Scratch::new("held");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let held = entry(&cache, b"held", b"bytes");
        set_age(&held, now, 90 * DAY);
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ without FILE_SHARE_DELETE
            .open(&held)
            .unwrap();

        let p = prune_marked(&scratch.0, 30 * DAY, now);
        assert_eq!((p.removed, p.failed), (0, 1));
        assert!(held.exists());
    }

    #[test]
    fn an_entry_published_again_since_the_scan_is_kept() {
        let scratch = Scratch::new("republished");
        let cache = Cache::open(&scratch.0).unwrap();
        let now = SystemTime::now();
        let path = entry(&cache, b"again", b"old bytes");
        set_age(&path, now, 90 * DAY);
        // A writer replaces the entry after the scan saw the old one.
        entry(&cache, b"again", b"new bytes");
        assert_eq!(remove_if_older(&path, now - 30 * DAY).unwrap(), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"new bytes");
    }

    #[test]
    fn a_missing_entry_reads_as_not_found() {
        let scratch = Scratch::new("missing");
        let e = read_marking_use(&scratch.0.join("ab").join("cd")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn the_age_comes_from_the_environment_with_zero_to_keep_everything() {
        assert_eq!(max_age(None), Some(DAY * DEFAULT_MAX_AGE_DAYS as u32));
        assert_eq!(max_age(Some("")), Some(DAY * DEFAULT_MAX_AGE_DAYS as u32));
        assert_eq!(max_age(Some(" 7 ")), Some(7 * DAY));
        assert_eq!(max_age(Some("0")), None);
        assert_eq!(
            max_age(Some("soon")),
            Some(DAY * DEFAULT_MAX_AGE_DAYS as u32)
        );
    }

    #[test]
    fn a_missing_root_prunes_nothing() {
        let root = Path::new("Z:\\larp-no-such-cache-root");
        assert!(matches!(
            prune_unused(root, DAY, SystemTime::now()),
            Outcome::Marking { .. }
        ));
        assert_eq!(
            remove_unused_before(root, SystemTime::now()),
            Pruned::default()
        );
    }
}
