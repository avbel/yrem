//! `yrem hook <event>`: agent lifecycle hooks shared by every harness plugin.
//!
//! Plugins only pipe the harness's event JSON to this command. Everything else lives here:
//! the briefing, the relevance gate, per-session dedup and capture. A hook never fails the
//! session: errors go to stderr and the exit code is always 0.

mod briefing;
pub mod decisions;
pub mod gate;
pub mod lineage;
pub mod nudge;
pub mod project;
pub mod query;
pub mod render;
pub mod settings;
pub mod state;
pub mod transcript;

use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::time::Instant as TokioInstant;

use clap::ValueEnum;
use serde::Deserialize;
use serde_json::Value;

use crate::client::{Client, ThinkRequest};
use crate::config::{Config, Overrides};
use crate::error::Error;
use crate::ops::SessionStartArgs;
use crate::ops::{App, Outbox, RecallArgs, SessionCaptureArgs, SessionEndArgs};
use crate::output;
use crate::secrets;
use gate::Gate;
use lineage::Vetter;
pub use settings::{Maintenance, Settings};
use state::{Kind, Store};

const CANDIDATES: u32 = 10;
/// What reading the sources of merged candidates may take; a prompt must not wait on it.
const LINEAGE_BUDGET: Duration = Duration::from_secs(3);
/// Floors for prompts that carry little of their own meaning. In the week to 2026-12-06, 27 of
/// 109 injections fired on messages queued while a turn was running ("go on", "do cleanup"),
/// most of them noise; suggested replies taken as is ("go on") say nothing to search for. In
/// the week to 2026-12-12, when detection missed them, 13 of 23 queued injections were useful
/// ("don't make real bids" brought the no-real-bids rule), so the queued floor is mild and
/// short queued messages still meet the short-prompt floor.
const QUEUED_MIN_SIMILARITY: f64 = 0.55;
const SHORT_PROMPT_WORDS: usize = 6;
const SHORT_MIN_SIMILARITY: f64 = 0.60;
/// A memory injected in this project within the last day comes back only when it matches
/// at least this well.
const COOLDOWN_BYPASS_SIMILARITY: f64 = 0.65;
const CAPTURE_LINES: usize = 40;
const CAPTURE_CHARS: usize = 6000;
/// Per-request timeout for capture and session end; the whole capture is bounded below.
const CAPTURE_REQUEST: Duration = Duration::from_secs(10);
const CAPTURE_BUDGET: Duration = Duration::from_secs(45);
const PRIVATE_MARKERS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "ssh-ed25519 ",
    "ssh-rsa ",
    "ecdsa-sha2-",
];
/// A line whose best stored match is at least this similar is already in memory.
const DUPLICATE_SIMILARITY: f64 = 0.92;

/// Lifecycle event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Event {
    /// Inject the briefing once per session and open a tracked server session.
    SessionStart,
    /// Inject relevant memories not shown yet in this session.
    Prompt,
    /// Capture user turns before compaction (when `YREM_HOOK_CAPTURE=1`).
    PreCompact,
    /// Capture, close the tracked session and run `think`.
    SessionEnd,
    /// Antigravity's turn end: capture as `pre-compact --detach` does, and send a turn that
    /// changed files but stored nothing back once to store what it settled.
    Stop,
}

/// Output format of the calling harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Harness {
    /// Claude Code hook JSON.
    Claude,
    /// Codex hook JSON.
    Codex,
    /// Plain context text, for plugins that inject it themselves.
    Plain,
    /// Antigravity hook JSON: `injectSteps`, and `{}` when there is nothing to inject.
    Antigravity,
}

impl Harness {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Plain => "plain",
            Self::Antigravity => "antigravity",
        }
    }

    /// The agent behind the hook; `Plain` plugins say it through `YREM_HARNESS`.
    fn label(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            other => Some(other.name()),
        }
    }

    /// What stdout must carry when the hook has nothing to say: Antigravity reads every
    /// hook's stdout as JSON.
    fn nothing(self) -> Option<&'static str> {
        (self == Self::Antigravity).then_some("{}")
    }

    /// Antigravity has no session-end event, so a tracked session would never be closed.
    fn ends_sessions(self) -> bool {
        self != Self::Antigravity
    }

    /// Hook output cap in bytes: Claude Code's 10,000 characters, Codex's documented 8,000.
    fn limit(self) -> usize {
        match self {
            Self::Codex => 8_000,
            Self::Claude | Self::Plain | Self::Antigravity => 10_000,
        }
    }
}

/// The event JSON on stdin. Claude Code and Codex send these fields as they are; the aliases
/// are Antigravity's camelCase names.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Input {
    #[serde(alias = "conversationId")]
    pub session_id: String,
    #[serde(alias = "lastUserInput")]
    pub prompt: Option<String>,
    /// `startup`, `resume`, `clear` or `compact`.
    pub source: Option<String>,
    #[serde(alias = "transcriptPath")]
    pub transcript_path: Option<String>,
    /// Working directory of the session; the project comes from it.
    pub cwd: Option<String>,
    /// Antigravity's workspaces. Its hooks run in the plugin's own directory, so the first
    /// workspace, not `cwd`, names the project.
    #[serde(rename = "workspacePaths")]
    pub workspace_paths: Vec<String>,
    /// Antigravity's model call within the current user turn, from 0. `PreInvocation` fires
    /// before every call of the tool loop; only call 0 starts a turn.
    #[serde(rename = "invocationNum")]
    pub invocation_num: Option<u64>,
    /// Why Antigravity's turn ended; `NO_TOOL_CALL` is a normal finish.
    #[serde(rename = "terminationReason")]
    pub termination_reason: Option<String>,
    /// Set while the turn is doing work a `Stop` hook asked for, so it is not asked again.
    #[serde(rename = "continuationActive")]
    pub continuation_active: bool,
    /// User turns, for harnesses without a transcript file.
    pub turns: Vec<Turn>,
}

impl Input {
    fn project_dir(&self) -> Option<&str> {
        self.workspace_paths
            .iter()
            .chain(&self.cwd)
            .map(String::as_str)
            .find(|d| !d.trim().is_empty())
    }
}

/// One conversation turn.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Turn {
    pub role: String,
    pub text: String,
}

impl Input {
    /// Reads the event from stdin; empty when stdin is a terminal or not JSON.
    #[must_use]
    pub fn from_stdin() -> (Self, String) {
        let mut raw = String::new();
        if !std::io::stdin().is_terminal() {
            let _ = std::io::stdin().read_to_string(&mut raw);
        }
        (serde_json::from_str(&raw).unwrap_or_default(), raw)
    }
}

/// Runs one hook. Never fails: diagnostics go to stderr.
pub async fn run(overrides: &Overrides, event: Event, harness: Harness, detach: bool) {
    let (input, raw) = Input::from_stdin();
    if event == Event::Stop
        && let Err(e) = spawn_detached(overrides, Event::PreCompact, harness, &raw)
    {
        eprintln!("yrem hook: cannot detach: {e}");
    }
    if detach {
        if let Err(e) = spawn_detached(overrides, event, harness, &raw) {
            eprintln!("yrem hook: cannot detach: {e}");
        }
    } else if let Some(text) = run_attached(overrides, event, harness, input).await {
        output::print_raw(&text);
        return;
    }
    if let Some(nothing) = harness.nothing() {
        output::print_raw(nothing);
    }
}

/// The hook's stdout, `None` when there is nothing to inject.
async fn run_attached(
    overrides: &Overrides,
    event: Event,
    harness: Harness,
    input: Input,
) -> Option<String> {
    let env = |k: &str| std::env::var(k).ok();
    let Some(store) = Store::from_env(&env) else {
        eprintln!("yrem hook: no state directory (set YREM_HOOK_STATE_DIR)");
        return None;
    };
    let settings = Settings::from_env(&env);
    let project = match input.project_dir() {
        Some(dir) => settings.project_of(Path::new(dir)),
        None => settings.namespace.clone(),
    };
    let headless = is_headless(&env, &input);
    let gate = settings
        .gate
        .clone()
        .with_project(project.clone())
        .with_now(now_secs());
    let hook = Hook {
        overrides,
        harness,
        settings,
        store,
        input,
        project,
        gate,
        headless,
        label: crate::harness::for_hook(&env, harness.label()),
    };
    match hook.handle(event).await {
        Ok(text) => text.map(|t| hook.format(event, &t)),
        Err(e) => {
            if matches!(e.downcast_ref::<Error>(), Some(Error::Unavailable(_))) {
                hook.store.mark_down();
            }
            eprintln!("yrem hook: {e:#}");
            None
        }
    }
}

struct Hook<'a> {
    overrides: &'a Overrides,
    harness: Harness,
    settings: Settings,
    store: Store,
    input: Input,
    /// The explicit namespace, else the project of `cwd`. Capture, the tracked session and
    /// the briefing go to it; recall is only filtered by an explicit namespace.
    project: Option<String>,
    gate: Gate,
    /// Machine-driven session: no briefing, no recall.
    headless: bool,
    /// Stored as `metadata.harness` on what the hook writes.
    label: Option<String>,
}

/// SDK-driven Claude Code runs, `codex exec` and Codex subagents write their own prompts.
fn is_headless(env: &impl Fn(&str) -> Option<String>, input: &Input) -> bool {
    env("CLAUDE_CODE_ENTRYPOINT").is_some_and(|e| e.starts_with("sdk"))
        || input
            .transcript_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .is_some_and(|p| transcript::is_headless_session(Path::new(p)))
}

impl Hook<'_> {
    fn format(&self, event: Event, text: &str) -> String {
        let name = match event {
            Event::SessionStart => "SessionStart",
            Event::Prompt => "UserPromptSubmit",
            Event::PreCompact => "PreCompact",
            Event::SessionEnd => "SessionEnd",
            Event::Stop => "Stop",
        };
        if event == Event::Stop {
            return render::stop_continue(text);
        }
        match self.harness {
            Harness::Plain => text[..text.floor_char_boundary(self.harness.limit())].to_owned(),
            Harness::Claude | Harness::Codex => render::envelope(name, text, self.harness.limit()),
            Harness::Antigravity => render::inject_steps(text, self.harness.limit()),
        }
    }

    fn app(&self, total: Duration) -> anyhow::Result<App> {
        let config = Config::load(self.overrides)?;
        Ok(App::new(Client::with_timeouts(
            &config,
            Duration::from_secs(2),
            total,
        )?)
        .with_harness(self.label.clone()))
    }

    fn session(&self) -> &str {
        &self.input.session_id
    }

    async fn handle(&self, event: Event) -> anyhow::Result<Option<String>> {
        if self.store.server_down() {
            return Ok(None);
        }
        match event {
            Event::SessionStart => self.session_start().await,
            Event::Prompt => self.prompt().await,
            Event::PreCompact => {
                self.capture(&self.app(CAPTURE_REQUEST)?).await?;
                Ok(None)
            }
            Event::SessionEnd => self.session_end().await.map(|()| None),
            Event::Stop => Ok(self.nudge()),
        }
    }

    async fn session_start(&self) -> anyhow::Result<Option<String>> {
        self.store.sweep();
        if let Some(project) = &self.project {
            self.store.set_project(self.session(), project);
        }
        let app = self.app(Duration::from_secs(8))?;
        let track = async {
            if self.settings.track_session && self.harness.ends_sessions() && !self.headless {
                self.track(&app).await;
            }
        };
        let outbox = app.clone().with_outbox(Outbox::from_env(
            &|k| std::env::var(k).ok(),
            app.client.base().as_str(),
        ));
        let (text, (), _) = tokio::join!(
            self.briefing(&app),
            track,
            outbox.flush_outbox(crate::ops::FLUSH_BUDGET)
        );
        text
    }

    /// Opens a tracked server session, keyed by the harness session so each owns its slot.
    async fn track(&self, app: &App) {
        if !self.store.claim_tracking(self.session()) {
            return;
        }
        let base = format!("{}-{}", self.harness.name(), self.session());
        // The id is generated by the harness, not user data; OpenCode's ids trip the
        // high-entropy secret detector.
        let start = |client_id: String| {
            app.session_start(SessionStartArgs {
                namespace: self.project.clone(),
                client_id: Some(client_id),
                force: true,
            })
        };
        let mut resp = start(base.clone()).await;
        // A resumed session whose previous run never ended still holds the slot.
        if let Err(Error::Http { status: 409, .. }) = resp {
            resp = start(format!("{base}-{}", std::process::id())).await;
        }
        match resp.map(|v| {
            v.get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }) {
            Ok(Some(id)) => self.store.set_server_session(self.session(), &id),
            Ok(None) => self.store.release_tracking(self.session()),
            Err(e) => {
                self.store.release_tracking(self.session());
                eprintln!("yrem hook: session start: {e}");
            }
        }
    }

    async fn prompt(&self) -> anyhow::Result<Option<String>> {
        let s = &self.settings;
        if !s.recall || self.headless || self.input.invocation_num.is_some_and(|n| n > 0) {
            return Ok(None);
        }
        let Some(query) = query::build(self.input.prompt.as_deref().unwrap_or_default()) else {
            return Ok(None);
        };
        if self.repeats_prompt() {
            return Ok(None);
        }
        let source = self.prompt_source();
        if source.as_deref() == Some("suggestion_accepted") {
            return Ok(None);
        }
        let queued = source.as_deref() == Some("queued");
        let short = query.split_whitespace().count() < SHORT_PROMPT_WORDS;
        let app = self.app(Duration::from_secs(5))?;
        let resp = app
            .recall(RecallArgs {
                query,
                top_k: Some(CANDIDATES),
                namespace: s.namespace.clone(),
                // The gate rejects most candidates; they should not be strengthened for it.
                skip_reinforce: true,
                ..RecallArgs::default()
            })
            .await?;
        let mut candidates: Vec<&Value> = resp
            .get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|h| self.gate.reject(h).is_none())
            .filter(|h| self.clears_prompt_floor(h, queued, short))
            .collect();
        self.gate.prioritize(&mut candidates);
        let mut vetter = Vetter::new(
            app.client.clone(),
            TokioInstant::now() + LINEAGE_BUDGET,
            !self.gate.include_captured,
        );
        let mut hits: Vec<&Value> = Vec::new();
        for h in candidates {
            if hits.len() == s.top_k {
                break;
            }
            if self.store.has(self.session(), Kind::Seen, rid(h)) || self.cooling(h) {
                continue;
            }
            if !vetter.clean(&lineage::sources_of(h)).await {
                continue;
            }
            // Claiming each rid makes concurrent prompt hooks split the hits instead of
            // injecting the same one twice.
            if self.store.claim(self.session(), Kind::Seen, rid(h)) {
                hits.push(h);
            }
        }
        if let Some(project) = &self.project {
            for h in &hits {
                self.store.mark_injected(project, rid(h));
            }
        }
        Ok(render::recall_text(&hits))
    }

    /// Whether `hit` reaches the floor of a prompt queued mid-turn (every hit) or a short one
    /// (semantic hits; a project hit backed by keyword agreement is precise enough).
    fn clears_prompt_floor(&self, hit: &Value, queued: bool, short: bool) -> bool {
        let cosine = gate::similarity(hit).unwrap_or(0.0);
        if queued && cosine < QUEUED_MIN_SIMILARITY {
            return false;
        }
        !short || cosine >= SHORT_MIN_SIMILARITY || self.gate.passes_by_keyword(hit)
    }

    /// How Claude Code says the prompt arrived, read from its transcript.
    fn prompt_source(&self) -> Option<String> {
        if self.harness != Harness::Claude {
            return None;
        }
        let path = self
            .input
            .transcript_path
            .as_deref()
            .filter(|p| !p.is_empty())?;
        transcript::prompt_source(Path::new(path), self.input.prompt.as_deref()?)
    }

    /// Whether this is another model call of a turn already recalled for. Antigravity says so
    /// with `invocationNum`; without it the prompt text is the only sign.
    fn repeats_prompt(&self) -> bool {
        if self.harness != Harness::Antigravity || self.input.invocation_num.is_some() {
            return false;
        }
        let prompt = self.input.prompt.as_deref().unwrap_or_default();
        let key = format!("{:016x}", fnv1a(prompt));
        !self.store.claim(self.session(), Kind::Prompt, &key)
    }

    /// Whether `hit` was injected in this project within a day and does not match well
    /// enough to be shown again.
    fn cooling(&self, hit: &Value) -> bool {
        self.project
            .as_deref()
            .is_some_and(|p| self.store.cooling(p, rid(hit)))
            && gate::similarity(hit).is_none_or(|s| s < COOLDOWN_BYPASS_SIMILARITY)
    }

    /// The reminder for a finished Antigravity turn that changed files and stored nothing.
    fn nudge(&self) -> Option<String> {
        if self.harness != Harness::Antigravity
            || !self.settings.nudge
            || self.headless
            || self.input.continuation_active
            || self.input.termination_reason.as_deref() != Some("NO_TOOL_CALL")
        {
            return None;
        }
        let path = self
            .input
            .transcript_path
            .as_deref()
            .filter(|p| !p.is_empty())?;
        nudge::read_turn(Path::new(path))
            .needs_nudge()
            .then(|| nudge::reason(self.project.as_deref()))
    }

    async fn session_end(&self) -> anyhow::Result<()> {
        if self.headless {
            return Ok(());
        }
        let app = self.app(CAPTURE_REQUEST)?;
        if let Err(e) = self.capture(&app).await {
            eprintln!("yrem hook: capture: {e:#}");
        }
        if let Some(id) = self.store.take_server_session(self.session()) {
            // No summary: the server would draft memories from it, a second capture path.
            let end = app.session_end(SessionEndArgs {
                session_id: id,
                summary: None,
                force: false,
            });
            if let Err(e) = end.await {
                eprintln!("yrem hook: session end: {e}");
            }
        }
        if self.settings.think {
            let req = ThinkRequest {
                run_consolidation: Some(self.settings.consolidate),
                ..ThinkRequest::default()
            };
            app.client.think(&req).await?;
        }
        Ok(())
    }

    /// Sends the newest user lines not captured before and not already in memory to
    /// `session_capture`.
    ///
    /// A line is claimed (watermarked) only once it is sent, found stored, or can never be
    /// sent (oversized, looks like a secret). Lines left out by the size cap or the deadline
    /// stay unclaimed for the next run.
    async fn capture(&self, app: &App) -> anyhow::Result<()> {
        if !self.settings.capture || self.headless {
            return Ok(());
        }
        let sid = self.session();
        // The project the session started in: by session end its working directory may have
        // moved to a scratch directory, which put 20 captures of one week in `default`.
        let Some(namespace) = self.store.project(sid).or_else(|| self.project.clone()) else {
            return Ok(());
        };
        let deadline = Instant::now() + CAPTURE_BUDGET;
        let fresh: Vec<(String, String)> = self
            .user_lines()
            .into_iter()
            .rev()
            .take(CAPTURE_LINES)
            .map(|l| (format!("{:016x}", fnv1a(&l)), l))
            .filter(|(h, _)| !self.store.has(sid, Kind::Captured, h))
            .collect();
        let mut picked: Vec<(String, String)> = Vec::new();
        let mut size = 0;
        for (hash, line) in fresh {
            if line.len() >= CAPTURE_CHARS
                || looks_private(&line)
                || !secrets::scan(&Value::String(line.clone())).is_empty()
            {
                let _ = self.store.claim(sid, Kind::Captured, &hash);
                continue;
            }
            if size + line.len() >= CAPTURE_CHARS || Instant::now() >= deadline {
                break;
            }
            if self.already_stored(app, &line, &namespace).await? {
                let _ = self.store.claim(sid, Kind::Captured, &hash);
            } else if self.store.claim(sid, Kind::Captured, &hash) {
                size += line.len() + 1;
                picked.push((hash, line));
            }
        }
        if picked.is_empty() {
            return Ok(());
        }
        let summary = picked.iter().rev().fold(String::new(), |mut acc, (_, l)| {
            acc.push_str(l);
            acc.push('\n');
            acc
        });
        let sent = app
            .session_capture(SessionCaptureArgs {
                summary,
                namespace: Some(namespace),
                ..SessionCaptureArgs::default()
            })
            .await;
        if sent.is_err() {
            for (hash, _) in &picked {
                self.store.release(sid, Kind::Captured, hash);
            }
        }
        sent.map(drop).map_err(Into::into)
    }

    fn user_lines(&self) -> Vec<String> {
        match &self.input.transcript_path {
            Some(p) if !p.is_empty() => transcript::user_lines(Path::new(p)),
            _ => self
                .input
                .turns
                .iter()
                .filter(|t| t.role == "user")
                .filter_map(|t| transcript::clean(&t.text))
                .collect(),
        }
    }

    /// Whether `line` is already in memory. An unreachable server stops the capture; any
    /// other failure counts as "not stored".
    async fn already_stored(&self, app: &App, line: &str, namespace: &str) -> crate::Result<bool> {
        let resp = app
            .recall(RecallArgs {
                query: render::clip(line, query::QUERY_CHARS),
                top_k: Some(1),
                namespace: Some(namespace.to_owned()),
                skip_reinforce: true,
                ..RecallArgs::default()
            })
            .await;
        match resp {
            Ok(resp) => Ok(resp
                .get("results")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
                .and_then(gate::similarity)
                .is_some_and(|s| s >= DUPLICATE_SIMILARITY)),
            Err(e @ (Error::Unavailable(_) | Error::Busy(_))) => Err(e),
            Err(_) => Ok(false),
        }
    }
}

/// What a captured line must not carry even when the secret guard passes it: an IPv4 address,
/// an SSH public key, or a mention of a password (where one is kept, how to log in). One week
/// of captures (2026-12) stored a VPS address next to its root-password file and an
/// ssh-ed25519 key.
fn looks_private(line: &str) -> bool {
    let lower = line.to_lowercase();
    PRIVATE_MARKERS.iter().any(|m| lower.contains(m))
        || line
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .any(is_ipv4)
}

fn is_ipv4(word: &str) -> bool {
    let parts: Vec<&str> = word.trim_matches('.').split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

fn rid(hit: &Value) -> &str {
    hit.get("rid").and_then(Value::as_str).unwrap_or_default()
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Stable across builds, unlike `DefaultHasher`, so watermarks survive an upgrade.
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Re-runs this hook in the background and returns, for hosts that clamp handler time.
#[allow(clippy::zombie_processes, reason = "the parent exits right away")]
fn spawn_detached(
    overrides: &Overrides,
    event: Event,
    harness: Harness,
    input: &str,
) -> std::io::Result<()> {
    let event = event
        .to_possible_value()
        .map(|v| v.get_name().to_owned())
        .unwrap_or_default();
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["hook", &event, "--harness", harness.name()]);
    if let Some(c) = &overrides.config {
        cmd.arg("--config").arg(c);
    }
    if let Some(u) = &overrides.url {
        cmd.env("YREM_URL", u);
    }
    if let Some(t) = &overrides.token {
        cmd.env("YREM_TOKEN", t);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes())?;
    }
    Ok(())
}

/// Namespace for writes that name none, from the working directory of the process: the
/// project a hook started there would use, unless its rows are excluded from injection.
#[must_use]
pub fn default_namespace(env: &impl Fn(&str) -> Option<String>, cwd: &Path) -> Option<String> {
    let settings = Settings::from_env(env);
    settings
        .project_of(cwd)
        .filter(|p| !settings.is_excluded(p))
}
