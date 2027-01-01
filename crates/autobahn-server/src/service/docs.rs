//! Knowledge docs: versioned markdown scoped to a customer or a project.

use std::collections::HashSet;

use autobahn_types::markdown::{atx_heading, fence_marker};
use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::memories::suppressed;
use super::memory_search::{self, MemoryFilter};
use super::{EventScope, Service, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{Actor, Detail, Doc, DocHit, DocSummary, KnowledgeSource, ts};

/// Maximum characters per indexed section before splitting at paragraph
/// boundaries.
pub const MAX_SECTION_CHARS: usize = 4_000;

/// Maximum characters of `section_text` returned in a [`DocHit`].
pub const MAX_SECTION_TEXT_CHARS: usize = 1_500;

/// Maximum characters of `section_heading` returned in a [`DocHit`].
pub const MAX_SECTION_HEADING_CHARS: usize = 200;

/// Maximum number of distinct query terms passed to FTS5 in `search_knowledge`
/// after stopword removal.
pub const MAX_QUERY_TERMS: usize = 64;

/// Minimum length (in Unicode scalar values) for prefix wildcard matching (`*`)
/// in `search_knowledge`. Shorter terms (1-2 chars) match exactly so they do
/// not fan out across unrelated words under OR.
const MIN_PREFIX_CHARS: usize = 3;

/// Common English stopwords dropped from `search_knowledge` queries unless
/// every word in the query is a stopword. Kept sorted for `binary_search`.
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "all", "am", "an", "and", "any", "are", "as", "at", "be", "been",
    "before", "being", "between", "both", "but", "by", "can", "could", "did", "do", "does", "each",
    "for", "from", "had", "has", "have", "he", "her", "his", "how", "i", "if", "in", "into", "is",
    "it", "its", "may", "me", "might", "must", "my", "no", "not", "of", "on", "or", "our", "over",
    "shall", "she", "should", "so", "some", "such", "than", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "those", "through", "to", "under", "up", "us", "was", "we",
    "were", "what", "when", "where", "which", "who", "whom", "whose", "why", "will", "with",
    "would", "you", "your",
];

const DOC_SELECT: &str = "SELECT c.slug AS customer, p.key AS project, d.path, d.title, \
    d.current_version AS version, an.display AS updated_by, d.updated_at \
    FROM docs d JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
    JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version \
    JOIN actor_names an ON an.id = v.actor_id WHERE 1=1";

/// Where a doc lives. If `project` is set the doc belongs to that project
/// (and its customer); otherwise `customer` is required.
#[derive(Debug, Clone, Default)]
pub struct DocScope {
    pub customer: Option<String>,
    pub project: Option<String>,
}

/// The arguments of [`Service::search`].
#[derive(Debug, Clone)]
pub struct KnowledgeQuery {
    /// Required unless only memories are searched. Without it they are
    /// listed, last changed first.
    pub query: Option<String>,
    /// With neither field set, everything visible.
    pub scope: DocScope,
    /// Empty: every source, or only memories when `memory` has a filter.
    pub sources: Vec<KnowledgeSource>,
    pub memory: MemoryFilter,
    /// `Full` adds the body to memory hits. No effect on other sources.
    pub detail: Detail,
    /// Clamped to 1..=100.
    pub limit: i64,
}

pub(super) struct ResolvedScope {
    pub(super) customer_id: String,
    pub(super) project_id: Option<String>,
    /// Set when the project was named by a key merged into it: where that
    /// project's docs are now.
    doc_prefix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocSection {
    pub heading: String,
    pub body: String,
}

#[derive(sqlx::FromRow)]
struct DocHitRow {
    source: String,
    customer: String,
    project: Option<String>,
    path: String,
    title: String,
    task: Option<String>,
    task_state: Option<String>,
    author: Option<String>,
    created_at: Option<i64>,
    commit_sha: Option<String>,
    status: Option<String>,
    source_id: String,
    task_id: Option<String>,
    heading: String,
    body: String,
    snippet: String,
}

/// Paths are lowercase segments of a-z, 0-9, '-', '_' joined by '/'. They
/// become file paths in `autobahn export`, so nothing else is allowed.
pub(crate) fn validate_path(path: &str) -> Result<()> {
    let ok = !path.is_empty()
        && path.len() <= 200
        && path.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        });
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "doc path must be '/'-separated segments of a-z, 0-9, '-' or '_', e.g. \"architecture/overview\": {path:?}"
        )))
    }
}

/// Stems of negative English `'t` contractions (e.g. `doesn't` -> `doesn`)
/// treated as stopwords only when written with the `'t` contraction suffix,
/// so standalone words like `won` are not dropped. Kept sorted for
/// `binary_search`.
const STOPWORD_NT_BASES: &[&str] = &[
    "ain", "aren", "can", "couldn", "didn", "doesn", "don", "hadn", "hasn", "haven", "isn",
    "mightn", "mustn", "needn", "oughtn", "shan", "shouldn", "wasn", "weren", "won", "wouldn",
];

fn is_stopword(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    STOPWORDS.binary_search(&lower.as_str()).is_ok()
}

fn is_contraction_suffix(suffix: &str) -> bool {
    matches!(
        suffix.to_ascii_lowercase().as_str(),
        "s" | "t" | "d" | "m" | "ll" | "re" | "ve"
    )
}

fn is_stopword_nt_base(base: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    STOPWORD_NT_BASES.binary_search(&lower.as_str()).is_ok()
}

/// The words of `text` in order, each with whether it is a stopword or the
/// stem of a negative contraction. Splits as [`knowledge_fts_query`] says.
pub(crate) fn knowledge_words(text: &str) -> Vec<(&str, bool)> {
    let is_apostrophe = |c: char| c == '\'' || c == '\u{2019}';
    let mut tokens: Vec<(&str, bool)> = Vec::new();
    for piece in text.split(|c: char| !c.is_alphanumeric() && c != '_' && !is_apostrophe(c)) {
        let trimmed = piece.trim_matches(is_apostrophe);
        if trimmed.is_empty() {
            continue;
        }
        let (stem, negative) = match trimmed.rsplit_once(is_apostrophe) {
            Some((stem, rest)) if is_contraction_suffix(rest) => {
                (stem, rest.eq_ignore_ascii_case("t"))
            }
            _ => (trimmed, false),
        };
        for part in stem.split(is_apostrophe) {
            // FTS5's tokenizer drops `_`, so a part made only of `_` matches
            // nothing.
            if part.chars().any(char::is_alphanumeric) {
                let stop = is_stopword(part) || (negative && is_stopword_nt_base(part));
                tokens.push((part, stop));
            }
        }
    }
    tokens
}

/// Turn free text into an FTS5 OR query for `search_knowledge`.
///
/// Splits on characters other than alphanumerics, `_` and apostrophes, drops
/// English contraction remainders (`'s`, `'t`, `'d`, `'m`, `'ll`, `'re`,
/// `'ve`), drops English stopwords (unless every word is a stopword, in which
/// case all extracted words are kept), deduplicates case-insensitively, caps at
/// [`MAX_QUERY_TERMS`] distinct terms, quotes every term so user input cannot
/// produce an FTS5 syntax error, and appends `*` for prefix matching only on
/// terms of at least [`MIN_PREFIX_CHARS`] characters.
pub(crate) fn knowledge_fts_query(text: &str) -> Option<String> {
    let tokens = knowledge_words(text);
    if tokens.is_empty() {
        return None;
    }
    let has_non_stop = tokens.iter().any(|&(_, stop)| !stop);

    let mut seen = HashSet::with_capacity(tokens.len().min(MAX_QUERY_TERMS));
    let mut terms = Vec::with_capacity(tokens.len().min(MAX_QUERY_TERMS));
    for (w, stop) in tokens {
        if has_non_stop && stop {
            continue;
        }
        if !seen.insert(w.to_lowercase()) {
            continue;
        }
        if w.chars().count() >= MIN_PREFIX_CHARS {
            terms.push(format!("\"{w}\"*"));
        } else {
            terms.push(format!("\"{w}\""));
        }
        if terms.len() >= MAX_QUERY_TERMS {
            break;
        }
    }
    Some(terms.join(" OR "))
}

/// Split markdown `body` into sections on ATX headings (`#`..=`######`) outside
/// fenced code blocks. Text before the first heading is its own section with an
/// empty heading. Sections longer than [`MAX_SECTION_CHARS`] characters are
/// split at paragraph boundaries (falling back to lines and characters for a
/// single oversized block). Always returns at least one section so a doc with
/// an empty body is still indexed by its title.
pub(crate) fn split_sections(body: &str) -> Vec<DocSection> {
    let mut fence: Option<(char, usize)> = None;
    let mut current_heading: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();
    let mut raw: Vec<(String, Vec<&str>)> = Vec::new();

    for line in body.lines() {
        let marker = fence_marker(line);
        let in_code = match (fence, marker) {
            (Some((c, n)), Some((mc, mn, closes))) if mc == c && mn >= n && closes => {
                fence = None;
                true
            }
            (Some(_), _) => true,
            (None, Some((mc, mn, _))) => {
                fence = Some((mc, mn));
                true
            }
            (None, None) => false,
        };
        if !in_code
            && let Some((level, text)) = atx_heading(line)
            && level <= 6
        {
            if current_heading.is_some() || current_lines.iter().any(|l| !l.trim().is_empty()) {
                raw.push((
                    current_heading.take().unwrap_or_default(),
                    std::mem::take(&mut current_lines),
                ));
            } else {
                current_lines.clear();
            }
            current_heading = Some(text.to_string());
            continue;
        }
        current_lines.push(line);
    }

    if current_heading.is_some() || current_lines.iter().any(|l| !l.trim().is_empty()) {
        raw.push((current_heading.unwrap_or_default(), current_lines));
    }

    if raw.is_empty() {
        return vec![DocSection {
            heading: String::new(),
            body: String::new(),
        }];
    }

    let mut out = Vec::with_capacity(raw.len());
    for (heading, lines) in raw {
        let trimmed = trim_blank_lines(&lines);
        let joined = trimmed.join("\n");
        if joined.chars().count() <= MAX_SECTION_CHARS {
            out.push(DocSection {
                heading,
                body: joined,
            });
        } else {
            for chunk in split_long_section(trimmed, MAX_SECTION_CHARS) {
                out.push(DocSection {
                    heading: heading.clone(),
                    body: chunk,
                });
            }
        }
    }
    out
}

fn trim_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |i| i + 1);
    &lines[start..end]
}

fn split_long_section(lines: &[&str], max_chars: usize) -> Vec<String> {
    // Group into paragraphs separated by blank lines outside fenced code blocks.
    let mut paragraphs: Vec<String> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for &line in lines {
        let marker = fence_marker(line);
        let in_code = match (fence, marker) {
            (Some((c, n)), Some((mc, mn, closes))) if mc == c && mn >= n && closes => {
                fence = None;
                true
            }
            (Some(_), _) => true,
            (None, Some((mc, mn, _))) => {
                fence = Some((mc, mn));
                true
            }
            (None, None) => false,
        };
        if !in_code && line.trim().is_empty() {
            if !cur.is_empty() {
                paragraphs.push(cur.join("\n"));
                cur.clear();
            }
        } else {
            cur.push(line);
        }
    }
    if !cur.is_empty() {
        paragraphs.push(cur.join("\n"));
    }

    let mut chunks = Vec::new();
    let mut chunk = String::new();
    let mut chunk_chars = 0usize;

    for para in paragraphs {
        let para_chars = para.chars().count();
        if para_chars > max_chars {
            if !chunk.is_empty() {
                chunks.push(std::mem::take(&mut chunk));
                chunk_chars = 0;
            }
            chunks.extend(split_oversized_paragraph(&para, max_chars));
            continue;
        }
        if !chunk.is_empty() && chunk_chars + 2 + para_chars > max_chars {
            chunks.push(std::mem::take(&mut chunk));
            chunk = para;
            chunk_chars = para_chars;
        } else if chunk.is_empty() {
            chunk = para;
            chunk_chars = para_chars;
        } else {
            chunk.push_str("\n\n");
            chunk.push_str(&para);
            chunk_chars += 2 + para_chars;
        }
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

fn split_oversized_paragraph(para: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;

    for line in para.lines() {
        let line_chars = line.chars().count();
        if line_chars > max_chars {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cur_chars = 0;
            }
            out.extend(split_oversized_line(line, max_chars));
            continue;
        }
        if !cur.is_empty() && cur_chars + 1 + line_chars > max_chars {
            out.push(std::mem::take(&mut cur));
            cur.push_str(line);
            cur_chars = line_chars;
        } else if cur.is_empty() {
            cur.push_str(line);
            cur_chars = line_chars;
        } else {
            cur.push('\n');
            cur.push_str(line);
            cur_chars += 1 + line_chars;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_oversized_line(mut rest: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    while !rest.is_empty() {
        match rest.char_indices().nth(max_chars) {
            None => {
                out.push(rest.to_string());
                break;
            }
            Some((cut, _)) => {
                let prefix = &rest[..cut];
                let split_at = prefix
                    .rfind(|c: char| c.is_whitespace())
                    .filter(|&i| i > 0)
                    .unwrap_or(cut);
                let piece = rest[..split_at].trim_end();
                if !piece.is_empty() {
                    out.push(piece.to_string());
                }
                rest = rest[split_at..].trim_start();
            }
        }
    }
    out
}

fn cap_section_text(text: &str) -> (String, bool) {
    match text.char_indices().nth(MAX_SECTION_TEXT_CHARS) {
        Some((i, _)) => (format!("{}…", text[..i].trim_end()), true),
        None => (text.to_string(), false),
    }
}

fn cap_section_heading(heading: &str) -> Option<String> {
    if heading.is_empty() {
        return None;
    }
    match heading.char_indices().nth(MAX_SECTION_HEADING_CHARS) {
        Some((i, _)) => Some(format!("{}…", heading[..i].trim_end())),
        None => Some(heading.to_string()),
    }
}

/// `a[0], b[0], a[1], b[1], ...`, then the rest of the longer list.
fn alternate<T>(a: Vec<T>, b: Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.into_iter(), b.into_iter());
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() {
            return out;
        }
        out.extend(x);
        out.extend(y);
    }
}

const BACKFILL_CHECK: &str = "SELECT \
    (NOT EXISTS (SELECT 1 FROM knowledge_backfill WHERE source = 'doc') \
     AND EXISTS (SELECT 1 FROM docs) \
     AND NOT EXISTS (SELECT 1 FROM doc_sections_fts WHERE source = 'doc')), \
    (NOT EXISTS (SELECT 1 FROM knowledge_backfill WHERE source = 'handoff') \
     AND EXISTS (SELECT 1 FROM handoffs WHERE group_id IS NULL) \
     AND NOT EXISTS (SELECT 1 FROM doc_sections_fts WHERE source = 'handoff')), \
    (NOT EXISTS (SELECT 1 FROM knowledge_backfill WHERE source = 'review') \
     AND EXISTS (SELECT 1 FROM reviews WHERE findings != '[]') \
     AND NOT EXISTS (SELECT 1 FROM doc_sections_fts WHERE source = 'review'))";

async fn mark_backfill_done(conn: &mut SqliteConnection, source: &str, now: i64) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO knowledge_backfill (source, done_at) VALUES (?, ?)")
        .bind(source)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub(super) async fn delete_indexed_sections(
    conn: &mut SqliteConnection,
    source: &str,
    item_key: &str,
) -> Result<()> {
    let rowids: Vec<i64> = sqlx::query_scalar(
        "SELECT fts_rowid FROM knowledge_fts_rowids WHERE source = ? AND item_key = ?",
    )
    .bind(source)
    .bind(item_key)
    .fetch_all(&mut *conn)
    .await?;
    if rowids.is_empty() {
        return Ok(());
    }
    for rowid in rowids {
        sqlx::query("DELETE FROM doc_sections_fts WHERE rowid = ?")
            .bind(rowid)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query("DELETE FROM knowledge_fts_rowids WHERE source = ? AND item_key = ?")
        .bind(source)
        .bind(item_key)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Index a doc (`source` `doc`) or a journal entry (`journal`) by section.
/// `item_id` is its row id; its old sections must already be deleted.
pub(super) async fn insert_titled_sections(
    conn: &mut SqliteConnection,
    source: &str,
    item_id: &str,
    title: &str,
    body: &str,
) -> Result<()> {
    for (pos, sec) in split_sections(body).into_iter().enumerate() {
        let res = sqlx::query(
            "INSERT INTO doc_sections_fts \
             (source, source_id, task_id, position, title, heading, body) \
             VALUES (?, ?, '', ?, ?, ?, ?)",
        )
        .bind(source)
        .bind(item_id)
        .bind(pos as i64)
        .bind(title)
        .bind(&sec.heading)
        .bind(&sec.body)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO knowledge_fts_rowids (source, item_key, fts_rowid) \
             VALUES (?, ?, ?)",
        )
        .bind(source)
        .bind(item_id)
        .bind(res.last_insert_rowid())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn insert_handoff_sections(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
    body: &str,
) -> Result<()> {
    for (pos, sec) in split_sections(body).into_iter().enumerate() {
        let res = sqlx::query(
            "INSERT INTO doc_sections_fts \
             (source, source_id, task_id, position, title, heading, body) \
             VALUES ('handoff', ?, ?, ?, '', ?, ?)",
        )
        .bind(handoff_id)
        .bind(task_id)
        .bind(pos as i64)
        .bind(&sec.heading)
        .bind(&sec.body)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO knowledge_fts_rowids (source, item_key, fts_rowid) \
             VALUES ('handoff', ?, ?)",
        )
        .bind(task_id)
        .bind(res.last_insert_rowid())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Replace `task_id`'s indexed handoff sections in `doc_sections_fts`.
/// Called in the same transaction when a non-group handoff is inserted or when
/// a review supplies a `corrected_handoff` for the task's latest handoff.
pub(crate) async fn replace_handoff_sections(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
    body: &str,
    now: i64,
) -> Result<()> {
    delete_indexed_sections(conn, "handoff", task_id).await?;
    insert_handoff_sections(conn, task_id, handoff_id, body).await?;
    mark_backfill_done(conn, "handoff", now).await?;
    Ok(())
}

/// Index a review's non-empty `findings` (each split with [`split_sections`] so
/// headings and oversized text are handled consistently). Returns the number of
/// FTS rows inserted.
async fn insert_review_findings(
    conn: &mut SqliteConnection,
    task_id: &str,
    review_id: &str,
    findings: &[String],
) -> Result<usize> {
    let mut pos: i64 = 0;
    for finding in findings {
        if finding.trim().is_empty() {
            continue;
        }
        for sec in split_sections(finding) {
            sqlx::query(
                "INSERT INTO doc_sections_fts \
                 (source, source_id, task_id, position, title, heading, body) \
                 VALUES ('review', ?, ?, ?, '', ?, ?)",
            )
            .bind(review_id)
            .bind(task_id)
            .bind(pos)
            .bind(&sec.heading)
            .bind(&sec.body)
            .execute(&mut *conn)
            .await?;
            pos += 1;
        }
    }
    Ok(pos as usize)
}

/// Index a newly recorded review's findings and, if it carries a
/// `corrected_handoff` for an attempt tied to the task's latest non-group
/// handoff, replace the indexed handoff text with the corrected text.
///
/// Attempt-to-handoff tie rule:
/// 1. If `attempts.handoff_id` is set, the attempt is tied to that handoff.
/// 2. Otherwise, if `attempts.job_id` is set, the attempt is tied to a handoff
///    on the same task whose `session_id = attempts.job_id` and
///    `actor_id = attempts.actor_id`, unless the review is older than the
///    handoff.
/// 3. In addition, a selection handoff written by `select_attempt` is tied to
///    the chosen attempt recorded in `group_selections` (`handoff_id = h.id`
///    and `chosen_attempt_id = a.id`).
/// 4. A handoff written by a selection of none copies the group's base
///    handoff, so the attempts tied to the base handoff are tied to the copy.
/// 5. Otherwise the attempt cannot be tied to a handoff, and the original
///    handoff text stays indexed.
pub(crate) async fn index_review_in_tx(
    conn: &mut SqliteConnection,
    task_id: &str,
    review_id: &str,
    findings: &[String],
    corrected_handoff: Option<&str>,
    now: i64,
) -> Result<()> {
    let inserted = insert_review_findings(conn, task_id, review_id, findings).await?;
    if inserted > 0 {
        mark_backfill_done(conn, "review", now).await?;
    }
    if corrected_handoff.is_some() {
        let latest: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, actor_id, session_id FROM handoffs \
             WHERE task_id = ? AND group_id IS NULL \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((latest_id, latest_actor_id, latest_session_id)) = latest
            && let Some(text) = latest_corrected_handoff(
                conn,
                task_id,
                &latest_id,
                latest_session_id.as_deref(),
                &latest_actor_id,
            )
            .await?
        {
            replace_handoff_sections(conn, task_id, &latest_id, &text, now).await?;
        }
    }
    Ok(())
}

/// The newest non-null `corrected_handoff` from a review of an attempt tied to
/// `handoff_id` under the attempt-to-handoff tie rule.
pub(crate) async fn latest_corrected_handoff(
    conn: &mut SqliteConnection,
    task_id: &str,
    handoff_id: &str,
    session_id: Option<&str>,
    actor_id: &str,
) -> Result<Option<String>> {
    let mut source = (
        handoff_id.to_string(),
        session_id.map(String::from),
        actor_id.to_string(),
    );
    // A selection of none copies the group's base handoff, so a correction of
    // the base handoff applies to the copy.
    while let Some(base) = sqlx::query_as(
        "SELECT b.id, b.session_id, b.actor_id FROM group_selections gs \
         JOIN attempt_groups g ON g.id = gs.group_id \
         JOIN handoffs b ON b.id = g.handoff_id \
         WHERE gs.handoff_id = ? AND gs.chosen_attempt_id IS NULL",
    )
    .bind(&source.0)
    .fetch_optional(&mut *conn)
    .await?
    {
        source = base;
    }
    let (handoff_id, session_id, actor_id) = source;
    Ok(sqlx::query_scalar(
        "SELECT r.corrected_handoff \
         FROM reviews r \
         JOIN attempts a ON a.id = r.attempt_id \
         WHERE a.task_id = ?1 \
           AND r.corrected_handoff IS NOT NULL \
           AND ( \
               a.handoff_id = ?2 \
               OR ( \
                   a.handoff_id IS NULL \
                   AND a.job_id IS NOT NULL \
                   AND ?3 IS NOT NULL \
                   AND a.job_id = ?3 \
                   AND a.actor_id = ?4 \
                   AND r.created_at >= (SELECT created_at FROM handoffs WHERE id = ?2) \
               ) \
               OR EXISTS ( \
                   SELECT 1 FROM group_selections gs \
                   WHERE gs.handoff_id = ?2 \
                     AND gs.chosen_attempt_id = a.id \
               ) \
           ) \
         ORDER BY r.created_at DESC, r.rowid DESC \
         LIMIT 1",
    )
    .bind(task_id)
    .bind(handoff_id)
    .bind(session_id)
    .bind(actor_id)
    .fetch_optional(&mut *conn)
    .await?)
}

impl Service {
    /// Populate `doc_sections_fts` for any source (`doc`, `handoff`, `review`)
    /// that has existing rows not yet indexed (for example after upgrading to
    /// migration 0020 or 0023). Uses a read-only fast path so subsequent starts
    /// take no write lock and do nothing, even when a source has nothing to
    /// index.
    pub(crate) async fn ensure_doc_sections_indexed(&self) -> Result<()> {
        let (need_docs, need_handoffs, need_reviews): (bool, bool, bool) =
            sqlx::query_as(BACKFILL_CHECK).fetch_one(&self.pool).await?;
        if !(need_docs || need_handoffs || need_reviews) {
            return Ok(());
        }
        let mut tx = self.write_tx().await?;
        let (need_docs, need_handoffs, need_reviews): (bool, bool, bool) =
            sqlx::query_as(BACKFILL_CHECK).fetch_one(&mut *tx).await?;
        if !(need_docs || need_handoffs || need_reviews) {
            tx.commit().await?;
            return Ok(());
        }
        let now = self.clock.now();
        let mut docs_count = 0usize;
        let mut handoffs_count = 0usize;
        let mut reviews_count = 0usize;
        if need_docs {
            let docs: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT d.id, v.title, v.body \
                 FROM docs d \
                 JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version",
            )
            .fetch_all(&mut *tx)
            .await?;
            for (doc_id, title, body) in &docs {
                insert_titled_sections(&mut tx, "doc", doc_id, title, body).await?;
            }
            mark_backfill_done(&mut tx, "doc", now).await?;
            docs_count = docs.len();
        }
        if need_handoffs {
            let handoffs: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
                "SELECT h.task_id, h.id, h.actor_id, h.session_id, h.body \
                 FROM handoffs h \
                 WHERE h.group_id IS NULL \
                   AND h.id = ( \
                       SELECT h2.id FROM handoffs h2 \
                       WHERE h2.task_id = h.task_id AND h2.group_id IS NULL \
                       ORDER BY h2.created_at DESC, h2.id DESC LIMIT 1 \
                   )",
            )
            .fetch_all(&mut *tx)
            .await?;
            for (task_id, handoff_id, actor_id, session_id, body) in &handoffs {
                let corrected = latest_corrected_handoff(
                    &mut tx,
                    task_id,
                    handoff_id,
                    session_id.as_deref(),
                    actor_id,
                )
                .await?;
                let effective = corrected.as_deref().unwrap_or(body.as_str());
                insert_handoff_sections(&mut tx, task_id, handoff_id, effective).await?;
            }
            mark_backfill_done(&mut tx, "handoff", now).await?;
            handoffs_count = handoffs.len();
        }
        if need_reviews {
            let reviews: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT a.task_id, r.id, r.findings \
                 FROM reviews r \
                 JOIN attempts a ON a.id = r.attempt_id \
                 WHERE r.findings != '[]'",
            )
            .fetch_all(&mut *tx)
            .await?;
            for (task_id, review_id, findings_json) in &reviews {
                let findings: Vec<String> = serde_json::from_str(findings_json).unwrap_or_default();
                insert_review_findings(&mut tx, task_id, review_id, &findings).await?;
            }
            mark_backfill_done(&mut tx, "review", now).await?;
            reviews_count = reviews.len();
        }
        tx.commit().await?;
        tracing::info!(
            docs = docs_count,
            handoffs = handoffs_count,
            reviews = reviews_count,
            "indexed existing knowledge into doc_sections_fts"
        );
        Ok(())
    }

    async fn resolve_scope(&self, actor: &Actor, scope: &DocScope) -> Result<ResolvedScope> {
        if let Some(key) = &scope.project {
            let p = self.resolve_project(actor, key).await?;
            let doc_prefix: Option<String> = sqlx::query_scalar(
                "SELECT doc_prefix FROM project_key_aliases WHERE key = ? AND merged = 1",
            )
            .bind(key.to_ascii_uppercase())
            .fetch_optional(&self.pool)
            .await?;
            Ok(ResolvedScope {
                customer_id: p.customer_id,
                project_id: Some(p.id),
                doc_prefix,
            })
        } else if let Some(slug) = &scope.customer {
            let c = self.resolve_customer(actor, slug).await?;
            Ok(ResolvedScope {
                customer_id: c.id,
                project_id: None,
                doc_prefix: None,
            })
        } else {
            Err(Error::Invalid(
                "give a project key or a customer slug".into(),
            ))
        }
    }

    fn push_scope(qb: &mut QueryBuilder<Sqlite>, s: &ResolvedScope) {
        qb.push(" AND d.customer_id = ")
            .push_bind(s.customer_id.clone());
        match &s.project_id {
            Some(p) => qb.push(" AND d.project_id = ").push_bind(p.clone()),
            None => qb.push(" AND d.project_id IS NULL"),
        };
    }

    /// Docs in a scope, or every visible doc if neither field is set.
    pub async fn list_docs(&self, actor: &Actor, scope: &DocScope) -> Result<Vec<DocSummary>> {
        let mut qb = QueryBuilder::<Sqlite>::new(DOC_SELECT);
        push_visible(&mut qb, actor, "d.customer_id");
        if scope.customer.is_some() || scope.project.is_some() {
            let s = self.resolve_scope(actor, scope).await?;
            Self::push_scope(&mut qb, &s);
        }
        qb.push(" ORDER BY c.slug, p.key, d.path");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }

    /// The path of the doc `path` means in scope `s`. Under a merged
    /// project's key that is the doc at the prefix its docs moved to, or
    /// `None` if there is none there. Otherwise `path` itself.
    async fn moved_path(
        conn: &mut SqliteConnection,
        s: &ResolvedScope,
        path: &str,
    ) -> Result<Option<String>> {
        let Some(prefix) = &s.doc_prefix else {
            return Ok(Some(path.to_string()));
        };
        Ok(
            sqlx::query_scalar("SELECT path FROM docs WHERE project_id = ? AND path = ?")
                .bind(&s.project_id)
                .bind(format!("{prefix}/{path}"))
                .fetch_optional(conn)
                .await?,
        )
    }

    /// Read a doc at its current version, or at `version`. With a merged
    /// project's key, `path` is first taken as a path in that project, then
    /// as one in the project it was merged into.
    pub async fn read_doc(
        &self,
        actor: &Actor,
        scope: &DocScope,
        path: &str,
        version: Option<i64>,
    ) -> Result<Doc> {
        let s = self.resolve_scope(actor, scope).await?;
        let mut conn = self.pool.acquire().await?;
        let at = Self::moved_path(&mut conn, &s, path)
            .await?
            .unwrap_or_else(|| path.to_string());
        drop(conn);
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT c.slug AS customer, p.key AS project, d.path, v.title, v.version, an.display AS updated_by, \
             v.created_at AS updated_at, v.body \
             FROM docs d JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
             JOIN doc_versions v ON v.doc_id = d.id \
             JOIN actor_names an ON an.id = v.actor_id WHERE d.path = ",
        );
        qb.push_bind(at);
        Self::push_scope(&mut qb, &s);
        match version {
            Some(n) => qb.push(" AND v.version = ").push_bind(n),
            None => qb.push(" AND v.version = d.current_version"),
        };
        qb.build_query_as()
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| Error::NotFound(format!("doc {path:?}")))
    }

    /// Create or update a doc. If `base_version` is given it must equal the
    /// current version (0 for a new doc), or the write fails with a conflict.
    /// With a merged project's key, `path` is a path in that project, so the
    /// doc is written at the prefix its docs moved to, unless `path` already
    /// starts with it.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_doc(
        &self,
        actor: &Actor,
        scope: &DocScope,
        path: &str,
        title: &str,
        body: &str,
        message: &str,
        base_version: Option<i64>,
    ) -> Result<DocSummary> {
        validate_path(path)?;
        if title.trim().is_empty() {
            return Err(Error::Invalid("title is required".into()));
        }
        let s = self.resolve_scope(actor, scope).await?;
        let mut tx = self.write_tx().await?;
        if let Some(id) = &s.project_id {
            super::projects::refuse_merged(&mut tx, id).await?;
        }
        let at = match (Self::moved_path(&mut tx, &s, path).await?, &s.doc_prefix) {
            (Some(at), _) => at,
            (None, Some(prefix)) if !path.starts_with(&format!("{prefix}/")) => {
                format!("{prefix}/{path}")
            }
            (None, _) => path.to_string(),
        };
        let path = at.as_str();
        validate_path(path)?;
        let existing: Option<(String, i64)> = sqlx::query_as(
            "SELECT id, current_version FROM docs WHERE customer_id = ?1 AND path = ?2 \
             AND ((?3 IS NULL AND project_id IS NULL) OR project_id = ?3)",
        )
        .bind(&s.customer_id)
        .bind(path)
        .bind(&s.project_id)
        .fetch_optional(&mut *tx)
        .await?;
        let current = existing.as_ref().map_or(0, |e| e.1);
        if let Some(base) = base_version
            && base != current
        {
            return Err(Error::Conflict(format!(
                "doc {path:?} is at version {current}, not {base}; re-read it and merge your change"
            )));
        }
        let now = self.clock.now();
        let version = current + 1;
        let doc_id = match existing {
            Some((id, _)) => {
                sqlx::query(
                    "UPDATE docs SET title = ?, current_version = ?, updated_at = ? WHERE id = ?",
                )
                .bind(title)
                .bind(version)
                .bind(now)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
                id
            }
            None => {
                let id = new_id();
                sqlx::query(
                    "INSERT INTO docs (id, customer_id, project_id, path, title, current_version, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&s.customer_id)
                .bind(&s.project_id)
                .bind(path)
                .bind(title)
                .bind(version)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        sqlx::query(
            "INSERT INTO doc_versions (doc_id, version, title, body, message, actor_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&doc_id)
        .bind(version)
        .bind(title)
        .bind(body)
        .bind(message)
        .bind(&actor.id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        delete_indexed_sections(&mut tx, "doc", &doc_id).await?;
        insert_titled_sections(&mut tx, "doc", &doc_id, title, body).await?;
        mark_backfill_done(&mut tx, "doc", now).await?;
        let scope = EventScope {
            customer_id: &s.customer_id,
            project_id: s.project_id.as_deref(),
            task_id: None,
            doc_id: Some(&doc_id),
        };
        self.record(
            &mut tx,
            Some(actor),
            scope,
            "doc_written",
            json!({ "version": version, "message": message }),
        )
        .await?;
        let mut qb = QueryBuilder::<Sqlite>::new(DOC_SELECT);
        qb.push(" AND d.id = ").push_bind(doc_id);
        let summary = qb.build_query_as().fetch_one(&mut *tx).await?;
        tx.commit().await?;
        Ok(summary)
    }

    /// [`Service::search`] over every source, with no memory filter.
    pub async fn search_knowledge(
        &self,
        actor: &Actor,
        query: &str,
        scope: &DocScope,
        limit: i64,
    ) -> Result<Vec<DocHit>> {
        self.search_knowledge_sources(actor, query, scope, &[], limit)
            .await
    }

    /// Like [`Service::search_knowledge`], restricted to `sources` (empty means
    /// all sources).
    pub async fn search_knowledge_sources(
        &self,
        actor: &Actor,
        query: &str,
        scope: &DocScope,
        sources: &[KnowledgeSource],
        limit: i64,
    ) -> Result<Vec<DocHit>> {
        self.search(
            actor,
            &KnowledgeQuery {
                query: Some(query.to_string()),
                scope: scope.clone(),
                sources: sources.to_vec(),
                memory: MemoryFilter::default(),
                detail: Detail::Brief,
                limit,
            },
        )
        .await
    }

    /// Full-text search over docs, task handoffs, review findings, synced
    /// journal entries and memories visible to `actor`, matching any
    /// significant query word. The first four are ranked together by weighted
    /// BM25 (title > heading > body), with at most one hit per doc, one per
    /// journal entry and one per task. Memories are ranked by BM25 among
    /// themselves and alternate with the others, best first: scores from two
    /// FTS tables are not comparable.
    pub async fn search(&self, actor: &Actor, q: &KnowledgeQuery) -> Result<Vec<DocHit>> {
        let filtered = q.memory.is_set();
        let mut sections: Vec<KnowledgeSource> = Vec::new();
        for &src in &q.sources {
            if src != KnowledgeSource::Memory && !sections.contains(&src) {
                sections.push(src);
            }
        }
        if filtered && !sections.is_empty() {
            return Err(Error::Invalid(
                "scope, repo, mem_type, status, author, tainted and stale_only filter memories \
                 only; pass sources [\"memory\"], or leave sources out"
                    .into(),
            ));
        }
        let with_memories = q.sources.is_empty() || q.sources.contains(&KnowledgeSource::Memory);
        if q.sources.is_empty() && !filtered {
            sections = KnowledgeSource::SECTIONS.to_vec();
        }
        let query = q.query.as_deref().filter(|t| !t.trim().is_empty());
        if q.query.is_none() && !sections.is_empty() {
            return Err(Error::Invalid(
                "query is required, except to list memories (sources [\"memory\"])".into(),
            ));
        }
        let repo = q.memory.check(&q.scope)?;

        let scope = if q.scope.project.is_some() || q.scope.customer.is_some() {
            Some(self.resolve_scope(actor, &q.scope).await?)
        } else {
            None
        };
        let fts = query.and_then(knowledge_fts_query);
        if fts.is_none() && (query.is_some() || !sections.is_empty()) {
            return Ok(Vec::new());
        }
        let limit = q.limit.clamp(1, 100) as usize;
        // One read transaction, so a memory is returned in the state it was
        // selected in.
        let mut tx = self.pool.begin().await?;
        let now = self.clock.now();
        let mut memories = Vec::new();
        if with_memories && !suppressed(&mut tx, actor, now).await? {
            memories = memory_search::find(
                &mut tx,
                actor,
                fts.as_deref(),
                scope.as_ref(),
                &q.memory,
                repo.as_deref(),
                limit,
                now,
            )
            .await?;
        }
        let mut others = Vec::new();
        if let Some(fts) = &fts
            && !sections.is_empty()
        {
            // What alternating with `memories` leaves room for.
            let room = limit.div_ceil(2).max(limit - memories.len());
            others =
                Self::search_sections(&mut tx, actor, fts, scope.as_ref(), &sections, room).await?;
        }
        memories.truncate(limit - others.len());
        let memories =
            memory_search::load(&mut tx, actor, &memories, fts.as_deref(), q.detail, now).await?;
        Ok(alternate(others, memories))
    }

    /// The part of [`Service::search`] over `doc_sections_fts`.
    async fn search_sections(
        conn: &mut SqliteConnection,
        actor: &Actor,
        q: &str,
        scope: Option<&ResolvedScope>,
        sources: &[KnowledgeSource],
        limit: usize,
    ) -> Result<Vec<DocHit>> {
        // BM25 weights match `doc_sections_fts` columns:
        // (source UNINDEXED, source_id UNINDEXED, task_id UNINDEXED,
        //  position UNINDEXED, title, heading, body).
        // Keep `heading`, `body` and `snippet()` out of the first scan so a
        // broad OR query does not load section text or compute snippets for
        // rows dropped by deduplication or `LIMIT`. Visibility, `t.proposed = 0`,
        // scope and source filters all run inside `ranked` before dedup and
        // `LIMIT`. In the outer query, `CROSS JOIN` and the unary `+` make
        // SQLite scan the matches once instead of running the `MATCH` again for
        // each chosen row.
        let mut qb = QueryBuilder::<Sqlite>::new(
            "WITH ranked AS ( \
                SELECT doc_sections_fts.rowid AS rowid, \
                       doc_sections_fts.source AS source, \
                       doc_sections_fts.source_id AS source_id, \
                       doc_sections_fts.task_id AS task_id, \
                       bm25(doc_sections_fts, 0.0, 0.0, 0.0, 0.0, 5.0, 2.0, 1.0) AS score, \
                       CAST(doc_sections_fts.position AS INTEGER) AS position \
                FROM doc_sections_fts \
                LEFT JOIN docs d \
                    ON doc_sections_fts.source = 'doc' AND d.id = doc_sections_fts.source_id \
                LEFT JOIN tasks t \
                    ON doc_sections_fts.source IN ('handoff', 'review') \
                       AND t.id = doc_sections_fts.task_id \
                LEFT JOIN journal_entries je \
                    ON doc_sections_fts.source = 'journal' \
                       AND je.id = doc_sections_fts.source_id \
                LEFT JOIN projects tp \
                    ON tp.id = COALESCE(t.project_id, je.project_id) \
                WHERE doc_sections_fts MATCH ",
        );
        qb.push_bind(q);
        qb.push(
            " AND ((doc_sections_fts.source = 'doc' AND d.id IS NOT NULL) \
              OR (doc_sections_fts.source = 'journal' AND je.id IS NOT NULL) \
              OR (doc_sections_fts.source IN ('handoff', 'review') \
                  AND t.id IS NOT NULL AND t.proposed = 0))",
        );
        if sources.len() < KnowledgeSource::SECTIONS.len() {
            qb.push(" AND doc_sections_fts.source IN (");
            let mut sep = qb.separated(", ");
            for src in sources {
                sep.push_bind(src.as_str());
            }
            qb.push(")");
        }
        push_visible(&mut qb, actor, "COALESCE(d.customer_id, tp.customer_id)");
        if let Some(s) = scope {
            // Customer scope searches the customer's own docs and all its projects'
            // docs, handoffs, reviews and journal entries.
            qb.push(" AND COALESCE(d.customer_id, tp.customer_id) = ")
                .push_bind(s.customer_id.clone());
            if let Some(p) = &s.project_id {
                qb.push(" AND COALESCE(d.project_id, tp.id) = ")
                    .push_bind(p.clone());
            }
        }
        qb.push(
            "), deduped AS ( \
                SELECT rowid, source, source_id, task_id, score, \
                       ROW_NUMBER() OVER ( \
                           PARTITION BY CASE source \
                                             WHEN 'doc' THEN 'd:' || source_id \
                                             WHEN 'journal' THEN 'j:' || source_id \
                                             ELSE 't:' || task_id END \
                           ORDER BY score ASC, \
                                    CASE source WHEN 'doc' THEN 0 WHEN 'handoff' THEN 1 ELSE 2 END ASC, \
                                    source_id ASC, \
                                    position ASC \
                       ) AS rn \
                FROM ranked \
            ), chosen AS ( \
                SELECT dd.rowid AS rowid, dd.source AS source, \
                       COALESCE(dc.slug, tc.slug) AS customer, \
                       CASE WHEN dd.source = 'doc' THEN dp.key ELSE tp.key END AS project, \
                       COALESCE(d.path, je.path, '') AS path, \
                       COALESCE(d.title, je.title, t.title) AS title, \
                       tp.key || '-' || t.number AS task, \
                       t.state AS task_state, \
                       CASE dd.source \
                           WHEN 'handoff' THEN han.display \
                           WHEN 'review' THEN ran.display \
                           ELSE NULL \
                       END AS author, \
                       CASE dd.source \
                           WHEN 'handoff' THEN h.created_at \
                           WHEN 'review' THEN r.created_at \
                           ELSE NULL \
                       END AS created_at, \
                       js.commit_sha AS commit_sha, \
                       je.status AS status, \
                       dd.score AS score, \
                       dd.source_id AS sort_id, \
                       dd.task_id AS task_id \
                FROM deduped dd \
                LEFT JOIN docs d ON dd.source = 'doc' AND d.id = dd.source_id \
                LEFT JOIN customers dc ON dc.id = d.customer_id \
                LEFT JOIN projects dp ON dp.id = d.project_id \
                LEFT JOIN tasks t ON dd.source IN ('handoff', 'review') AND t.id = dd.task_id \
                LEFT JOIN journal_entries je ON dd.source = 'journal' AND je.id = dd.source_id \
                LEFT JOIN journal_syncs js ON js.project_id = je.project_id \
                LEFT JOIN projects tp ON tp.id = COALESCE(t.project_id, je.project_id) \
                LEFT JOIN customers tc ON tc.id = tp.customer_id \
                LEFT JOIN handoffs h ON dd.source = 'handoff' AND h.id = dd.source_id \
                LEFT JOIN actor_names han ON han.id = h.actor_id \
                LEFT JOIN reviews r ON dd.source = 'review' AND r.id = dd.source_id \
                LEFT JOIN actor_names ran ON ran.id = r.actor_id \
                WHERE dd.rn = 1 \
                ORDER BY dd.score ASC, customer ASC, project ASC, path ASC, task ASC, dd.source ASC, dd.source_id ASC \
                LIMIT ",
        );
        qb.push_bind(limit as i64);
        qb.push(
            ") \
            SELECT ch.source, ch.customer, ch.project, ch.path, ch.title, \
                   ch.task, ch.task_state, ch.author, ch.created_at, ch.commit_sha, ch.status, \
                   ch.sort_id AS source_id, ch.task_id, \
                   doc_sections_fts.heading, doc_sections_fts.body, \
                   COALESCE(NULLIF(snippet(doc_sections_fts, 6, '[', ']', '…', 16), ''), \
                            snippet(doc_sections_fts, -1, '[', ']', '…', 16)) AS snippet \
            FROM doc_sections_fts \
            CROSS JOIN chosen ch \
            WHERE doc_sections_fts MATCH ",
        );
        qb.push_bind(q);
        qb.push(
            " AND ch.rowid = +doc_sections_fts.rowid \
            ORDER BY ch.score ASC, ch.customer ASC, ch.project ASC, ch.path ASC, ch.task ASC, ch.source ASC, ch.sort_id ASC",
        );
        let rows: Vec<DocHitRow> = qb.build_query_as().fetch_all(&mut *conn).await?;
        let mut hits = Vec::with_capacity(rows.len());
        for r in rows {
            let (section_text, section_truncated) = cap_section_text(&r.body);
            let source = KnowledgeSource::parse(&r.source).unwrap_or(KnowledgeSource::Doc);
            // The verdict of the attempt the text belongs to (AB-5332).
            let verdict = match (source, r.task_id.as_deref()) {
                (KnowledgeSource::Handoff, Some(task_id)) => {
                    super::training::handoff_review(conn, task_id, &r.source_id)
                        .await?
                        .map(|rv| rv.verdict)
                }
                (KnowledgeSource::Review, _) => {
                    super::training::review_attempt_verdict(conn, &r.source_id).await?
                }
                _ => None,
            };
            hits.push(DocHit {
                    source,
                    customer: r.customer,
                    project: r.project,
                    path: r.path,
                    title: r.title,
                    task: r.task,
                    task_state: r.task_state,
                    author: r.author,
                    created_at: r.created_at.map(ts::fmt),
                    commit: r.commit_sha,
                    status: r.status,
                    snippet: r.snippet,
                    section_heading: cap_section_heading(&r.heading),
                section_text,
                section_truncated,
                verdict,
                memory: None,
            });
        }
        Ok(hits)
    }

    /// Every doc's current version, for export. Not access-checked; CLI only.
    pub async fn all_docs_for_export(
        &self,
    ) -> Result<Vec<(String, Option<String>, String, String, i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT c.slug, p.key, d.path, v.title, v.version, v.body FROM docs d \
             JOIN customers c ON c.id = d.customer_id LEFT JOIN projects p ON p.id = d.project_id \
             JOIN doc_versions v ON v.doc_id = d.id AND v.version = d.current_version \
             ORDER BY c.slug, p.key, d.path",
        )
        .fetch_all(&self.pool)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopwords_list_is_sorted_and_lowercase() {
        for list in [STOPWORDS, STOPWORD_NT_BASES] {
            for w in list {
                assert_eq!(*w, w.to_ascii_lowercase(), "not lowercase: {w}");
            }
            for pair in list.windows(2) {
                assert!(pair[0] < pair[1], "not sorted: {} >= {}", pair[0], pair[1]);
            }
        }
    }

    #[test]
    fn knowledge_query_handles_names_with_apostrophes_and_bare_underscores() {
        assert_eq!(
            knowledge_fts_query("O'Brien's notes"),
            Some("\"O\" OR \"Brien\"* OR \"notes\"*".into())
        );
        assert_eq!(
            knowledge_fts_query("mightn't oughtn\u{2019}t latency"),
            Some("\"latency\"*".into())
        );
        assert_eq!(knowledge_fts_query("won's"), Some("\"won\"*".into()));
        assert_eq!(
            knowledge_fts_query("won's latency"),
            Some("\"won\"* OR \"latency\"*".into())
        );
        assert_eq!(knowledge_fts_query("why _"), Some("\"why\"*".into()));
        assert_eq!(knowledge_fts_query("_"), None);
    }

    #[test]
    fn knowledge_query_drops_stopwords_and_joins_with_or() {
        assert_eq!(
            knowledge_fts_query("why did plaintext throughput drop"),
            Some("\"plaintext\"* OR \"throughput\"* OR \"drop\"*".into())
        );
        // Deduplicates case-insensitively.
        assert_eq!(
            knowledge_fts_query("Cache cache misses"),
            Some("\"Cache\"* OR \"misses\"*".into())
        );
    }

    #[test]
    fn knowledge_query_falls_back_when_all_stopwords() {
        assert_eq!(
            knowledge_fts_query("why is it on the"),
            Some("\"why\"* OR \"is\" OR \"it\" OR \"on\" OR \"the\"*".into())
        );
        assert_eq!(knowledge_fts_query("OR"), Some("\"OR\"".into()));
    }

    #[test]
    fn knowledge_query_uses_exact_match_for_short_terms() {
        assert_eq!(
            knowledge_fts_query("io latency c db"),
            Some("\"io\" OR \"latency\"* OR \"c\" OR \"db\"".into())
        );
    }

    #[test]
    fn knowledge_query_handles_fts5_syntax_and_punctuation() {
        assert_eq!(knowledge_fts_query("-"), None);
        assert_eq!(knowledge_fts_query("*** \"\" ()"), None);
        assert_eq!(knowledge_fts_query("NEAR("), Some("\"NEAR\"*".into()));
        assert_eq!(
            knowledge_fts_query("\"deploy\"* - NEAR(a b)"),
            Some("\"deploy\"* OR \"NEAR\"* OR \"b\"".into())
        );
    }

    #[test]
    fn split_sections_handles_preamble_headings_and_fences() {
        let md = "\
Intro line before any heading.

# Top
Top body.

## Code example
```sh
# comment inside backtick fence
## also not a heading
echo ok
```
After backtick fence.

~~~markdown
# comment inside tilde fence
~~~
After tilde fence.

### Details ##
Deep body.
";
        let secs = split_sections(md);
        assert_eq!(
            secs,
            vec![
                DocSection {
                    heading: "".into(),
                    body: "Intro line before any heading.".into(),
                },
                DocSection {
                    heading: "Top".into(),
                    body: "Top body.".into(),
                },
                DocSection {
                    heading: "Code example".into(),
                    body: "```sh\n# comment inside backtick fence\n## also not a heading\necho ok\n```\nAfter backtick fence.\n\n~~~markdown\n# comment inside tilde fence\n~~~\nAfter tilde fence.".into(),
                },
                DocSection {
                    heading: "Details".into(),
                    body: "Deep body.".into(),
                },
            ]
        );
    }

    #[test]
    fn split_sections_empty_body_keeps_one_row_for_title() {
        assert_eq!(
            split_sections(""),
            vec![DocSection {
                heading: "".into(),
                body: "".into(),
            }]
        );
        assert_eq!(
            split_sections("   \n\n  "),
            vec![DocSection {
                heading: "".into(),
                body: "".into(),
            }]
        );
    }

    #[test]
    fn split_sections_skips_blank_preamble_before_first_heading() {
        let secs = split_sections("\n\n## First\nhello");
        assert_eq!(
            secs,
            vec![DocSection {
                heading: "First".into(),
                body: "hello".into(),
            }]
        );
    }

    #[test]
    fn split_sections_splits_long_section_at_paragraphs() {
        let p1 = "a".repeat(1_800);
        let p2 = "b".repeat(1_800);
        let p3 = "c".repeat(1_800);
        let md = format!("## Long\n{p1}\n\n{p2}\n\n{p3}");
        let secs = split_sections(&md);
        assert_eq!(secs.len(), 2);
        assert_eq!(secs[0].heading, "Long");
        assert_eq!(secs[0].body, format!("{p1}\n\n{p2}"));
        assert_eq!(secs[1].heading, "Long");
        assert_eq!(secs[1].body, p3);
        assert!(
            secs.iter()
                .all(|s| s.body.chars().count() <= MAX_SECTION_CHARS)
        );
    }

    #[test]
    fn cap_section_text_flags_truncation_at_limit() {
        let exact = "x".repeat(MAX_SECTION_TEXT_CHARS);
        let (t, cut) = cap_section_text(&exact);
        assert!(!cut);
        assert_eq!(t.chars().count(), MAX_SECTION_TEXT_CHARS);

        let over = "x".repeat(MAX_SECTION_TEXT_CHARS + 50);
        let (t, cut) = cap_section_text(&over);
        assert!(cut);
        assert!(t.ends_with('…'));
        assert_eq!(t.chars().count(), MAX_SECTION_TEXT_CHARS + 1);
    }

    #[test]
    fn cap_section_heading_caps_long_headings() {
        assert_eq!(cap_section_heading(""), None);
        let exact = "h".repeat(MAX_SECTION_HEADING_CHARS);
        assert_eq!(cap_section_heading(&exact).as_deref(), Some(exact.as_str()));

        let huge = "h".repeat(100_000);
        let capped = cap_section_heading(&huge).unwrap();
        assert!(capped.ends_with('…'));
        assert_eq!(capped.chars().count(), MAX_SECTION_HEADING_CHARS + 1);
    }

    #[test]
    fn knowledge_query_caps_distinct_terms_after_stopwords() {
        // Interleave stopwords and duplicates; all 64 distinct significant
        // terms should be kept and terms beyond MAX_QUERY_TERMS dropped.
        let mut parts = Vec::new();
        for i in 0..(MAX_QUERY_TERMS + 20) {
            parts.push("the".to_string());
            parts.push(format!("term{i:03}"));
            parts.push(format!("TERM{i:03}"));
        }
        let q = knowledge_fts_query(&parts.join(" ")).unwrap();
        let kept: Vec<&str> = q.split(" OR ").collect();
        assert_eq!(kept.len(), MAX_QUERY_TERMS);
        assert_eq!(kept[0], "\"term000\"*");
        assert_eq!(
            kept[MAX_QUERY_TERMS - 1],
            format!("\"term{:03}\"*", MAX_QUERY_TERMS - 1)
        );
        assert!(!q.contains(&format!("term{:03}", MAX_QUERY_TERMS)));
    }

    #[test]
    fn knowledge_query_drops_contraction_remainders() {
        assert_eq!(
            knowledge_fts_query("why doesn't plaintext throughput work"),
            Some("\"plaintext\"* OR \"throughput\"* OR \"work\"*".into())
        );
        assert_eq!(
            knowledge_fts_query("it's slow when user's token expires"),
            Some("\"slow\"* OR \"user\"* OR \"token\"* OR \"expires\"*".into())
        );
        // Curly apostrophe and other English contractions.
        assert_eq!(
            knowledge_fts_query(
                "we\u{2019}re sure they'll see he'd I've can't won\u{2019}t timeout"
            ),
            Some("\"sure\"* OR \"see\"* OR \"timeout\"*".into())
        );
        // Standalone "won" (without 't) is not dropped as a contraction.
        assert_eq!(
            knowledge_fts_query("who won the race"),
            Some("\"won\"* OR \"race\"*".into())
        );
        // Non-contraction apostrophe splits like FTS5; outer quotes are trimmed.
        assert_eq!(
            knowledge_fts_query("'quoted' o'reilly"),
            Some("\"quoted\"* OR \"o\" OR \"reilly\"*".into())
        );
        // All-stopword contractions fall back without leaving orphan `t` or `s`.
        assert_eq!(
            knowledge_fts_query("doesn't it's"),
            Some("\"doesn\"* OR \"it\"".into())
        );
    }

    #[test]
    fn split_sections_does_not_treat_seven_hashes_as_heading() {
        let md = "\
###### Level six
Body under level six.

####### Seven hashes is not a heading
Still body under level six.
";
        let secs = split_sections(md);
        assert_eq!(
            secs,
            vec![DocSection {
                heading: "Level six".into(),
                body: "Body under level six.\n\n####### Seven hashes is not a heading\nStill body under level six.".into(),
            }]
        );
    }

    #[test]
    fn split_sections_splits_oversized_paragraph_without_losing_text() {
        // Case 1: multi-line single paragraph (no blank lines) over MAX_SECTION_CHARS.
        let lines: Vec<String> = (0..120)
            .map(|i| format!("line-{i:03} {}", "word ".repeat(10).trim_end()))
            .collect();
        let multi_line_para = lines.join("\n");
        assert!(multi_line_para.chars().count() > MAX_SECTION_CHARS);
        let secs = split_sections(&format!("## Huge Multi\n{multi_line_para}"));
        assert!(secs.len() >= 2, "expected split: {}", secs.len());
        assert!(
            secs.iter()
                .all(|s| s.heading == "Huge Multi" && s.body.chars().count() <= MAX_SECTION_CHARS)
        );
        let rejoined_lines: Vec<&str> = secs.iter().flat_map(|s| s.body.lines()).collect();
        assert_eq!(rejoined_lines, lines);

        // Case 2: single line with spaces over MAX_SECTION_CHARS.
        let words: Vec<String> = (0..700).map(|i| format!("tok{i:04}")).collect();
        let single_line = words.join(" ");
        assert!(single_line.chars().count() > MAX_SECTION_CHARS);
        let secs = split_sections(&format!("## Huge Single\n{single_line}"));
        assert!(secs.len() >= 2, "expected split: {}", secs.len());
        assert!(
            secs.iter()
                .all(|s| s.heading == "Huge Single" && s.body.chars().count() <= MAX_SECTION_CHARS)
        );
        let rejoined_words: Vec<&str> = secs
            .iter()
            .flat_map(|s| s.body.split_whitespace())
            .collect();
        assert_eq!(rejoined_words, words);

        // Case 3: single unbroken token (no whitespace) with multi-byte UTF-8 chars over MAX_SECTION_CHARS.
        let unbroken = "α".repeat(MAX_SECTION_CHARS * 2 + 123);
        let secs = split_sections(&format!("## Unbroken\n{unbroken}"));
        assert_eq!(secs.len(), 3);
        assert!(
            secs.iter()
                .all(|s| s.heading == "Unbroken" && s.body.chars().count() <= MAX_SECTION_CHARS)
        );
        let rejoined: String = secs.iter().map(|s| s.body.as_str()).collect();
        assert_eq!(rejoined, unbroken);
    }
}
