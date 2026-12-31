//! Operations. MCP and CLI both call these; neither contains logic of its own.

mod args;
mod cascade;
mod outbox;
mod view;

use std::collections::HashSet;
use std::io::Read;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout_at};

pub use args::*;
pub use outbox::{Claim as OutboxClaim, Entry as OutboxEntry, Outbox};

use crate::client::{
    AsOfRequest, CaptureRequest, ClaimRequest, ClaimsQuery, Client, ConflictsQuery, CorrectRequest,
    DigestQuery, ForgetRequest, GapsQuery, MemoriesQuery, RecallHit, RecallRequest, RecallResponse,
    RelateRequest, RememberRequest, ResolveRequest, SessionEndRequest, SessionStartRequest,
    SurfaceRequest, TasksQuery, TemporalQuery, ThinkRequest, TriggersQuery,
};
use crate::error::{Error, Result};
use crate::output::shape;
use crate::secrets::guard;
use crate::time::{self, TimeWindow};

/// MCP tool names, in `tools/list` order. Each has a CLI counterpart.
///
/// `graph_edges` is CLI-only: `yantrikdb-server` 0.20 has no HTTP edge query, and an MCP
/// tool that always fails costs tokens and misleads agents.
pub const TOOLS: [&str; 12] = [
    "remember",
    "recall",
    "forget",
    "correct",
    "think",
    "graph_relate",
    "conflict_list",
    "conflict_resolve",
    "session_digest",
    "session_capture",
    "memory_get",
    "memory_current",
];

/// Results the server returns when `top_k` is omitted.
const SERVER_TOP_K: u32 = 10;
/// Over-fetch factor and cap for recalls whose time window is filtered client-side.
const OVERFETCH: u32 = 3;
const MAX_OVERFETCH: u32 = 100;

/// The server has no `dismiss` strategy (it answers 500), so a dismissal is a `keep_both`
/// whose note says so.
fn dismissed_note(note: Option<String>) -> String {
    note.map_or_else(|| "dismissed".to_owned(), |n| format!("dismissed: {n}"))
}

/// Drops the offending value from a serde error, which may be a secret the caller pasted.
///
/// Quoted strings are elided, and so is the name in `unknown field` / `unknown variant`; the
/// expected types and the list of valid names stay.
fn without_values(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut chars = msg.chars();
    let mut hide_tick = msg.starts_with("unknown field `") || msg.starts_with("unknown variant `");
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push_str("\"…\"");
                while let Some(q) = chars.next() {
                    match q {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '`' if hide_tick => {
                hide_tick = false;
                out.push_str("`…`");
                for q in chars.by_ref() {
                    if q == '`' {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Recall candidates `memory_current --query` picks the current row from.
const CURRENT_CANDIDATES: u32 = 10;
/// `metadata.correct_reason` when the caller gives none.
const DEFAULT_CORRECT_REASON: &str = "updated";

/// Queued writes sent after one successful write; the rest wait for the next.
const FLUSH_MAX: usize = 20;
/// What sending queued writes may add to the answer of a write or to a session start.
pub const FLUSH_BUDGET: Duration = Duration::from_secs(5);

/// What one flush of the outbox did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flushed {
    pub sent: usize,
    /// Refused for good and moved to [`Outbox::rejected_dir`].
    pub rejected: usize,
}

/// Shared application state: one HTTP client, cloned cheaply per call.
#[derive(Debug, Clone)]
pub struct App {
    pub client: Client,
    /// Where `remember` and `correct` keep writes the server could not take; `None` fails them.
    pub outbox: Option<Outbox>,
    /// Stored as `metadata.harness` on every write, unless the caller set one.
    pub harness: Option<String>,
    /// Namespace of writes that name none (`remember`, `session_capture`, `graph_relate`).
    pub default_namespace: Option<String>,
    /// `(from, to)` pairs applied to every namespace a caller names.
    pub namespace_aliases: Vec<(String, String)>,
}

impl App {
    #[must_use]
    pub fn new(client: Client) -> Self {
        Self {
            client,
            outbox: None,
            harness: None,
            default_namespace: None,
            namespace_aliases: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_outbox(self, outbox: Option<Outbox>) -> Self {
        Self { outbox, ..self }
    }

    #[must_use]
    pub fn with_harness(self, harness: Option<String>) -> Self {
        Self { harness, ..self }
    }

    #[must_use]
    pub fn with_default_namespace(self, default_namespace: Option<String>) -> Self {
        Self {
            default_namespace,
            ..self
        }
    }

    #[must_use]
    pub fn with_namespace_aliases(self, namespace_aliases: Vec<(String, String)>) -> Self {
        Self {
            namespace_aliases,
            ..self
        }
    }

    fn namespace_or_default(&self, namespace: Option<String>) -> Option<String> {
        self.alias(namespace)
            .or_else(|| self.default_namespace.clone())
    }

    /// `namespace` under its alias (`YREM_HOOK_NAMESPACE_ALIASES`): agents name the directory
    /// of a clone (`fluidd-app`) where the hooks would use the project (`fluidd`).
    fn aliased(&self, namespace: String) -> String {
        self.namespace_aliases
            .iter()
            .find(|(from, _)| *from == namespace)
            .map_or(namespace, |(_, to)| to.clone())
    }

    fn alias(&self, namespace: Option<String>) -> Option<String> {
        namespace.map(|n| self.aliased(n))
    }

    /// Runs an MCP tool by name with raw JSON arguments (`yrem call`).
    ///
    /// # Errors
    /// Unknown tool, arguments that don't match the tool's schema, or the tool's own error.
    pub async fn call(&self, tool: &str, args: Value) -> Result<Value> {
        fn parse<T: serde::de::DeserializeOwned>(tool: &str, v: Value) -> Result<T> {
            serde_json::from_value(v)
                .map_err(|e| Error::Invalid(format!("{tool}: {}", without_values(&e.to_string()))))
        }
        let args = if args.is_null() { json!({}) } else { args };
        match tool {
            "remember" => self.remember(parse(tool, args)?).await,
            "recall" => self.recall(parse(tool, args)?).await,
            "forget" => self.forget(parse(tool, args)?).await,
            "correct" => self.correct(parse(tool, args)?).await,
            "think" => self.think(parse(tool, args)?).await,
            "graph_relate" => self.graph_relate(parse(tool, args)?).await,
            "graph_edges" => self.graph_edges(parse(tool, args)?).await,
            "conflict_list" => self.conflict_list(parse(tool, args)?).await,
            "conflict_resolve" => self.conflict_resolve(parse(tool, args)?).await,
            "session_digest" => self.session_digest(parse(tool, args)?).await,
            "session_capture" => self.session_capture(parse(tool, args)?).await,
            "memory_get" => self.memory_get(parse(tool, args)?).await,
            "memory_current" => self.memory_current(parse(tool, args)?).await,
            other => Err(Error::Invalid(format!(
                "unknown tool `{other}`; one of: {}",
                TOOLS.join(", ")
            ))),
        }
    }

    pub async fn remember(&self, mut args: RememberArgs) -> Result<Value> {
        if args.stdin {
            args.text = Some(read_stdin()?);
        }
        let now = Utc::now();
        let defaults = MemoryInput {
            text: String::new(),
            memory_type: args.memory_type,
            importance: args.importance,
            valence: args.valence,
            certainty: args.certainty,
            domain: args.domain,
            source: args.source,
            namespace: self.namespace_or_default(args.namespace),
            metadata: args.metadata,
            created_at: args.created_at,
            sensitive: args.sensitive.then_some(true),
        };
        match (args.text.take(), args.memories.take()) {
            (Some(_), Some(_)) => Err(Error::Invalid("give `text` or `memories`, not both".into())),
            (None, None) => Err(Error::Invalid("`text` is required".into())),
            (Some(text), None) => {
                let input = MemoryInput { text, ..defaults };
                let mut req = remember_request(input, now, self.harness.as_deref())?;
                req.idempotency_key = args.idempotency_key;
                guard("remember", args.force, &req)?;
                let mut warnings = view::length_warnings(&[&req.text], false);
                if !args.force && req.idempotency_key.is_none() && !view::is_sensitive(&req) {
                    warnings.extend(self.similar_warnings(&req).await);
                }
                // With a key from the first attempt on, a write that landed before its answer
                // timed out is not stored twice when the outbox sends it again.
                if self.outbox.is_some() {
                    req.idempotency_key.get_or_insert_with(Outbox::key);
                }
                match self.client.remember(&req).await {
                    Ok(written) => Ok(self
                        .after_write(view::with_warnings(shape(written), &warnings))
                        .await),
                    Err(e) => self.queue(e, &[OutboxEntry::Remember { request: req }]),
                }
            }
            (None, Some(memories)) => {
                if args.idempotency_key.is_some() {
                    return Err(Error::Invalid(
                        "`idempotency_key` applies to a single memory, not a batch".into(),
                    ));
                }
                if memories.is_empty() {
                    return Err(Error::Invalid("`memories` is empty".into()));
                }
                let mut reqs = memories
                    .into_iter()
                    .map(|m| {
                        let m = MemoryInput {
                            namespace: self.alias(m.namespace),
                            ..m
                        };
                        remember_request(m.or(&defaults), now, self.harness.as_deref())
                    })
                    .collect::<Result<Vec<_>>>()?;
                guard("remember", args.force, &json!({ "memories": &reqs }))?;
                if self.outbox.is_some() {
                    for r in &mut reqs {
                        r.idempotency_key.get_or_insert_with(Outbox::key);
                    }
                }
                let texts: Vec<&str> = reqs.iter().map(|r| r.text.as_str()).collect();
                let warnings = view::length_warnings(&texts, true);
                match self.client.remember_batch(&reqs).await {
                    Ok(written) => Ok(self
                        .after_write(view::with_warnings(shape(written), &warnings))
                        .await),
                    Err(e) => {
                        let entries: Vec<OutboxEntry> = reqs
                            .into_iter()
                            .map(|request| OutboxEntry::Remember { request })
                            .collect();
                        self.queue(e, &entries)
                    }
                }
            }
        }
    }

    /// Warnings from the nearest stored memories (a near-duplicate, or an older line on the same
    /// dated topic). Never fails the write: a recall that errors just means no warning.
    async fn similar_warnings(&self, req: &RememberRequest) -> Vec<String> {
        let found = self
            .recall(RecallArgs {
                query: req.text.chars().take(view::DUPLICATE_QUERY_CHARS).collect(),
                top_k: Some(view::SIMILAR_CANDIDATES),
                namespace: Some(req.namespace.clone().unwrap_or_else(|| "default".into())),
                skip_reinforce: true,
                ..RecallArgs::default()
            })
            .await;
        let hits = found
            .ok()
            .and_then(|f| f.get("results").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        view::similar_warnings(&req.text, &hits)
    }

    pub async fn recall(&self, mut args: RecallArgs) -> Result<Value> {
        if args.stdin {
            args.query = read_stdin()?;
        }
        let query = non_empty("query", args.query)?;
        if let Some(r) = args.min_score_ratio
            && !(r > 0.0 && r <= 1.0)
        {
            return Err(Error::Invalid("`min_score_ratio` must be in (0, 1]".into()));
        }
        if args.top_k == Some(0) {
            return Err(Error::Invalid("`top_k` must be at least 1".into()));
        }
        let window =
            TimeWindow::from_args(args.since.as_deref(), args.until.as_deref(), Utc::now())?;
        let wanted = args.top_k.unwrap_or(SERVER_TOP_K);
        // The server ignores the time window, so the filter below runs on whatever came back:
        // ask for more, then cut to what was asked.
        let top_k = if window.is_some() {
            Some(
                wanted
                    .saturating_mul(OVERFETCH)
                    .min(MAX_OVERFETCH)
                    .max(wanted),
            )
        } else {
            args.top_k
        };
        let req = RecallRequest {
            query,
            top_k,
            memory_type: args.memory_type.map(|t| t.as_str().to_owned()),
            namespace: self.alias(args.namespace),
            domain: args.domain,
            source: None,
            include_superseded: None,
            skip_reinforce: args.skip_reinforce.then_some(true),
            expand_entities: Some(args.expand_entities),
            time_window: window.map(|w| w.as_unix()),
        };
        let (mut resp, expansion_skipped) = self.recall_or_without_expansion(req).await?;
        let hits = &mut resp.results;
        let mut counts = Map::new();
        let mut count = |key: &str, n: usize| {
            if n > 0 {
                counts.insert(key.into(), n.into());
            }
        };
        if let Some(w) = window {
            count(
                "filtered_by_time_window",
                hits.extract_if(.., |h| !h.created_at.is_some_and(|t| w.contains(t)))
                    .count(),
            );
        }
        if let Some(exclude) = &args.refine_exclude {
            let exclude: HashSet<&str> = exclude.iter().map(String::as_str).collect();
            count(
                "filtered_by_refine_exclude",
                hits.extract_if(.., |h| exclude.contains(h.rid.as_str()))
                    .count(),
            );
        }
        if let Some(ratio) = args.min_score_ratio
            && let Some(top) = hits.iter().filter_map(|h| h.score).reduce(f64::max)
        {
            count(
                "filtered_by_min_score_ratio",
                hits.extract_if(.., |h| h.score.unwrap_or(0.0) < ratio * top)
                    .count(),
            );
        }
        if window.is_some() {
            hits.truncate(usize::try_from(wanted).unwrap_or(usize::MAX));
        }
        let key = |v: Option<f64>| v.unwrap_or(f64::NEG_INFINITY);
        match args.order {
            None | Some(Order::Relevance) => {}
            Some(Order::Recency) => {
                hits.sort_by(|a, b| key(b.created_at).total_cmp(&key(a.created_at)));
            }
            Some(Order::FirstMention) => {
                hits.sort_by(|a, b| key(a.created_at).total_cmp(&key(b.created_at)));
            }
            Some(Order::Certainty) => {
                hits.sort_by(|a, b| key(b.certainty).total_cmp(&key(a.certainty)));
            }
        }
        let mut out = serde_json::to_value(&resp).map_err(|e| Error::Decode(e.to_string()))?;
        if let Value::Object(o) = &mut out {
            o.extend(counts);
            if expansion_skipped {
                o.insert("expansion_skipped".into(), "server busy".into());
            }
        }
        Ok(shape(out))
    }

    /// Sends `req`; an expanded recall the server rejects for capacity is sent once more without
    /// expansion. The flag says whether that happened.
    async fn recall_or_without_expansion(
        &self,
        req: RecallRequest,
    ) -> Result<(RecallResponse, bool)> {
        match self.client.recall(&req).await {
            Err(Error::Busy(_)) if req.expand_entities == Some(true) => {
                let cheap = RecallRequest {
                    expand_entities: Some(false),
                    ..req
                };
                Ok((self.client.recall(&cheap).await?, true))
            }
            answer => Ok((answer?, false)),
        }
    }

    /// `recall` as the MCP tool answers it: 300-character snippets unless `full`.
    pub async fn recall_tool(&self, args: RecallArgs) -> Result<Value> {
        let full = args.full;
        let out = self.recall(args).await?;
        Ok(if full { out } else { view::snippets(out) })
    }

    pub async fn forget(&self, args: ForgetArgs) -> Result<Value> {
        let req = ForgetRequest {
            rid: non_empty("rid", args.rid)?,
            namespace: None,
            reason: args.reason,
        };
        guard("forget", args.force, &req)?;
        if args.cascade {
            return self.forget_cascade(req).await;
        }
        self.refuse_merge("forget", &req.rid).await?;
        Ok(shape(self.client.forget(&req).await?))
    }

    /// Native `POST /v1/correct`; on 501, emulated as get → remember → forget. Queued when the
    /// server is unavailable before anything was written.
    pub async fn correct(&self, mut args: CorrectArgs) -> Result<Value> {
        args.metadata_merge = view::with_harness(args.metadata_merge, self.harness.as_deref());
        match self.correct_once(args.clone()).await {
            // The server went away during the cascade: sending now would only wait again.
            Ok(out) if out.get("cascade_queued").is_some() => Ok(out),
            Ok(out) => Ok(self.after_write(out).await),
            Err(e) => self.queue(e, &[OutboxEntry::Correct { args }]),
        }
    }

    /// One `correct`, with no outbox flush after it. When the correction landed but forgetting
    /// the cascade's sources found the server gone, the forgets are queued (forgetting is
    /// idempotent), so a replay never corrects twice.
    async fn correct_once(&self, args: CorrectArgs) -> Result<Value> {
        let rid = non_empty("rid", args.rid)?;
        let reason = args
            .reason
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| DEFAULT_CORRECT_REASON.to_owned());
        let new_text = replacement_text(args.new_text, args.text)?;
        let req = CorrectRequest {
            rid: rid.clone(),
            reason: reason.clone(),
            new_text,
            new_importance: args
                .new_importance
                .map(|v| clamp("new_importance", v, 0.0, 1.0))
                .transpose()?,
            new_valence: args
                .new_valence
                .map(|v| clamp("new_valence", v, -1.0, 1.0))
                .transpose()?,
            metadata_merge: view::flag_sensitive(
                args.metadata_merge,
                args.sensitive.then_some(true),
            ),
        };
        guard("correct", args.force, &req)?;
        let sources = if args.cascade {
            self.merge_sources(&rid).await?
        } else {
            Vec::new()
        };
        let mut out = match self.client.correct(&req).await {
            Ok(v) => {
                let mut v = shape(v);
                if let Value::Object(o) = &mut v {
                    o.insert("emulated".into(), false.into());
                }
                v
            }
            Err(Error::Unsupported { .. }) => self.correct_emulated(req, args.cascade).await?,
            Err(e) => return Err(e),
        };
        if args.cascade {
            let key = match self.forget_sources(&sources, Some(reason.clone())).await {
                Ok(()) => "cascaded",
                Err(e) => {
                    self.queue_forgets(e, &sources, &reason)?;
                    "cascade_queued"
                }
            };
            if let Value::Object(o) = &mut out {
                o.insert(key.into(), json!(sources));
            }
        }
        Ok(out)
    }

    /// Queues forgetting `sources` after `err`, or returns `err` when it cannot.
    fn queue_forgets(&self, err: Error, sources: &[String], reason: &str) -> Result<()> {
        let (Error::Unavailable(_) | Error::Busy(_), Some(outbox)) = (&err, &self.outbox) else {
            return Err(err);
        };
        let entries: Vec<OutboxEntry> = sources
            .iter()
            .map(|rid| OutboxEntry::Forget {
                args: ForgetArgs {
                    rid: rid.clone(),
                    reason: Some(reason.to_owned()),
                    ..ForgetArgs::default()
                },
            })
            .collect();
        outbox.push_all(&entries).map_err(|e| {
            eprintln!(
                "yrem: cannot queue the write in {}: {e}",
                outbox.dir().display()
            );
            err
        })
    }

    /// Keeps `entries` in the outbox when `err` says the server is unavailable or busy; any
    /// other error, or no outbox, is returned as it is.
    fn queue(&self, err: Error, entries: &[OutboxEntry]) -> Result<Value> {
        let (Error::Unavailable(why) | Error::Busy(why), Some(outbox)) = (&err, &self.outbox)
        else {
            return Err(err);
        };
        if let Err(e) = outbox.push_all(entries) {
            eprintln!(
                "yrem: cannot queue the write in {}: {e}",
                outbox.dir().display()
            );
            return Err(err);
        }
        Ok(json!({
            "queued": true,
            "pending": outbox.len(),
            "outbox": outbox.dir(),
            "warnings": [format!(
                "server unavailable ({why}): nothing is stored yet; the write is kept in the \
                 local outbox and sent after the next successful write or session start"
            )],
        }))
    }

    /// `out` of a write that reached the server, which is up now: queued writes follow it.
    async fn after_write(&self, mut out: Value) -> Value {
        let done = self.flush_outbox(FLUSH_BUDGET).await;
        if let Value::Object(o) = &mut out {
            if done.sent > 0 {
                o.insert("outbox_sent".into(), done.sent.into());
            }
            if let Some(outbox) = self.outbox.as_ref().filter(|_| done.rejected > 0) {
                o.insert(
                    "outbox_rejected".into(),
                    json!({ "count": done.rejected, "dir": outbox.rejected_dir() }),
                );
            }
        }
        out
    }

    /// Sends up to [`FLUSH_MAX`] queued writes, oldest first, within `budget`. Each entry is
    /// claimed first, so concurrent flushes split the work. It stops at the first write the
    /// server cannot take yet (unavailable, a token it rejects, an answer that is not its
    /// JSON) and keeps it; a write the server refuses for good (a rid already corrected, an
    /// invalid request) is set aside with a note on stderr.
    pub async fn flush_outbox(&self, budget: Duration) -> Flushed {
        let mut done = Flushed::default();
        let Some(outbox) = &self.outbox else {
            return done;
        };
        let deadline = Instant::now() + budget;
        for (path, entry) in outbox.pending().into_iter().take(FLUSH_MAX) {
            if Instant::now() >= deadline {
                break;
            }
            let Some(claim) = Outbox::claim(&path) else {
                continue;
            };
            match timeout_at(deadline, self.replay(entry)).await {
                Ok(Ok(())) => {
                    Outbox::finish(claim);
                    done.sent += 1;
                }
                Ok(Err(e)) if !worth_keeping(&e) => match outbox.reject(claim) {
                    Ok(kept) => {
                        eprintln!(
                            "yrem: a queued write was refused and is kept in {}: {e}",
                            kept.display()
                        );
                        done.rejected += 1;
                    }
                    Err(io) => eprintln!(
                        "yrem: a queued write was refused ({e}) and cannot be moved out of \
                             the outbox: {io}"
                    ),
                },
                Ok(Err(_)) | Err(_) => {
                    Outbox::release(claim);
                    break;
                }
            }
        }
        done
    }

    /// A queued write, sent once more. A `remember` carries the idempotency key it was first
    /// sent with, so the server stores it once however often it arrives.
    async fn replay(&self, entry: OutboxEntry) -> Result<()> {
        match entry {
            OutboxEntry::Remember { request } => self.client.remember(&request).await.map(drop),
            OutboxEntry::Correct { args } => self.correct_once(args).await.map(drop),
            // A source of a cascade that was already accepted, so a merge is not refused here.
            OutboxEntry::Forget { args } => self.forget_sources(&[args.rid], args.reason).await,
        }
    }

    async fn correct_emulated(&self, req: CorrectRequest, cascade: bool) -> Result<Value> {
        let old = self.client.memory_get(&req.rid).await?;
        refuse_inactive(&req.rid, &old.extra)?;
        if !cascade {
            cascade::refuse_merged("correct", &req.rid, old.metadata.clone())?;
        }
        let mut metadata = view::without_consolidation(view::metadata_object(old.metadata));
        metadata.extend(req.metadata_merge.unwrap_or_default());
        metadata.insert("corrects".into(), req.rid.clone().into());
        metadata.insert("correct_reason".into(), req.reason.into());
        metadata.insert(
            "corrected_at".into(),
            Utc::now()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                .into(),
        );
        let new = RememberRequest {
            text: req.new_text.unwrap_or(old.text),
            memory_type: old.memory_type,
            importance: req.new_importance.or(old.importance),
            valence: req.new_valence.or(old.valence),
            certainty: old.certainty,
            domain: old.domain.filter(|s| !s.is_empty()),
            source: old.source.filter(|s| !s.is_empty()),
            namespace: old.namespace.filter(|s| !s.is_empty()),
            emotional_state: old.emotional_state,
            metadata: Some(metadata),
            created_at: old.created_at,
            idempotency_key: None,
        };
        let written = self.client.remember(&new).await?;
        let new_rid = written["rid"]
            .as_str()
            .ok_or_else(|| Error::Decode("remember: no `rid` in response".into()))?
            .to_owned();
        let forget = ForgetRequest {
            rid: req.rid.clone(),
            namespace: None,
            reason: Some(format!("corrected by {new_rid}")),
        };
        if let Err(e) = self.client.forget(&forget).await {
            return Err(Error::PartialCorrect {
                old_rid: req.rid,
                new_rid,
                cascade,
                source: Box::new(e),
            });
        }
        Ok(json!({ "old_rid": req.rid, "new_rid": new_rid, "emulated": true }))
    }

    /// Conflict scan; consolidation only when asked for. The server's default merges, and its
    /// merges joined unrelated curated facts and revived corrected text (audit 2026-12-12).
    pub async fn think(&self, args: ThinkArgs) -> Result<Value> {
        let req = ThinkRequest {
            run_consolidation: Some(args.consolidate),
            ..ThinkRequest::default()
        };
        Ok(shape(self.client.think(&req).await?))
    }

    pub async fn graph_relate(&self, args: GraphRelateArgs) -> Result<Value> {
        let req = RelateRequest {
            entity: non_empty("src", args.src)?,
            target: non_empty("dst", args.dst)?,
            relationship: non_empty("rel_type", args.rel_type)?,
            weight: args
                .weight
                .map(|w| clamp("weight", w, 0.0, 1.0))
                .transpose()?,
            namespace: self.namespace_or_default(args.namespace),
        };
        guard("graph_relate", args.force, &req)?;
        Ok(shape(self.client.relate(&req).await?))
    }

    pub async fn graph_edges(&self, args: GraphEdgesArgs) -> Result<Value> {
        let entity = non_empty("entity", args.entity)?;
        Ok(shape(self.client.graph_edges(&entity).await?))
    }

    pub async fn conflict_list(&self, args: ConflictListArgs) -> Result<Value> {
        let q = ConflictsQuery {
            status: args.status,
            conflict_type: None,
            entity: args.entity,
            namespace: self.alias(args.namespace),
            limit: args.limit,
        };
        Ok(shape(self.client.conflicts(&q).await?))
    }

    pub async fn conflict_resolve(&self, args: ConflictResolveArgs) -> Result<Value> {
        let id = non_empty("id", args.id)?;
        if args.strategy == Strategy::Merge
            && args.new_text.as_deref().is_none_or(|t| t.trim().is_empty())
        {
            return Err(Error::Invalid("strategy `merge` needs `new_text`".into()));
        }
        let note = if args.strategy == Strategy::Dismiss {
            Some(dismissed_note(args.note))
        } else {
            args.note
        };
        let req = ResolveRequest {
            strategy: args.strategy.as_str().to_owned(),
            winner_rid: None,
            new_text: args.new_text,
            resolution_note: note,
        };
        guard("conflict_resolve", args.force, &req)?;
        Ok(shape(self.client.resolve_conflict(&id, &req).await?))
    }

    pub async fn conflict_dismiss(&self, args: ConflictDismissArgs) -> Result<Value> {
        self.conflict_resolve(ConflictResolveArgs {
            id: args.id,
            strategy: Strategy::Dismiss,
            new_text: None,
            note: args.note,
            force: args.force,
        })
        .await
    }

    pub async fn session_digest(&self, args: SessionDigestArgs) -> Result<Value> {
        let q = DigestQuery {
            namespace: self.alias(args.namespace),
            include_gaps: args.include_gaps.then_some(true),
            ..DigestQuery::default()
        };
        Ok(shape(decode_maintenance(
            self.client.session_digest(&q).await?,
        )))
    }

    pub async fn session_capture(&self, mut args: SessionCaptureArgs) -> Result<Value> {
        if args.stdin {
            args.summary = read_stdin()?;
        }
        let req = CaptureRequest {
            summary: non_empty("summary", args.summary)?,
            namespace: self.namespace_or_default(args.namespace),
            domain: args.domain,
            metadata: view::with_harness(None, self.harness.as_deref()),
        };
        guard("session_capture", args.force, &req)?;
        Ok(shape(self.client.session_capture(&req).await?))
    }

    pub async fn session_start(&self, args: SessionStartArgs) -> Result<Value> {
        let req = SessionStartRequest {
            namespace: self.alias(args.namespace),
            client_id: args.client_id,
        };
        guard("session_start", args.force, &req)?;
        Ok(shape(self.client.session_start(&req).await?))
    }

    pub async fn session_end(&self, args: SessionEndArgs) -> Result<Value> {
        let id = non_empty("session_id", args.session_id)?;
        let req = SessionEndRequest {
            summary: args.summary,
        };
        guard("session_end", args.force, &req)?;
        Ok(shape(self.client.session_end(&id, &req).await?))
    }

    pub async fn memory_get(&self, args: MemoryGetArgs) -> Result<Value> {
        let rid = non_empty("rid", args.rid)?;
        let memory = self.client.memory_get(&rid).await?;
        Ok(shape(
            serde_json::to_value(memory).map_err(|e| Error::Decode(e.to_string()))?,
        ))
    }

    pub async fn memory_current(&self, args: MemoryCurrentArgs) -> Result<Value> {
        let ns = self.aliased(non_empty("namespace", args.namespace)?);
        let Some(query) = args.query.filter(|q| !q.trim().is_empty()) else {
            return Ok(shape(self.client.current(&ns).await?));
        };
        let req = RecallRequest {
            query,
            top_k: Some(CURRENT_CANDIDATES),
            namespace: Some(ns),
            skip_reinforce: Some(true),
            expand_entities: Some(false),
            ..RecallRequest::default()
        };
        let resp = self.client.recall(&req).await?;
        Ok(json!({ "current": current_on_topic(resp.results) }))
    }

    pub async fn memory_list(&self, args: MemoryListArgs) -> Result<Value> {
        // The server ignores `offset` on a structural listing and answers page one again.
        if args.desc && args.offset.is_some_and(|o| o > 0) {
            return Err(Error::Invalid(
                "--offset does not page a --desc listing: pass the previous answer's next_cursor as --cursor".into(),
            ));
        }
        let q = MemoriesQuery {
            namespace: self.alias(args.namespace),
            domain: args.domain,
            memory_type: args.memory_type.map(|t| t.as_str().to_owned()),
            source: None,
            q: None,
            limit: args.limit,
            offset: args.offset,
            order: args.desc.then(|| "desc".to_owned()),
            since_rid: args.cursor,
        };
        Ok(shape(self.client.memories(&q).await?))
    }

    pub async fn memory_gaps(&self, args: MemoryGapsArgs) -> Result<Value> {
        let q = GapsQuery {
            namespace: self.alias(args.namespace),
            min_count: None,
            limit: args.limit,
        };
        Ok(shape(self.client.gaps(&q).await?))
    }

    pub async fn memory_stats(&self, _args: MemoryStatsArgs) -> Result<Value> {
        Ok(shape(self.client.stats().await?))
    }

    pub async fn temporal_stale(&self, args: TemporalListArgs) -> Result<Value> {
        Ok(shape(
            self.client
                .temporal_stale(&temporal_query(args, |n| self.alias(n)))
                .await?,
        ))
    }

    pub async fn temporal_upcoming(&self, args: TemporalListArgs) -> Result<Value> {
        Ok(shape(
            self.client
                .temporal_upcoming(&temporal_query(args, |n| self.alias(n)))
                .await?,
        ))
    }

    pub async fn temporal_as_of(&self, mut args: TemporalAsOfArgs) -> Result<Value> {
        if args.stdin {
            args.query = read_stdin()?;
        }
        let query = non_empty("query", args.query)?;
        if args.top_k == Some(0) {
            return Err(Error::Invalid("`top_k` must be at least 1".into()));
        }
        let req = AsOfRequest {
            query,
            as_of: time::unix_secs(time::parse(&args.at, Utc::now())?),
            top_k: args.top_k,
            namespace: self.alias(args.namespace),
            memory_type: args.memory_type.map(|t| t.as_str().to_owned()),
        };
        Ok(shape(self.client.temporal_as_of(&req).await?))
    }

    pub async fn trigger_list(&self, args: TriggerListArgs) -> Result<Value> {
        let q = TriggersQuery {
            limit: args.limit,
            trigger_type: None,
        };
        Ok(shape(self.client.triggers(&q).await?))
    }

    pub async fn trigger_history(&self, args: TriggerHistoryArgs) -> Result<Value> {
        let q = TriggersQuery {
            limit: args.limit,
            trigger_type: args.trigger_type,
        };
        Ok(shape(self.client.triggers_history(&q).await?))
    }

    pub async fn trigger_deliver(&self, args: TriggerActionArgs) -> Result<Value> {
        self.trigger_action("deliver", args).await
    }

    pub async fn trigger_acknowledge(&self, args: TriggerActionArgs) -> Result<Value> {
        self.trigger_action("acknowledge", args).await
    }

    pub async fn trigger_act(&self, args: TriggerActionArgs) -> Result<Value> {
        self.trigger_action("act", args).await
    }

    pub async fn trigger_dismiss(&self, args: TriggerActionArgs) -> Result<Value> {
        self.trigger_action("dismiss", args).await
    }

    async fn trigger_action(&self, action: &str, args: TriggerActionArgs) -> Result<Value> {
        let id = non_empty("id", args.id)?;
        Ok(shape(self.client.trigger_action(&id, action).await?))
    }

    pub async fn claim_add(&self, args: ClaimAddArgs) -> Result<Value> {
        let now = Utc::now();
        let unix = |t: Option<String>| {
            t.map(|t| time::parse(&t, now).map(time::unix_secs))
                .transpose()
        };
        let (valid_from, valid_to) = (unix(args.valid_from)?, unix(args.valid_to)?);
        if let (Some(from), Some(to)) = (valid_from, valid_to)
            && from > to
        {
            return Err(Error::Invalid(
                "`valid_from` is later than `valid_to`".into(),
            ));
        }
        let req = ClaimRequest {
            src: non_empty("src", args.src)?,
            rel_type: non_empty("rel_type", args.rel_type)?,
            dst: non_empty("dst", args.dst)?,
            namespace: self.alias(args.namespace),
            polarity: args.polarity,
            modality: args.modality,
            valid_from,
            valid_to,
            confidence_band: args.confidence_band,
            source_memory_rid: args.source_memory_rid,
            weight: args
                .weight
                .map(|w| clamp("weight", w, 0.0, 1.0))
                .transpose()?,
        };
        guard("claim_add", args.force, &req)?;
        Ok(shape(self.client.claim(&req).await?))
    }

    pub async fn claim_list(&self, args: ClaimListArgs) -> Result<Value> {
        let q = ClaimsQuery {
            entity: non_empty("entity", args.entity)?,
            namespace: self.alias(args.namespace),
        };
        Ok(shape(self.client.claims(&q).await?))
    }

    pub async fn procedure_surface(&self, args: ProcedureSurfaceArgs) -> Result<Value> {
        let query = non_empty("query", args.query)?;
        if args.top_k == Some(0) {
            return Err(Error::Invalid("`top_k` must be at least 1".into()));
        }
        let req = SurfaceRequest {
            query,
            top_k: args.top_k,
            domain: args.domain,
            namespace: self.alias(args.namespace),
        };
        Ok(shape(self.client.procedures_surface(&req).await?))
    }

    pub async fn task_list(&self, args: TaskListArgs) -> Result<Value> {
        let q = TasksQuery {
            namespace: self.alias(args.namespace),
            status: args.status,
        };
        Ok(shape(self.client.tasks(&q).await?))
    }
}

/// Server 0.20 sends `last_maintenance` as a JSON-encoded string; decoding it lets
/// `shape` round its floats and add ISO timestamps like everywhere else.
fn decode_maintenance(mut digest: Value) -> Value {
    let decoded = digest
        .get("last_maintenance")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object);
    if let Some(v) = decoded {
        digest["last_maintenance"] = v;
    }
    digest
}

fn temporal_query(
    args: TemporalListArgs,
    alias: impl Fn(Option<String>) -> Option<String>,
) -> TemporalQuery {
    TemporalQuery {
        days: args.days,
        limit: args.limit,
        namespace: alias(args.namespace),
    }
}

/// Whether a queued write that failed with `e` may succeed later. Every variant is listed, so
/// a new one needs a decision.
fn worth_keeping(e: &Error) -> bool {
    match e {
        Error::Unavailable(_)
        | Error::Busy(_)
        | Error::Transport(_)
        | Error::Quota(_)
        | Error::Auth { .. }
        | Error::Decode(_)
        | Error::Unsupported { .. } => true,
        Error::Http { status, .. } => *status >= 500 || matches!(status, 408 | 429),
        Error::NotFound(_)
        | Error::Invalid(_)
        | Error::Sensitive { .. }
        | Error::PartialCorrect { .. } => false,
    }
}

fn remember_request(
    m: MemoryInput,
    now: chrono::DateTime<Utc>,
    harness: Option<&str>,
) -> Result<RememberRequest> {
    Ok(RememberRequest {
        text: non_empty("text", m.text)?,
        memory_type: m.memory_type.map(|t| t.as_str().to_owned()),
        importance: m
            .importance
            .map(|v| clamp("importance", v, 0.0, 1.0))
            .transpose()?,
        valence: m
            .valence
            .map(|v| clamp("valence", v, -1.0, 1.0))
            .transpose()?,
        certainty: m
            .certainty
            .map(|v| clamp("certainty", v, 0.0, 1.0))
            .transpose()?,
        domain: m.domain,
        source: m.source,
        namespace: m.namespace,
        emotional_state: None,
        metadata: view::with_harness(view::flag_sensitive(m.metadata, m.sensitive), harness),
        created_at: m
            .created_at
            .map(|t| time::parse(&t, now).map(time::unix_secs))
            .transpose()?,
        idempotency_key: None,
    })
}

fn non_empty(name: &str, s: String) -> Result<String> {
    if s.trim().is_empty() {
        Err(Error::Invalid(format!("`{name}` must not be empty")))
    } else {
        Ok(s)
    }
}

fn clamp(name: &str, v: f64, min: f64, max: f64) -> Result<f64> {
    if v.is_finite() {
        Ok(v.clamp(min, max))
    } else {
        Err(Error::Invalid(format!("`{name}` must be a finite number")))
    }
}

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(|e| Error::Invalid(format!("reading stdin: {e}")))?;
    Ok(s.trim_end().to_owned())
}

/// The replacement text of a `correct` that may name it `new_text`, `text` or both.
fn replacement_text(new_text: Option<String>, text: Option<String>) -> Result<Option<String>> {
    let text = match (new_text, text) {
        (Some(a), Some(b)) if a != b => {
            return Err(Error::Invalid(
                "`new_text` and `text` differ: pass the replacement once, as `new_text`".into(),
            ));
        }
        (a, b) => a.or(b),
    };
    if text.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return Err(Error::Invalid("`new_text` must not be empty".into()));
    }
    Ok(text)
}

/// A correction must replace the active row: correcting a row that was already corrected
/// left two active successors of one fact (audit 2026-12-12).
fn refuse_inactive(rid: &str, extra: &Map<String, Value>) -> Result<()> {
    let status = extra
        .get("consolidation_status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    if status == "active" {
        return Ok(());
    }
    let next = match extra.get("consolidated_into").and_then(Value::as_str) {
        Some(into) => format!("it was merged into {into}; correct that row"),
        None => "recall the topic and correct the active row".to_owned(),
    };
    Err(Error::Invalid(format!(
        "{rid} is {status}, not active: {next}"
    )))
}

/// The newest hit on the best hit's topic (`topic::dated_topic`), or the best hit when it has
/// no dated topic: unrelated hits never share a topic of `None`.
fn current_on_topic(hits: Vec<RecallHit>) -> Option<RecallHit> {
    let mut hits = hits.into_iter();
    let best = hits.next()?;
    let Some(topic) = crate::topic::dated_topic(&best.text) else {
        return Some(best);
    };
    // Rids are UUIDv7: a later rid was written later.
    Some(
        hits.filter(|h| crate::topic::dated_topic(&h.text).as_deref() == Some(topic.as_str()))
            .fold(best, |cur, h| if h.rid > cur.rid { h } else { cur }),
    )
}

#[cfg(test)]
mod tests {
    use super::without_values;

    #[test]
    fn quoted_values_are_elided_through_escapes_up_to_the_closing_quote() {
        assert_eq!(
            without_values(r#"invalid type: string "a\"b secret", expected u32 at "x""#),
            r#"invalid type: string "…", expected u32 at "…""#
        );
    }

    #[test]
    fn only_the_first_backticked_name_of_an_unknown_field_is_elided() {
        assert_eq!(
            without_values("unknown field `secret`, expected one of `a`, `b`"),
            "unknown field `…`, expected one of `a`, `b`"
        );
        assert_eq!(
            without_values("unknown variant `secret`, expected `a` or `b`"),
            "unknown variant `…`, expected `a` or `b`"
        );
    }

    #[test]
    fn backticks_stay_when_the_message_is_not_an_unknown_name() {
        assert_eq!(without_values("missing field `rid`"), "missing field `rid`");
    }
}
