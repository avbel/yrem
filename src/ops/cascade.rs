//! Forgetting a server merge. Servers from 0.25 erase the sources with it; older ones keep them,
//! hidden but readable. So a merge is forgotten only with `--cascade`, which gives the same
//! result on both.

use std::collections::{HashSet, VecDeque};

use serde_json::{Map, Value, json};

use super::{App, view};
use crate::client::ForgetRequest;
use crate::error::{Error, Result};
use crate::output::shape;

/// More than this many sources is not a merge worth guessing about.
const MAX_SOURCES: usize = 50;

impl App {
    /// Forgets the merge, then every memory it was merged from. A rerun after a failure finishes
    /// the job: an older server keeps the merge's source list readable, and one that erased it
    /// erased the sources too.
    pub(super) async fn forget_cascade(&self, req: ForgetRequest) -> Result<Value> {
        let sources = self.merge_sources(&req.rid).await?;
        let mut out = shape(self.client.forget(&req).await?);
        self.forget_sources(&sources, req.reason).await?;
        if let Value::Object(o) = &mut out {
            o.insert("cascaded".into(), json!(sources));
        }
        Ok(out)
    }

    /// Refuses `op` when `rid` is a merge. A rid the server does not have is not refused here:
    /// what to answer is the server's call.
    pub(super) async fn refuse_merge(&self, op: &str, rid: &str) -> Result<()> {
        match self.client.memory_get(rid).await {
            Ok(memory) => refuse_merged(op, rid, memory.metadata),
            Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) async fn forget_sources(
        &self,
        sources: &[String],
        reason: Option<String>,
    ) -> Result<()> {
        for rid in sources {
            let source = ForgetRequest {
                rid: rid.clone(),
                namespace: None,
                reason: reason.clone(),
            };
            self.client.forget(&source).await?;
        }
        Ok(())
    }

    /// Every memory still behind the merge `root`, however deep, nearest first. A source the
    /// server no longer has is a leaf: it is listed, and there is nothing behind it to follow.
    /// One that is active again or stands behind another merge is left out: the server brings
    /// back unrelated sources of a merge that lost a conflict, and they are facts of their own.
    pub(super) async fn merge_sources(&self, root: &str) -> Result<Vec<String>> {
        let mut seen = HashSet::from([root.to_owned()]);
        let mut queue: VecDeque<(String, Option<String>)> =
            VecDeque::from([(root.to_owned(), None)]);
        let mut sources = Vec::new();
        while let Some((rid, parent)) = queue.pop_front() {
            let memory = match self.client.memory_get(&rid).await {
                Err(Error::NotFound(_)) if parent.is_some() => {
                    sources.push(rid);
                    continue;
                }
                other => other?,
            };
            if let Some(parent) = &parent {
                if !is_behind(&memory.extra, parent) {
                    continue;
                }
                sources.push(rid.clone());
            }
            for source in consolidated_from(memory.metadata) {
                if !seen.insert(source.clone()) {
                    continue;
                }
                // `seen` also holds `root`.
                if seen.len() > MAX_SOURCES + 1 {
                    return Err(Error::Invalid(format!(
                        "`{root}` was merged from more than {MAX_SOURCES} memories; forget them one by one"
                    )));
                }
                queue.push_back((source, Some(rid.clone())));
            }
        }
        Ok(sources)
    }
}

fn is_behind(source: &Map<String, Value>, merge: &str) -> bool {
    let field = |k: &str| source.get(k).and_then(Value::as_str);
    field("consolidation_status") != Some("active")
        && field("consolidated_into").is_none_or(|into| into == merge)
}

pub(super) fn refuse_merged(op: &str, rid: &str, metadata: Value) -> Result<()> {
    let sources = consolidated_from(metadata);
    if sources.is_empty() {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "{rid} is a merge of {} memories and `{op}` would forget them with it (servers from 0.25 erase them for good): {}. Store again \
         every fact in it that is still true, then retry with cascade=true (CLI: --cascade)",
        sources.len(),
        sources.join(", ")
    )))
}

fn consolidated_from(metadata: Value) -> Vec<String> {
    view::metadata_object(metadata)
        .remove("consolidated_from")
        .and_then(|v| match v {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}
