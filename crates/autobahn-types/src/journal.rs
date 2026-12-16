//! Engineering journal entries (`docs/journal/*.md`) as autobahn-client's
//! `journal-sync` sends them and the server stores them (docs/design.md,
//! "Journal sync"). The client and the server use the same limits and the
//! same frontmatter parser, so what `--dry-run` reports is what is stored.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// The directory entries are read from, with its trailing slash.
pub const JOURNAL_DIR: &str = "docs/journal/";

/// Largest entry kept, in bytes of markdown.
pub const MAX_ENTRY_BYTES: usize = 256 * 1024;

/// Most entries kept for one project.
pub const MAX_ENTRIES: usize = 1_000;

/// Most bytes of markdown kept for one project, all entries together. Bounds
/// the one request a first sync sends and the write transaction it runs in.
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

const MAX_PATH_BYTES: usize = 255;
const MAX_STATUS_CHARS: usize = 40;

/// Whether `path` is one a journal entry can have: a `.md` file directly in
/// [`JOURNAL_DIR`] other than its `README.md`, with no control characters.
pub fn valid_entry_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && path.strip_prefix(JOURNAL_DIR).is_some_and(|name| {
            name.len() > ".md".len()
                && name.ends_with(".md")
                && name != "README.md"
                && !name.contains('/')
                && !name.chars().any(char::is_control)
        })
}

/// What an entry's markdown says about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryMeta {
    /// The first level-1 heading, if there is one.
    pub title: Option<String>,
    /// Frontmatter `status`, e.g. `open`, `shipped`, `no-go`, `superseded`.
    pub status: Option<String>,
    /// Frontmatter `opened` and `updated`, as `YYYY-MM-DD`.
    pub opened: Option<String>,
    pub updated: Option<String>,
    /// What is missing from or malformed in the frontmatter. A field named
    /// here is `None`. `opened` and `updated` are reported only when present
    /// and malformed.
    pub problems: Vec<String>,
}

/// Split `text` into its frontmatter lines and the rest. The frontmatter is
/// `None` when the first line is not `---` or no later line closes it; the
/// rest is then the whole text.
fn split_frontmatter(text: &str) -> (Option<Vec<&str>>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next().filter(|l| l.trim_end() == "---") else {
        return (None, text);
    };
    let mut at = first.len();
    let mut front = Vec::new();
    for line in lines {
        at += line.len();
        if line.trim_end() == "---" {
            return (Some(front), &text[at..]);
        }
        front.push(line.trim_end());
    }
    (None, text)
}

/// The entry's markdown without its frontmatter.
pub fn entry_text(text: &str) -> &str {
    split_frontmatter(text).1
}

/// The value of the top-level `key` in frontmatter `lines`: a trailing
/// ` # comment` and one pair of quotes are removed. `None` if the key is not
/// there or has no value.
fn field<'a>(lines: &[&'a str], key: &str) -> Option<&'a str> {
    let raw = lines
        .iter()
        .find_map(|l| l.strip_prefix(key)?.trim_start().strip_prefix(':'))?
        .trim();
    let raw = match raw.chars().next() {
        Some(q @ ('"' | '\'')) => match raw[1..].split_once(q) {
            Some((inner, _)) => inner,
            None => raw,
        },
        Some('#') => "",
        _ => raw.split_once(" #").map_or(raw, |(v, _)| v),
    }
    .trim();
    (!raw.is_empty()).then_some(raw)
}

/// Read an entry's title and frontmatter. Never fails: what cannot be read
/// is `None` and named in `problems`.
pub fn entry_meta(text: &str) -> EntryMeta {
    let (front, rest) = split_frontmatter(text);
    let mut meta = EntryMeta {
        title: title(rest),
        ..Default::default()
    };
    let Some(front) = front else {
        let unclosed = rest.lines().next().is_some_and(|l| l.trim_end() == "---");
        meta.problems.push(if unclosed {
            "frontmatter is not closed".into()
        } else {
            "no frontmatter".into()
        });
        return meta;
    };
    match field(&front, "status") {
        None => meta.problems.push("no status in the frontmatter".into()),
        Some(s)
            if s.chars().count() <= MAX_STATUS_CHARS
                && s.chars()
                    .all(|c| c.is_alphanumeric() || c == '-' || c == '_') =>
        {
            meta.status = Some(s.to_lowercase());
        }
        Some(_) => meta.problems.push("status is not a single word".into()),
    }
    for (key, slot) in [("opened", &mut meta.opened), ("updated", &mut meta.updated)] {
        match field(&front, key) {
            None => {}
            Some(d) if d.len() == 10 && NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok() => {
                *slot = Some(d.to_string());
            }
            Some(_) => meta
                .problems
                .push(format!("{key} is not a YYYY-MM-DD date")),
        }
    }
    meta
}

/// The first level-1 ATX heading outside fenced code, if it has text.
fn title(text: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        match (fence, crate::markdown::fence_marker(line)) {
            (Some((c, n)), Some((mc, mn, closes))) if mc == c && mn >= n && closes => fence = None,
            (Some(_), _) => {}
            (None, Some((c, n, _))) => fence = Some((c, n)),
            (None, None) => {
                if let Some((1, t)) = crate::markdown::atx_heading(line)
                    && !t.trim().is_empty()
                {
                    return Some(t.trim().to_string());
                }
            }
        }
    }
    None
}

/// `GET /api/projects/{KEY}/journal`: what the server holds for a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalState {
    /// The project's current key.
    pub project: String,
    /// The repository recorded on the project.
    pub repo: Option<String>,
    /// The last sync; `None` if there was none.
    pub synced: Option<JournalSynced>,
    /// Stored entries, ordered by path.
    pub entries: Vec<EntryHash>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSynced {
    /// The repository URL the entries were read from.
    pub repo: String,
    /// The commit the stored entries are from.
    pub commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryHash {
    pub path: String,
    /// Lowercase hex sha256 of the entry's markdown.
    pub sha256: String,
}

/// `POST /api/projects/{KEY}/journal`: the project's whole journal at
/// `commit`. The server makes its copy equal to `entries`: it stores the ones
/// with a body, keeps the ones without, and removes every stored entry that
/// is not listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSync {
    /// Fetch URL of the remote the entries were read from, without
    /// credentials. Must be the project's `repo`.
    pub repo: String,
    /// Full commit SHA the entries were read at.
    pub commit: String,
    /// [`JournalSynced::commit`] as the caller read it when it checked that
    /// `commit` is not older. The server refuses the sync if another one
    /// changed it since.
    pub base_commit: Option<String>,
    pub entries: Vec<SyncEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEntry {
    pub path: String,
    pub sha256: String,
    /// The entry's markdown. `None` when the server already has the content
    /// with this hash at this path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// What a sync changed on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSyncAck {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    pub unchanged: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for ok in ["docs/journal/2026-01-02-x.md", "docs/journal/Notes é.md"] {
            assert!(valid_entry_path(ok), "{ok}");
        }
        for bad in [
            "docs/journal/README.md",
            "docs/journal/.md",
            "docs/journal/x.txt",
            "docs/journal/sub/x.md",
            "docs/journal/../x.md",
            "docs/journal/a\nb.md",
            "docs/x.md",
            "",
        ] {
            assert!(!valid_entry_path(bad), "{bad:?}");
        }
        assert!(!valid_entry_path(&format!(
            "docs/journal/{}.md",
            "x".repeat(300)
        )));
    }

    #[test]
    fn reads_frontmatter_and_title() {
        let text = "---\r\nstatus: no-go            # open | shipped | no-go\r\nopened: 2026-01-02\r\n\
                    updated: \"2026-01-03\"\r\ntask: X-1\r\n---\r\n\r\n```\r\n# not this\r\n```\r\n# The title\r\nBody\r\n";
        let m = entry_meta(text);
        assert_eq!(
            m,
            EntryMeta {
                title: Some("The title".into()),
                status: Some("no-go".into()),
                opened: Some("2026-01-02".into()),
                updated: Some("2026-01-03".into()),
                problems: vec![],
            }
        );
        assert!(entry_text(text).starts_with("\r\n```"));
    }

    #[test]
    fn reports_missing_and_malformed_frontmatter() {
        let problems = |t: &str| entry_meta(t).problems;
        assert_eq!(problems("# T\nbody"), ["no frontmatter"]);
        assert_eq!(problems(""), ["no frontmatter"]);
        let unclosed = "---\nstatus: open\n# T\nbody";
        assert_eq!(problems(unclosed), ["frontmatter is not closed"]);
        assert_eq!(entry_meta(unclosed).status, None);
        assert_eq!(entry_text(unclosed), unclosed);
        assert_eq!(
            problems("---\nopened: 2026-01-02\n---\n"),
            ["no status in the frontmatter"]
        );
        assert_eq!(
            problems("---\nstatus:   # todo\n---\n"),
            ["no status in the frontmatter"]
        );
        // A nested key is not the entry's status.
        assert_eq!(
            problems("---\nx:\n  status: open\n---\n"),
            ["no status in the frontmatter"]
        );
        let m = entry_meta("---\nstatus: [a, b]\nopened: 2026-13-02\nupdated: soon\n---\n");
        assert_eq!((m.status, m.opened, m.updated), (None, None, None));
        assert_eq!(
            m.problems,
            [
                "status is not a single word",
                "opened is not a YYYY-MM-DD date",
                "updated is not a YYYY-MM-DD date"
            ]
        );
        // A quote that is never closed, and a multi-byte value.
        assert_eq!(
            problems("---\nstatus: \"open\u{e9}\n---\n"),
            ["status is not a single word"]
        );
    }
}
