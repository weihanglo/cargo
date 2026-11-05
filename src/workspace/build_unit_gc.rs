//! Last-use tracking and garbage collection of individual build units.
//!
//! In the new `build-dir` layout,
//! every build unit owns `<profile-dir>/build/$pkgname/$META/`,
//! so deleting that directory removes the unit and nothing else.
//! See [`crate::compiler::layout`].
//!
//! Each build touches [`LAST_USE_FILE`] in the directory of every unit in its
//! unit graph, whether the unit is fresh or dirty.
//! Because a build marks a unit together with all of its dependencies,
//! the set of units used since any cutoff is closed under dependencies:
//! deleting units older than the cutoff never leaves a kept unit without the
//! dependencies it was last built against.
//!
//! The marker lives with the unit instead of the global cache database,
//! so deleting a unit by any means (`rm -rf`, `cargo clean`) also deletes its
//! last-use record,
//! and marking needs neither the package cache lock nor a database write.
//!
//! Collection takes the profile directory's build locks exclusively,
//! and skips the profile directory if any build holds them.

use crate::CargoResult;
use crate::ops::CleanContext;
use crate::util::flock;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tracing::debug;

/// The file whose mtime records the last time a build used the unit.
pub const LAST_USE_FILE: &str = ".last-use";

/// The lock files a build takes in a profile directory of `build-dir` or
/// `artifact-dir`.
///
/// Garbage collection already holds the package cache lock, which excludes
/// builds that use the same `CARGO_HOME`.
/// These locks also exclude builds from another `CARGO_HOME`.
const PROFILE_LOCK_FILES: [&str; 3] = [".cargo-build-lock", ".cargo-lock", ".cargo-artifact-lock"];

/// Records that a build used the unit whose directory is `unit_dir`,
/// at `now` seconds since the Unix epoch.
///
/// Does nothing if `unit_dir` does not exist,
/// for example for a unit that this build skips.
///
/// Errors are only logged.
/// A missed mark makes the unit look older,
/// which at worst causes a rebuild after collection.
pub fn mark_used(unit_dir: &Path, now: u64) {
    let path = unit_dir.join(LAST_USE_FILE);
    let mtime = filetime::FileTime::from_unix_time(now as i64, 0);
    let result = match filetime::set_file_mtime(&path, mtime) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Fails with `NotFound` again if the unit directory is missing.
            File::create(&path).and_then(|_| filetime::set_file_mtime(&path, mtime))
        }
        r => r,
    };
    match result {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => debug!(target: "gc", "failed to mark {} as used: {e}", path.display()),
    }
}

/// A profile directory of `build-dir` that uses the new layout,
/// such as `<build-dir>/debug` or `<build-dir>/<triple>/release`.
fn profile_dirs(build_dir: &Path) -> Vec<PathBuf> {
    fn is_profile_dir(dir: &Path) -> bool {
        dir.join("build").is_dir() && dir.join(PROFILE_LOCK_FILES[0]).is_file()
    }
    let mut dirs = Vec::new();
    for entry in read_dirs(build_dir) {
        if is_profile_dir(&entry) {
            dirs.push(entry);
        } else {
            // `<build-dir>/<triple>/<profile>` when cross compiling.
            dirs.extend(read_dirs(&entry).filter(|dir| is_profile_dir(dir)));
        }
    }
    dirs.sort();
    dirs
}

fn read_dirs(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        // `file_type` does not follow symlinks, so a link is never entered.
        .filter(|entry| entry.file_type().map_or(false, |ty| ty.is_dir()))
        .map(|entry| entry.path())
}

/// Exclusive locks on the profile directories of an output directory,
/// released on drop.
pub struct OutputDirLock {
    _files: Vec<File>,
}

impl OutputDirLock {
    /// Locks one profile directory.
    ///
    /// Returns `None` if a build holds a lock, or the directory cannot be
    /// locked.
    fn try_lock_profile_dir(profile_dir: &Path) -> Option<OutputDirLock> {
        Self::try_lock_profile_dirs(&[profile_dir.to_path_buf()])
    }

    /// Locks every profile directory in a whole `build-dir` or
    /// `artifact-dir`, such as `<dir>/debug` and `<dir>/<triple>/release`.
    ///
    /// Returns `None` if a build holds any of the locks.
    pub fn try_lock_output_dir(dir: &Path) -> Option<OutputDirLock> {
        let has_lock = |d: &Path| PROFILE_LOCK_FILES.iter().any(|n| d.join(n).is_file());
        let mut profile_dirs = Vec::new();
        for entry in read_dirs(dir) {
            if has_lock(&entry) {
                profile_dirs.push(entry);
            } else {
                profile_dirs.extend(read_dirs(&entry).filter(|d| has_lock(d)));
            }
        }
        Self::try_lock_profile_dirs(&profile_dirs)
    }

    fn try_lock_profile_dirs(profile_dirs: &[PathBuf]) -> Option<OutputDirLock> {
        let mut files = Vec::new();
        for profile_dir in profile_dirs {
            if flock::is_on_nfs_mount(profile_dir) {
                // Builds do not lock on NFS, so collection cannot exclude them.
                return None;
            }
            for name in PROFILE_LOCK_FILES {
                let path = profile_dir.join(name);
                if !path.exists() {
                    continue;
                }
                // A read-only lock file still takes a `flock` lock. Deleting
                // the directory then reports the permission error.
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .or_else(|_| File::open(&path))
                    .ok()?;
                if let Err(e) = flock::try_lock_exclusive(&file) {
                    debug!(target: "gc", "skipping {}: {e:?}", profile_dir.display());
                    return None;
                }
                files.push(file);
            }
        }
        Some(OutputDirLock { _files: files })
    }
}

/// Counts of what [`clean_build_dir`] found.
#[derive(Debug, Default)]
pub struct UnitGcStats {
    /// Profile directories skipped because a build was using them.
    pub busy_profile_dirs: usize,
    /// Units without a last-use marker, which are always kept.
    pub unmarked_units: usize,
    /// Units used since the cutoff.
    pub kept_units: usize,
    /// Units deleted, or listed for `--dry-run`.
    pub removed_units: usize,
}

/// Deletes the build units in `build_dir` whose last use is older than
/// `cutoff` seconds since the Unix epoch.
///
/// A unit without a last-use marker is kept,
/// because it may belong to a Cargo version that does not record one.
pub fn clean_build_dir(
    clean_ctx: &mut CleanContext<'_>,
    build_dir: &Path,
    cutoff: u64,
    stats: &mut UnitGcStats,
) -> CargoResult<()> {
    for profile_dir in profile_dirs(build_dir) {
        let Some(_lock) = OutputDirLock::try_lock_profile_dir(&profile_dir) else {
            stats.busy_profile_dirs += 1;
            continue;
        };
        let mut stale = Vec::new();
        for pkg_dir in read_dirs(&profile_dir.join("build")) {
            for unit_dir in read_dirs(&pkg_dir) {
                let last_use = fs::metadata(unit_dir.join(LAST_USE_FILE))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                match last_use {
                    None => stats.unmarked_units += 1,
                    Some(t) if t >= cutoff => stats.kept_units += 1,
                    Some(_) => stale.push(unit_dir),
                }
            }
        }
        stats.removed_units += stale.len();
        for unit_dir in &stale {
            // Delete the fingerprint first. If deletion stops partway,
            // the next build sees no fingerprint and rebuilds the unit,
            // instead of trusting a fingerprint whose outputs are gone.
            clean_ctx.rm_rf(&unit_dir.join("fingerprint"))?;
            clean_ctx.rm_rf(unit_dir)?;
        }
        if !clean_ctx.dry_run {
            for pkg_dir in read_dirs(&profile_dir.join("build")) {
                // Only succeeds for an empty directory.
                let _ = fs::remove_dir(&pkg_dir);
            }
        }
    }
    Ok(())
}
