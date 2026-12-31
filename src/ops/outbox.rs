//! Writes kept on disk while the server is unreachable.
//!
//! A `remember` or `correct` that fails with "server unavailable" is written here instead of
//! being lost (two writes of one week were lost when the server's Tailscale address timed
//! out). Entries are sent oldest first after the next successful write and at session start.
//! A process claims an entry by renaming it before sending, so two processes never send the
//! same one; a claim left by a killed process is given back after [`STALE_CLAIM`].

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{CorrectArgs, ForgetArgs};
use crate::client::RememberRequest;

const ENTRY: &str = "json";
const CLAIMED: &str = "sending";
const STALE_CLAIM: Duration = Duration::from_mins(10);
const STALE_TMP: Duration = Duration::from_hours(1);

static SEQ: AtomicU64 = AtomicU64::new(0);

/// One queued write.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Entry {
    Remember {
        request: RememberRequest,
    },
    Correct {
        args: CorrectArgs,
    },
    /// A source left behind by `correct --cascade` when the server went away after the
    /// correction landed.
    Forget {
        args: ForgetArgs,
    },
}

/// An entry this process renamed so no other sends it.
#[derive(Debug)]
pub struct Claim {
    path: PathBuf,
    original: PathBuf,
}

/// Queued writes for one server.
#[derive(Debug, Clone)]
pub struct Outbox {
    dir: PathBuf,
}

impl Outbox {
    /// `<dir>/<server>`, one subdirectory per server URL so a write is never sent to another
    /// server. `dir` is `YREM_OUTBOX_DIR`, else `$XDG_STATE_HOME/yrem/outbox`
    /// (`~/.local/state/yrem/outbox`). `YREM_OUTBOX_DIR=off` (or `0`) turns the outbox off.
    #[must_use]
    pub fn from_env(env: &impl Fn(&str) -> Option<String>, server: &str) -> Option<Self> {
        let non_empty = |k: &str| {
            env(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let root = match non_empty("YREM_OUTBOX_DIR") {
            Some(v)
                if matches!(
                    v.to_ascii_lowercase().as_str(),
                    "off" | "0" | "false" | "no"
                ) =>
            {
                return None;
            }
            Some(v) => PathBuf::from(v),
            None => match non_empty("XDG_STATE_HOME") {
                Some(x) => PathBuf::from(x),
                None => non_empty("HOME")
                    .map(PathBuf::from)
                    .or_else(std::env::home_dir)?
                    .join(".local")
                    .join("state"),
            }
            .join("yrem")
            .join("outbox"),
        };
        Some(Self::new(root.join(format!("{:016x}", fnv1a(server)))))
    }

    /// A fresh idempotency key for a write that may be sent again.
    #[must_use]
    pub fn key() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("yrem-{}", unique_name(now))
    }

    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Writes `entries` atomically, readable by the owner only (they hold memory text). When
    /// one cannot be written, the ones written before it are removed: the caller reports an
    /// error and the writer retries the whole call.
    ///
    /// # Errors
    /// The directory or a file cannot be written.
    pub fn push_all(&self, entries: &[Entry]) -> io::Result<()> {
        let mut written = Vec::new();
        for entry in entries {
            match self.push(entry) {
                Ok(path) => written.push(path),
                Err(e) => {
                    for path in &written {
                        let _ = fs::remove_file(path);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Writes one entry. A queued `remember` keeps the time it was made: sent later without
    /// one, it would be stamped at sending time and could pass for newer than what followed.
    ///
    /// # Errors
    /// The directory or the file cannot be written.
    pub fn push(&self, entry: &Entry) -> io::Result<PathBuf> {
        create_private_dir(&self.dir)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let name = unique_name(now);
        let mut entry = entry.clone();
        if let Entry::Remember { request } = &mut entry {
            request.created_at.get_or_insert(now.as_secs_f64());
            request.idempotency_key.get_or_insert_with(Self::key);
        }
        let tmp = self.dir.join(format!(".{name}.tmp"));
        let path = self.dir.join(format!("{name}.{ENTRY}"));
        write_new_private(&tmp, &serde_json::to_vec(&entry)?)?;
        fs::rename(&tmp, &path)?;
        Ok(path)
    }

    /// Queued entries not claimed by anyone, oldest first. Claims older than [`STALE_CLAIM`]
    /// are given back first. A file that is not an entry is left where it is.
    #[must_use]
    pub fn pending(&self) -> Vec<(PathBuf, Entry)> {
        self.recover();
        let mut paths = self.files(ENTRY);
        paths.sort();
        paths
            .into_iter()
            .filter_map(|p| {
                let entry = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
                Some((p, entry))
            })
            .collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.files(ENTRY).len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Takes `path` for this process; `None` when another process took it first.
    ///
    /// A rename keeps the mtime, so the claim is touched: otherwise `recover` in another
    /// process would see an old entry as an abandoned claim and send it a second time.
    #[must_use]
    pub fn claim(path: &Path) -> Option<Claim> {
        let claimed = path.with_extension(format!("{ENTRY}.{}.{CLAIMED}", std::process::id()));
        fs::rename(path, &claimed).ok()?;
        let touched = fs::File::options()
            .write(true)
            .open(&claimed)
            .and_then(|f| f.set_modified(SystemTime::now()));
        if let Err(e) = touched {
            eprintln!(
                "yrem: cannot mark outbox entry {} as claimed: {e}",
                claimed.display()
            );
        }
        Some(Claim {
            path: claimed,
            original: path.to_owned(),
        })
    }

    /// Gives `claim` back for a later run.
    pub fn release(claim: Claim) {
        let Claim { path, original } = claim;
        if let Err(e) = fs::rename(&path, &original) {
            eprintln!(
                "yrem: cannot return outbox entry {}: {e}",
                original.display()
            );
        }
    }

    /// Moves a refused entry to `rejected/`, where nothing sends it again: its text may exist
    /// nowhere else, since the writer was told the write is queued.
    ///
    /// # Errors
    /// The directory cannot be made or the entry cannot be moved; it is queued again.
    pub fn reject(&self, claim: Claim) -> io::Result<PathBuf> {
        let dir = self.rejected_dir();
        let kept = dir.join(claim.original.file_name().unwrap_or_default());
        match create_private_dir(&dir).and_then(|()| fs::rename(&claim.path, &kept)) {
            Ok(()) => Ok(kept),
            Err(e) => {
                Self::release(claim);
                Err(e)
            }
        }
    }

    #[must_use]
    pub fn rejected_dir(&self) -> PathBuf {
        self.dir.join("rejected")
    }

    /// Deletes a sent entry.
    pub fn finish(claim: Claim) {
        let Claim { path, .. } = claim;
        if let Some(e) = removal_failure(&path) {
            eprintln!("yrem: cannot remove outbox entry {}: {e}", path.display());
        }
    }

    fn files(&self, extension: &str) -> Vec<PathBuf> {
        fs::read_dir(&self.dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == extension))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns claims of killed processes and deletes temporary files they left.
    fn recover(&self) {
        let marker = format!(".{ENTRY}.");
        for claimed in self.files(CLAIMED) {
            let stem = claimed
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split_once(&marker))
                .map(|(stem, _)| stem.to_owned());
            if let Some(stem) = stem
                && older_than(&claimed, STALE_CLAIM)
            {
                let _ = fs::rename(&claimed, self.dir.join(format!("{stem}.{ENTRY}")));
            }
        }
        for tmp in self.files("tmp") {
            if older_than(&tmp, STALE_TMP) {
                let _ = fs::remove_file(tmp);
            }
        }
    }
}

/// Time, process and a per-process counter: two entries made within the clock's resolution
/// (a microsecond on macOS) still get two names.
fn unique_name(now: Duration) -> String {
    format!(
        "{:024}-{}-{}",
        now.as_nanos(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// An already-missing file is not a failure: the entry is gone either way.
fn removal_failure(path: &Path) -> Option<io::Error> {
    fs::remove_file(path)
        .err()
        .filter(|e| e.kind() != io::ErrorKind::NotFound)
}

fn older_than(path: &Path, age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|elapsed| exceeds(elapsed, age))
}

fn exceeds(elapsed: Duration, age: Duration) -> bool {
    elapsed > age
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn write_new_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

/// Stable across builds, so a server keeps its directory after an upgrade.
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::ops::ForgetArgs;

    fn scratch(name: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yrem-outbox-unit-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn entry() -> Entry {
        Entry::Forget {
            args: ForgetArgs {
                rid: "r1".into(),
                ..ForgetArgs::default()
            },
        }
    }

    fn age(path: &Path, by: Duration) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - by).unwrap();
    }

    #[test]
    fn fnv1a_matches_reference_values() {
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a("foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn from_env_names_the_directory_after_the_server_hash() {
        let env = |k: &str| (k == "YREM_OUTBOX_DIR").then(|| "/q".to_owned());
        let outbox = Outbox::from_env(&env, "a").unwrap();
        assert_eq!(outbox.dir(), Path::new("/q/af63dc4c8601ec8c"));
    }

    #[test]
    fn is_empty_follows_the_queue() {
        let outbox = Outbox::new(scratch("empty"));
        assert!(outbox.is_empty());
        outbox.push(&entry()).unwrap();
        assert!(!outbox.is_empty());
        assert_eq!(outbox.len(), 1);
        let _ = fs::remove_dir_all(outbox.dir());
    }

    #[test]
    fn finish_deletes_the_claimed_file() {
        let outbox = Outbox::new(scratch("finish"));
        let path = outbox.push(&entry()).unwrap();
        let claim = Outbox::claim(&path).unwrap();
        let claimed = claim.path.clone();
        assert!(claimed.exists());
        Outbox::finish(claim);
        assert!(!claimed.exists());
        assert!(outbox.is_empty());
        let _ = fs::remove_dir_all(outbox.dir());
    }

    #[test]
    fn removal_failure_is_silent_only_for_a_missing_file() {
        let dir = scratch("removal");
        fs::create_dir_all(&dir).unwrap();
        assert!(removal_failure(&dir.join("gone")).is_none());
        assert!(removal_failure(&dir).is_some());
        let file = dir.join("f");
        fs::write(&file, b"x").unwrap();
        assert!(removal_failure(&file).is_none());
        assert!(!file.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn exceeds_is_strict() {
        let ten = Duration::from_secs(10);
        assert!(!exceeds(ten, ten));
        assert!(!exceeds(Duration::from_secs(9), ten));
        assert!(exceeds(Duration::from_secs(11), ten));
    }

    #[test]
    fn older_than_compares_file_mtime_with_age() {
        let dir = scratch("older");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f");
        fs::write(&file, b"x").unwrap();
        age(&file, Duration::from_secs(120));
        assert!(older_than(&file, Duration::from_secs(60)));
        assert!(!older_than(&file, Duration::from_secs(600)));
        assert!(!older_than(&dir.join("missing"), Duration::ZERO));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_returns_stale_claims_and_drops_stale_tmp_files() {
        let outbox = Outbox::new(scratch("recover"));
        let stale = outbox.push(&entry()).unwrap();
        let fresh = outbox.push(&entry()).unwrap();
        let stale_claim = Outbox::claim(&stale).unwrap();
        let fresh_claim = Outbox::claim(&fresh).unwrap();
        age(&stale_claim.path, STALE_CLAIM + Duration::from_secs(60));

        let old_tmp = outbox.dir().join(".old.tmp");
        let new_tmp = outbox.dir().join(".new.tmp");
        fs::write(&old_tmp, b"x").unwrap();
        fs::write(&new_tmp, b"x").unwrap();
        age(&old_tmp, STALE_TMP + Duration::from_secs(60));

        let pending = outbox.pending();

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, stale);
        assert!(!stale_claim.path.exists());
        assert!(fresh_claim.path.exists());
        assert!(!fresh.exists());
        assert!(!old_tmp.exists());
        assert!(new_tmp.exists());
        let _ = fs::remove_dir_all(outbox.dir());
    }

    #[test]
    fn a_fresh_claim_of_an_old_entry_is_not_recovered() {
        let outbox = Outbox::new(scratch("claim-touch"));
        let path = outbox.push(&entry()).unwrap();
        age(&path, STALE_CLAIM + Duration::from_secs(60));
        let claim = Outbox::claim(&path).unwrap();

        assert!(outbox.pending().is_empty());
        assert!(claim.path.exists());
        let _ = fs::remove_dir_all(outbox.dir());
    }

    #[test]
    fn push_writes_the_entry_to_a_new_directory() {
        let outbox = Outbox::new(scratch("push").join("nested"));
        let path = outbox.push(&entry()).unwrap();
        let back: Entry = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(matches!(back, Entry::Forget { args } if args.rid == "r1"));
        assert!(outbox.dir().is_dir());
        let _ = fs::remove_dir_all(outbox.dir().parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let outbox = Outbox::new(scratch("mode"));
        let path = outbox.push(&entry()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(outbox.dir()), 0o700);
        assert_eq!(mode(&path), 0o600);
        let _ = fs::remove_dir_all(outbox.dir());
    }
}
