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

use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use tracing::debug;

/// The file whose mtime records the last time a build used the unit.
pub const LAST_USE_FILE: &str = ".last-use";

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
