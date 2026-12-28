//! State that must survive a restart, kept in `--state-dir` (`IMMICH_ANALYZE_STATE_DIR`).
//!
//! These files live there, next to an empty `lock` file that keeps a second instance out:
//!
//! - `monitor-watermark`: where monitor mode resumes after a restart (an RFC 3339 time on
//!   Immich's clock). Rewritten atomically (temporary file, `fsync`, rename), so an interrupted
//!   write leaves the previous value.
//! - `overwrite-all-checkpoint`: the assets already rewritten in the current
//!   `--overwrite-policy all` pass, one UUID per line after a header that fingerprints the
//!   settings the pass runs with. Appended and `fsync`ed after every write to Immich; a line
//!   torn by a crash is ignored when the file is read back.
//!
//! The application has no other file I/O.

use crate::args::{Args, OverwritePolicy};
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};
use uuid::Uuid;

/// File holding the monitor's resume point.
const WATERMARK_FILE: &str = "monitor-watermark";

/// File holding the assets finished in the current overwrite-all pass.
const CHECKPOINT_FILE: &str = "overwrite-all-checkpoint";

/// Held locked while the app runs, see [`StateDir::lock`].
const LOCK_FILE: &str = "lock";

/// First words of the checkpoint header; the settings fingerprint follows.
const CHECKPOINT_HEADER: &str = "immich-analyze overwrite-all checkpoint v1";

/// The state directory, checked to be writable when opened.
#[derive(Debug)]
#[expect(
    clippy::module_name_repetitions,
    reason = "`state::StateDir` names the directory, not just any state"
)]
pub struct StateDir {
    dir: PathBuf,
}

impl StateDir {
    /// Opens `dir`, creating it if needed, and proves it is writable with an atomic test write.
    ///
    /// # Errors
    /// Returns the I/O error when the directory cannot be created or written, e.g. a volume
    /// owned by another user. Failing here at startup beats discovering it after a restart.
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let state = Self {
            dir: dir.to_owned(),
        };
        let probe = ".write-test";
        state.write_atomic(probe, b"ok\n")?;
        fs::remove_file(dir.join(probe))?;
        Ok(state)
    }

    /// The directory's path, for log lines.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Replaces file `name` with `contents` so that a crash at any point leaves either the old
    /// or the new contents: write a temporary file, `fsync` it, rename it over the target, then
    /// `fsync` the directory so the rename itself is durable.
    fn write_atomic(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        let target = self.dir.join(name);
        let temporary = self.dir.join(format!("{name}.tmp"));
        {
            let mut file = File::create(&temporary)?;
            file.write_all(contents)?;
            file.sync_all()?;
        }
        fs::rename(&temporary, &target)?;
        // Not every file system supports syncing a directory; the rename is done either way.
        if let Ok(directory) = File::open(&self.dir) {
            let _: io::Result<()> = directory.sync_all();
        }
        Ok(())
    }

    /// Claims the directory for this process until the returned file is dropped (or the process
    /// ends, however it ends). `None` when the file system does not support locks.
    ///
    /// # Errors
    /// An error when another running instance holds it: both would analyze the same assets and
    /// overwrite each other's resume point.
    pub fn lock(&self) -> io::Result<Option<File>> {
        let file = File::create(self.dir.join(LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "another immich-analyze is using it",
            )),
            Err(TryLockError::Error(err)) => {
                warn!("Could not lock {}: {err}", self.dir.display());
                Ok(None)
            }
        }
    }

    /// The monitor's saved resume point, `None` when there is none or its contents are damaged
    /// (logged; the monitor then starts from now, as without a state directory).
    ///
    /// # Errors
    /// The I/O error when the file exists but cannot be read. Starting from now would replace
    /// a resume point that is probably fine.
    pub fn load_watermark(&self) -> io::Result<Option<DateTime<Utc>>> {
        let path = self.dir.join(WATERMARK_FILE);
        let text = match fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        match DateTime::parse_from_rfc3339(text.trim()) {
            Ok(watermark) => Ok(Some(watermark.with_timezone(&Utc))),
            Err(err) => {
                error!(
                    "Ignoring {}: not an RFC 3339 time ({err}): {:?}. Uploads made while the app was stopped are not picked up; a batch or combined run finds them",
                    path.display(),
                    text.trim()
                );
                Ok(None)
            }
        }
    }

    /// Saves the monitor's resume point atomically.
    ///
    /// # Errors
    /// Returns the I/O error of the write.
    pub fn save_watermark(&self, watermark: DateTime<Utc>) -> io::Result<()> {
        self.write_atomic(
            WATERMARK_FILE,
            format!("{}\n", watermark.to_rfc3339()).as_bytes(),
        )
    }

    /// Opens the overwrite-all checkpoint for a pass with settings `fingerprint`.
    ///
    /// An existing checkpoint with the same fingerprint is resumed. One written with other
    /// settings (a new model or prompt means a new pass) or without a valid header is replaced
    /// by an empty one.
    ///
    /// # Errors
    /// Returns the I/O error when the file cannot be read, created or opened for appending.
    pub fn open_checkpoint(&self, fingerprint: &str) -> io::Result<Checkpoint> {
        let path = self.dir.join(CHECKPOINT_FILE);
        let header = format!("{CHECKPOINT_HEADER} {fingerprint}");
        // Lossy: a block damaged by a power cut costs the lines in it, not the whole start.
        let existing = match fs::read(&path) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        let mut done = HashSet::new();
        let resumed = existing.as_deref().and_then(|text| {
            let (first, rest) = text.split_once('\n')?;
            (first.trim_end() == header).then_some((rest, text.ends_with('\n')))
        });
        if let Some((lines, complete_last_line)) = resumed {
            done.extend(
                lines
                    .lines()
                    .filter_map(|line| Uuid::parse_str(line.trim()).ok()),
            );
            if !complete_last_line {
                // A crash tore the last line. Terminate it, so the next UUID does not get
                // glued onto it (the torn fragment itself is ignored above).
                OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"\n")?;
            }
        } else {
            if existing.is_some() {
                info!(
                    "Overwrite-all settings changed (or {} is not a checkpoint): starting a new pass",
                    path.display()
                );
            }
            self.write_atomic(CHECKPOINT_FILE, format!("{header}\n").as_bytes())?;
        }

        let file = OpenOptions::new().append(true).open(&path)?;
        Ok(Checkpoint {
            path,
            done: Mutex::new(done),
            file: Mutex::new(AppendFile { file, torn: false }),
        })
    }
}

/// Assets already rewritten in the current overwrite-all pass, see [`StateDir::open_checkpoint`].
#[derive(Debug)]
pub struct Checkpoint {
    path: PathBuf,
    done: Mutex<HashSet<Uuid>>,
    file: Mutex<AppendFile>,
}

/// The checkpoint opened for appending.
#[derive(Debug)]
struct AppendFile {
    file: File,
    /// The last append failed and may have left part of a line behind (a full disk). The next
    /// one starts on a new line, or both UUIDs would be unreadable.
    torn: bool,
}

impl Checkpoint {
    /// The checkpoint file, for log lines.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `asset_id` was already rewritten in this pass.
    #[must_use]
    pub fn contains(&self, asset_id: &Uuid) -> bool {
        self.done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(asset_id)
    }

    /// How many assets this pass has rewritten so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether this pass has rewritten nothing yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records that `asset_id` was written to Immich, durably (`fsync`) before returning.
    ///
    /// # Errors
    /// Returns the I/O error of the append. The asset then counts as not done, so a restart
    /// rewrites it once more; nothing is lost.
    pub fn record(&self, asset_id: Uuid) -> io::Result<()> {
        if !self
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(asset_id)
        {
            return Ok(());
        }
        let mut append = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let separator = if append.torn { "\n" } else { "" };
        let written = append
            .file
            .write_all(format!("{separator}{asset_id}\n").as_bytes())
            .and_then(|()| append.file.sync_data());
        append.torn = written.is_err();
        drop(append);
        if written.is_err() {
            self.done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&asset_id);
        }
        written
    }
}

/// Fingerprint of the settings that decide what an overwrite-all pass writes. A checkpoint
/// only carries over to a run with the same fingerprint.
#[must_use]
pub fn pass_fingerprint(args: &Args) -> String {
    let parts = [
        format!("{:?}", args.interface),
        args.model_name.clone(),
        args.prompt.clone(),
        args.thumbnail_size.to_string(),
        args.max_image_size.to_string(),
        args.enrich_prompt.to_string(),
        args.limit_tags.to_string(),
        args.preserve_human.to_string(),
        args.disable_ai_wrapper.to_string(),
    ];
    let mut hash = Fnv1a::default();
    for part in &parts {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    let mut hex = String::with_capacity(16);
    // Writing to a String cannot fail.
    let _: std::fmt::Result = write!(hex, "{:016x}", hash.0);
    hex
}

/// Whether `args` asks for an overwrite-all pass, the only policy that needs a checkpoint:
/// the others can tell a finished asset by its description, and `--api` makes no pass.
#[must_use]
pub fn needs_checkpoint(args: &Args) -> bool {
    !args.api && args.effective_overwrite_policy() == OverwritePolicy::All
}

/// 64-bit FNV-1a: tiny, and stable across Rust releases (unlike `DefaultHasher`), which a
/// fingerprint stored on disk needs.
struct Fnv1a(u64);

impl Default for Fnv1a {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv1a {
    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full disk can cut an append short while the app keeps running.
    #[test]
    fn a_record_after_a_failed_append_starts_on_its_own_line() {
        let dir = std::env::temp_dir().join(format!(
            "immich-analyze-state-{}-failed-append",
            std::process::id()
        ));
        let _: io::Result<()> = fs::remove_dir_all(&dir);
        let state = StateDir::open(&dir).expect("usable");
        let checkpoint = state.open_checkpoint("aaaa").expect("opens");
        {
            let mut append = checkpoint.file.lock().expect("not poisoned");
            append.file.write_all(b"00000000-0000").expect("written");
            append.torn = true;
        }
        let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
        checkpoint.record(first).expect("recorded");
        checkpoint.record(second).expect("recorded");
        drop(checkpoint);

        let resumed = state.open_checkpoint("aaaa").expect("reopens");
        assert!(resumed.contains(&first) && resumed.contains(&second));
        assert_eq!(resumed.len(), 2);
    }
}
