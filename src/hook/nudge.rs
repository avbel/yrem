//! Antigravity's `Stop` check: a turn that changed files but stored nothing in yrem is sent
//! back once, with a reminder to store what it settled. The Gemini models agy runs ignored a
//! standing `GEMINI.md` rule to do so: 0 writes in 12 conversations in the week to 2026-12-20,
//! while Claude Code, given the same tools, wrote 34.

use std::path::Path;

use serde_json::Value;

use super::transcript;

/// Tools whose call means the turn changed something worth recording. `run_command` is left
/// out: most calls only read (ls, grep, tests), and counting them would nudge almost every turn.
const CHANGE_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "write_to_file",
    "replace_file_content",
    "exit_plan_mode",
];
const WRITE_TOOLS: &[&str] = &["remember", "correct"];
/// A turn's records sit at the end of the transcript; a turn longer than this is judged by its
/// last part, which is where its edits and its memory writes are.
const TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// What the current user turn did, from Antigravity's step records.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TurnActivity {
    pub changed: bool,
    pub stored: bool,
}

impl TurnActivity {
    #[must_use]
    pub fn needs_nudge(self) -> bool {
        self.changed && !self.stored
    }
}

/// Folds step records in order; a typed `USER_INPUT` starts a new turn.
#[must_use]
pub fn turn_activity<'a>(records: impl IntoIterator<Item = &'a Value>) -> TurnActivity {
    let mut turn = TurnActivity::default();
    for record in records {
        if is_user_turn(record) {
            turn = TurnActivity::default();
            continue;
        }
        let calls = record.get("tool_calls").and_then(Value::as_array);
        for call in calls.into_iter().flatten() {
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            if CHANGE_TOOLS.contains(&name) {
                turn.changed = true;
            } else if name == "call_mcp_tool" && is_yrem_write(call.get("args")) {
                turn.stored = true;
            }
        }
    }
    turn
}

/// The current turn of the transcript at `path`; nothing when it cannot be read.
#[must_use]
pub fn read_turn(path: &Path) -> TurnActivity {
    let Some(raw) = transcript::read_tail(path, TAIL_BYTES) else {
        return TurnActivity::default();
    };
    let records: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    turn_activity(&records)
}

/// The system message the model gets when it is sent back.
#[must_use]
pub fn reason(project: Option<&str>) -> String {
    let namespace = project.map_or_else(
        || "the project's namespace".to_owned(),
        |p| format!("namespace `{p}`"),
    );
    format!(
        "yrem memory check (from a hook, not the user): this turn changed files but stored \
         nothing in yrem. If it settled something durable that the code and git history do not \
         show (a user decision, a measured fact, a release or environment state), store it now \
         with the yrem MCP `remember` tool ({namespace}, one specific self-contained fact per \
         call), or `correct` the existing row when a stored fact changed. Never store secrets, \
         code or small talk. If nothing durable came out of this turn, store nothing and end \
         your turn without repeating your answer."
    )
}

fn is_user_turn(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("USER_INPUT")
        && record
            .get("source")
            .and_then(Value::as_str)
            .is_none_or(|s| s.starts_with("USER"))
}

fn is_yrem_write(args: Option<&Value>) -> bool {
    let field = |k: &str| args.and_then(|a| a.get(k)).and_then(Value::as_str);
    field("ServerName") == Some("yrem")
        && field("ToolName").is_some_and(|t| WRITE_TOOLS.contains(&t))
}
