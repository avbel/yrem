//! `YREM_HOOK_*` settings.

use std::path::{Path, PathBuf};

use super::gate::Gate;
use super::project::{self, Names};

/// How often the briefing carries maintenance lines (open conflicts, known gaps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Maintenance {
    Off,
    /// Every briefing.
    Always,
    /// At most once per 24 hours across all sessions.
    #[default]
    Daily,
}

impl Maintenance {
    fn parse(v: &str) -> Option<Self> {
        match v.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => Some(Self::Off),
            "1" | "true" | "yes" | "on" => Some(Self::Always),
            "daily" => Some(Self::Daily),
            _ => None,
        }
    }
}

/// `YREM_HOOK_*` settings.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools, reason = "independent on/off switches")]
pub struct Settings {
    /// An explicit namespace: recall is filtered to it and it is the project.
    pub namespace: Option<String>,
    /// Directory name to project name, for renamed repositories.
    pub aliases: Vec<(String, String)>,
    /// The user's home directory; a session started in it is the `home_namespace` project.
    pub home: Option<PathBuf>,
    /// `YREM_HOME_NAMESPACE`, `home` by default.
    pub home_namespace: String,
    pub digest: bool,
    /// Brief sessions that have no project.
    pub brief_without_project: bool,
    pub decisions: usize,
    /// Recent rows of other projects added to the project's decisions.
    pub other_projects: usize,
    pub maintenance: Maintenance,
    pub recall: bool,
    pub top_k: usize,
    pub gate: Gate,
    pub capture: bool,
    pub think: bool,
    /// Let the session-end `think` merge memories. Off: no server filter keeps auto-captured
    /// prompts out of a merge, and a merge is labelled `source=user` (30 of 44 merges in one week
    /// were made only of captured prompts; one buried a curated fact).
    pub consolidate: bool,
    pub track_session: bool,
    /// Send an Antigravity turn that changed files and stored nothing back once, to store
    /// what it settled.
    pub nudge: bool,
}

impl Settings {
    #[must_use]
    pub fn from_env(env: &impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| {
            env(&format!("YREM_HOOK_{k}"))
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let flag = |k: &str, default: bool| {
            get(k).map_or(default, |v| {
                !matches!(
                    v.to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
        };
        let num = |k: &str, default: usize| get(k).and_then(|v| v.parse().ok()).unwrap_or(default);
        let float = |k: &str, default: f64| get(k).and_then(|v| v.parse().ok()).unwrap_or(default);
        Self {
            namespace: get("NAMESPACE"),
            aliases: get("NAMESPACE_ALIASES").map_or_else(Vec::new, |v| parse_aliases(&v)),
            home: env("HOME")
                .or_else(|| env("USERPROFILE"))
                .filter(|h| !h.trim().is_empty())
                .map(PathBuf::from),
            home_namespace: env("YREM_HOME_NAMESPACE")
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| project::HOME_NAMESPACE.to_owned()),
            digest: flag("DIGEST", true),
            brief_without_project: flag("BRIEF_WITHOUT_PROJECT", false),
            decisions: num("DECISIONS", 5),
            other_projects: num("OTHER_PROJECTS", 0),
            maintenance: get("MAINTENANCE").map_or_else(Maintenance::default, |v| {
                Maintenance::parse(&v).unwrap_or_else(|| {
                    eprintln!(
                        "yrem hook: YREM_HOOK_MAINTENANCE must be 0, 1 or daily; using daily"
                    );
                    Maintenance::Daily
                })
            }),
            recall: flag("RECALL", true),
            top_k: num("TOP_K", 3),
            gate: Gate {
                min_similarity: float("MIN_SIMILARITY", 0.50),
                min_similarity_other: float("MIN_SIMILARITY_OTHER", 0.60),
                include_captured: flag("INJECT_CAPTURED", false),
                excluded_namespaces: get("EXCLUDE_NAMESPACES")
                    .map(|v| {
                        v.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                project: None,
                now: None,
            },
            capture: flag("CAPTURE", false),
            think: flag("THINK", true),
            consolidate: flag("CONSOLIDATE", false),
            track_session: flag("TRACK_SESSION", true),
            nudge: flag("NUDGE", true),
        }
    }
}

impl Settings {
    /// The project of a session working in `dir`: the explicit namespace, else what `dir` is.
    #[must_use]
    pub fn project_of(&self, dir: &Path) -> Option<String> {
        self.namespace.clone().or_else(|| {
            project::resolve_named(
                dir,
                &Names {
                    aliases: &self.aliases,
                    home: self.home.as_deref(),
                    home_namespace: &self.home_namespace,
                },
            )
        })
    }

    /// Whether rows of `namespace` are never shown to the model.
    #[must_use]
    pub fn is_excluded(&self, namespace: &str) -> bool {
        self.gate
            .excluded_namespaces
            .iter()
            .any(|p| namespace.starts_with(p.as_str()))
    }
}

/// `old=new,old2=new2`; entries without both sides are ignored.
fn parse_aliases(v: &str) -> Vec<(String, String)> {
    v.split(',')
        .filter_map(|pair| {
            let (from, to) = pair.split_once('=')?;
            let (from, to) = (from.trim(), to.trim());
            (!from.is_empty() && !to.is_empty()).then(|| (from.to_owned(), to.to_owned()))
        })
        .collect()
}
