//! Connection failover state and periodic primary recovery probing.
//!
//! When the primary URL fails to connect, the client switches to the configured fallback URL
//! and records the switch both in memory (shared across `Client` clones in `yrem mcp`) and on
//! disk (shared across short-lived CLI and hook invocations). While on fallback, at most one
//! call per probe interval (default 10 minutes) probes the primary's `/v1/health` endpoint and
//! restores it if available.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Endpoint;

/// Default interval between primary recovery probes while on fallback.
pub const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_mins(10);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Decision for a single request when fallback is configured.
pub(super) enum Decision<'a> {
    Primary,
    Fallback,
    ProbePrimary(ProbeGuard<'a>),
}

/// Clears `probe_in_flight` on drop so task cancellation never wedges probing.
pub(super) struct ProbeGuard<'a> {
    failover: &'a Failover,
    finished: bool,
}

impl ProbeGuard<'_> {
    /// Marks primary as restored and clears the persisted fallback marker.
    pub(super) fn restore_primary(mut self) {
        self.finished = true;
        self.failover.finish_probe(true);
    }
}

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.failover.finish_probe(false);
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// `Some(t)` while fallback is active; `t` is when primary last failed or was probed.
    last_probe: Option<SystemTime>,
    /// True while a task in this process is actively probing primary.
    probe_in_flight: bool,
    /// False if the last disk write failed, so a missing file does not erase in-memory state.
    disk_synced: bool,
}

#[derive(Debug)]
pub(super) struct Failover {
    fallback: Endpoint,
    probe_interval: Duration,
    probe_timeout: Duration,
    state_file: Option<PathBuf>,
    state: Mutex<State>,
}

impl Failover {
    pub(super) fn new(
        primary_url: &str,
        fallback: Endpoint,
        state_dir: Option<PathBuf>,
        probe_interval: Duration,
        probe_timeout: Duration,
    ) -> Self {
        let state_file =
            state_dir.map(|dir| state_file_path(&dir, primary_url, fallback.base.as_str()));
        Self {
            fallback,
            probe_interval,
            probe_timeout,
            state_file,
            state: Mutex::new(State::default()),
        }
    }

    pub(super) fn fallback(&self) -> &Endpoint {
        &self.fallback
    }

    pub(super) fn probe_timeout(&self) -> Duration {
        self.probe_timeout
    }

    pub(super) fn with_options(
        &self,
        primary_url: &str,
        state_dir: Option<PathBuf>,
        probe_interval: Duration,
    ) -> Self {
        Self::new(
            primary_url,
            self.fallback.clone(),
            state_dir,
            probe_interval,
            self.probe_timeout,
        )
    }

    /// True when the client is currently routed to the fallback endpoint.
    pub(super) fn is_active(&self) -> bool {
        let mut state = self.lock();
        self.sync_from_disk(&mut state);
        state.last_probe.is_some()
    }

    /// Picks the endpoint for the next request and, if a probe is due, claims the probe slot.
    pub(super) fn decide(&self) -> Decision<'_> {
        self.decide_at(SystemTime::now())
    }

    fn decide_at(&self, now: SystemTime) -> Decision<'_> {
        let mut state = self.lock();
        self.sync_from_disk(&mut state);
        let Some(last_probe) = state.last_probe else {
            return Decision::Primary;
        };
        if state.probe_in_flight {
            return Decision::Fallback;
        }
        let elapsed = now.duration_since(last_probe).unwrap_or_default();
        if elapsed < self.probe_interval {
            return Decision::Fallback;
        }
        state.probe_in_flight = true;
        state.last_probe = Some(now);
        state.disk_synced = self.write_disk_state(now);
        Decision::ProbePrimary(ProbeGuard {
            failover: self,
            finished: false,
        })
    }

    /// Records a primary connection failure and switches to the fallback endpoint.
    pub(super) fn activate_fallback(&self) {
        self.activate_fallback_at(SystemTime::now());
    }

    fn activate_fallback_at(&self, now: SystemTime) {
        let mut state = self.lock();
        state.last_probe = Some(now);
        state.disk_synced = self.write_disk_state(now);
    }

    fn finish_probe(&self, restored: bool) {
        let mut state = self.lock();
        state.probe_in_flight = false;
        if restored {
            state.last_probe = None;
            state.disk_synced = true;
            if let Some(path) = &self.state_file {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sync_from_disk(&self, state: &mut State) {
        let Some(path) = &self.state_file else {
            return;
        };
        match read_timestamp(path) {
            DiskState::Present(ts) => {
                // Keep the newer timestamp so an in-flight probe or concurrent process wins.
                state.last_probe = Some(match state.last_probe {
                    Some(prev) if prev > ts => prev,
                    _ => ts,
                });
                state.disk_synced = true;
            }
            DiskState::Absent if state.disk_synced => {
                state.last_probe = None;
            }
            DiskState::Absent | DiskState::Unreadable => {}
        }
    }

    fn write_disk_state(&self, ts: SystemTime) -> bool {
        let Some(path) = &self.state_file else {
            return false;
        };
        write_timestamp(path, ts).is_ok()
    }
}

/// Resolves the default failover state directory:
/// `YREM_FAILOVER_STATE_DIR` (`off`/`0`/`false`/`no` disables disk state),
/// else `$XDG_CACHE_HOME/yrem/failover`, else `~/.cache/yrem/failover`.
#[must_use]
pub(super) fn default_state_dir(env: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let non_empty = |k: &str| {
        env(k)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    match non_empty("YREM_FAILOVER_STATE_DIR") {
        Some(v)
            if matches!(
                v.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            ) =>
        {
            None
        }
        Some(v) => Some(PathBuf::from(v)),
        None => {
            let cache = match non_empty("XDG_CACHE_HOME") {
                Some(x) => PathBuf::from(x),
                None => non_empty("HOME")
                    .map(PathBuf::from)
                    .or_else(std::env::home_dir)?
                    .join(".cache"),
            };
            Some(cache.join("yrem").join("failover"))
        }
    }
}

fn state_file_path(dir: &Path, primary_url: &str, fallback_url: &str) -> PathBuf {
    let key = format!("{primary_url}\0{fallback_url}");
    dir.join(format!("{:016x}", fnv1a(&key)))
}

enum DiskState {
    Present(SystemTime),
    Absent,
    Unreadable,
}

fn read_timestamp(path: &Path) -> DiskState {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return DiskState::Absent,
        Err(_) => return DiskState::Unreadable,
    };
    let Ok(ms) = text.trim().parse::<u64>() else {
        return DiskState::Absent;
    };
    DiskState::Present(UNIX_EPOCH + Duration::from_millis(ms))
}

fn write_timestamp(path: &Path, ts: SystemTime) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let ms = u64::try_from(
        ts.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, format!("{ms}\n"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yrem-failover-unit-{name}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn dummy_endpoint(url: &str) -> Endpoint {
        Endpoint {
            http: reqwest::Client::new(),
            base: reqwest::Url::parse(url).unwrap(),
        }
    }

    #[test]
    fn default_state_dir_respects_env_and_disable() {
        assert_eq!(
            default_state_dir(&env(&[("YREM_FAILOVER_STATE_DIR", "/custom/dir")])),
            Some(PathBuf::from("/custom/dir"))
        );
        for off in ["off", "OFF", "0", "false", "no"] {
            assert_eq!(
                default_state_dir(&env(&[("YREM_FAILOVER_STATE_DIR", off)])),
                None
            );
        }
        assert_eq!(
            default_state_dir(&env(&[("XDG_CACHE_HOME", "/xdg")])),
            Some(PathBuf::from("/xdg/yrem/failover"))
        );
        assert_eq!(
            default_state_dir(&env(&[("HOME", "/home/u")])),
            Some(PathBuf::from("/home/u/.cache/yrem/failover"))
        );
    }

    #[test]
    fn probe_guard_clears_in_flight_on_drop_and_restores_on_success() {
        let dir = scratch("guard");
        let f = Failover::new(
            "http://primary:7438",
            dummy_endpoint("http://fallback:7438"),
            Some(dir.clone()),
            Duration::from_mins(10),
            Duration::from_secs(3),
        );
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        f.activate_fallback_at(t0);
        assert!(f.is_active());
        assert!(matches!(
            f.decide_at(t0 + Duration::from_secs(599)),
            Decision::Fallback
        ));

        let t1 = t0 + Duration::from_mins(10);
        let Decision::ProbePrimary(guard) = f.decide_at(t1) else {
            panic!("expected ProbePrimary");
        };
        // Concurrent call while probe is in flight goes straight to fallback.
        assert!(matches!(
            f.decide_at(t1 + Duration::from_secs(1000)),
            Decision::Fallback
        ));
        // Dropping guard (failed probe or cancelled task) keeps fallback active and resets timer.
        drop(guard);
        assert!(f.is_active());
        assert!(matches!(
            f.decide_at(t1 + Duration::from_secs(599)),
            Decision::Fallback
        ));

        // Next window succeeds and restores primary.
        let t2 = t1 + Duration::from_mins(10);
        let Decision::ProbePrimary(guard) = f.decide_at(t2) else {
            panic!("expected ProbePrimary");
        };
        guard.restore_primary();
        assert!(!f.is_active());
        assert!(matches!(f.decide_at(t2), Decision::Primary));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_process_state_syncs_activation_probe_and_restore() {
        let dir = scratch("cross-proc");
        let proc_a = Failover::new(
            "http://primary:7438",
            dummy_endpoint("http://fallback:7438"),
            Some(dir.clone()),
            Duration::from_mins(10),
            Duration::from_secs(3),
        );
        let proc_b = Failover::new(
            "http://primary:7438",
            dummy_endpoint("http://fallback:7438"),
            Some(dir.clone()),
            Duration::from_mins(10),
            Duration::from_secs(3),
        );
        let t0 = UNIX_EPOCH + Duration::from_secs(2_000_000);
        proc_a.activate_fallback_at(t0);

        // Process B sees fallback active immediately and skips primary.
        assert!(proc_b.is_active());
        assert!(matches!(
            proc_b.decide_at(t0 + Duration::from_secs(300)),
            Decision::Fallback
        ));

        // After 10 minutes, Process B probes and restores primary.
        let Decision::ProbePrimary(guard) = proc_b.decide_at(t0 + Duration::from_mins(10)) else {
            panic!("expected ProbePrimary");
        };
        guard.restore_primary();

        // Long-running Process A picks up the restoration from disk.
        assert!(!proc_a.is_active());
        assert!(matches!(
            proc_a.decide_at(t0 + Duration::from_secs(601)),
            Decision::Primary
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritable_state_dir_degrades_to_in_memory() {
        let dir = scratch("unwritable");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();

        let f = Failover::new(
            "http://primary:7438",
            dummy_endpoint("http://fallback:7438"),
            Some(blocker),
            Duration::from_mins(10),
            Duration::from_secs(3),
        );
        let t0 = UNIX_EPOCH + Duration::from_mins(50_000);
        f.activate_fallback_at(t0);
        assert!(f.is_active());
        assert!(matches!(
            f.decide_at(t0 + Duration::from_secs(100)),
            Decision::Fallback
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_and_unreadable_state_files_are_handled_safely() {
        let dir = scratch("corrupt");
        let f = Failover::new(
            "http://primary:7438",
            dummy_endpoint("http://fallback:7438"),
            Some(dir.clone()),
            Duration::from_mins(10),
            Duration::from_secs(3),
        );
        let path = f.state_file.as_ref().unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(path, b"not-a-number").unwrap();
        assert!(matches!(read_timestamp(path), DiskState::Absent));

        // A non-NotFound I/O error (e.g. directory at state path) must not erase active state.
        let t0 = UNIX_EPOCH + Duration::from_mins(50_000);
        f.activate_fallback_at(t0);
        fs::remove_file(path).unwrap();
        fs::create_dir(path).unwrap();
        assert!(matches!(read_timestamp(path), DiskState::Unreadable));
        assert!(f.is_active());
        let _ = fs::remove_dir_all(&dir);
    }
}
