//! What a dated state line is about: "fluidd prod deploy" in "Fluidd prod deploy 2026-12-04
//! ~16:03 UTC: …".
//!
//! State that changes (the release running in an environment, the open items of an audit) was
//! logged as a new row per change: 13 deploy rows in 5 days on a real store (2026-12). The old
//! rows kept being recalled as if current, and they matched each other at cosine 0.72-0.84 while
//! an unrelated launch note matched at 0.74, so similarity alone cannot tell an update from a
//! neighbour. The leading words before the date can.

/// At most this many words before the date name the topic; a date further in is part of a
/// sentence, not a log heading.
const MAX_KEY_WORDS: usize = 5;
const MIN_KEY_WORDS: usize = 2;
/// Words that introduce the date of a snapshot: "work, state at 2026-11-19", "item C5 (as of".
const SNAPSHOT_MARKERS: &[(&str, &str)] = &[("as", "of"), ("state", "at")];
/// A heading names a state only with one of these words ("Fluidd prod deploy", "Linux port
/// live-test status"); "Meeting with Alice 2026-12-04" is an event, and the next meeting does not
/// replace it. A snapshot ("as of", "state at") is a state whatever its words.
const STATE_WORDS: &[&str] = &[
    "deploy",
    "deployed",
    "deployment",
    "release",
    "released",
    "prod",
    "production",
    "preprod",
    "staging",
    "status",
    "state",
    "version",
    "setup",
    "stack",
    "live",
];
/// A heading with one of these words is a durable rule or decision that carries its date
/// ("Fluidd task rule (user, 2026-11-13 …"), not a state that the next change replaces.
const DURABLE_WORDS: &[&str] = &[
    "rule",
    "rules",
    "decision",
    "decisions",
    "decided",
    "policy",
    "preference",
];

/// The lowercased words before a leading date, or before "as of <date>" / "state at <date>",
/// when there are 2 to 5 of them; `None` for any other text.
#[must_use]
pub fn dated_topic(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().take(MAX_KEY_WORDS + 3).collect();
    let key_len = words.iter().enumerate().find_map(|(i, w)| {
        if is_date(w) {
            // "(2026-12-04)" or "(user, 2026-11-12" dates a note or credits who said it.
            let attributed = w.starts_with('(')
                || i.checked_sub(1)
                    .is_some_and(|p| words[p].starts_with('(') || words[p].ends_with(','));
            return Some((!attributed).then_some(i));
        }
        let next = words.get(i + 1).copied().map(bare);
        let after = words.get(i + 2).copied();
        SNAPSHOT_MARKERS
            .iter()
            .any(|(a, b)| bare(w) == *a && next.as_deref() == Some(*b))
            .then_some(Some(i))
            .filter(|_| after.is_some_and(is_date))
    })??;
    // "(user, from 2026-10-29)", "(commit 312525f8, engine 2026-11-13.2": the date sits in
    // a remark, after the heading.
    if !(MIN_KEY_WORDS..=MAX_KEY_WORDS).contains(&key_len)
        || words[..key_len].iter().any(|w| w.starts_with('('))
    {
        return None;
    }
    let key: Vec<String> = words[..key_len]
        .iter()
        .map(|w| bare(w))
        .filter(|w| !w.is_empty())
        .collect();
    let snapshot = !is_date(words[key_len]);
    let names_state = snapshot || key.iter().any(|w| STATE_WORDS.contains(&w.as_str()));
    let durable = key.iter().any(|w| DURABLE_WORDS.contains(&w.as_str()));
    (names_state && !durable).then(|| key.join(" "))
}

/// A word without surrounding punctuation, lowercased.
fn bare(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

/// `2026-12-04`, also as `(2026-12-04`, `2026-12-04:` or `2026-12-04,`.
fn is_date(word: &str) -> bool {
    let w = word.trim_start_matches(['(', '[']).as_bytes();
    w.len() >= 10
        && w[..4].iter().all(u8::is_ascii_digit)
        && w[4] == b'-'
        && w[5..7].iter().all(u8::is_ascii_digit)
        && w[7] == b'-'
        && w[8..10].iter().all(u8::is_ascii_digit)
        && w.get(10).is_none_or(|c| !c.is_ascii_digit())
}
