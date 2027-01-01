//! Full-text search over paper titles and abstracts (`papers_fts`, schema
//! version 13), for `GET /api/v1/papers/search`.
//!
//! A query is free text. [`fts_queries`] turns it into FTS5 syntax the way
//! autobahn-server's knowledge search does (`knowledge_fts_query` in
//! `crates/autobahn-server/src/service/docs.rs`): split on punctuation,
//! drop contraction remainders and stopwords, deduplicate, quote every
//! term. Every term must match first; only when no paper has them all is
//! the search run again with any term matching, so a long natural-language
//! query still finds something. Hits are ranked by bm25 with the title
//! weighted twice the abstract.

use anyhow::Result;
use chrono::{Days, NaiveDate};
use rusqlite::{ToSql, params, params_from_iter};
use serde::Serialize;
use std::collections::HashSet;

use crate::db::Db;

/// The most hits one search returns.
pub const MAX_K: usize = 100;
/// Hits when the request names no `k`.
pub const DEFAULT_K: usize = 10;
/// The longest query accepted, in bytes.
pub const MAX_QUERY_BYTES: usize = 1000;
/// The most distinct terms passed to FTS5.
pub const MAX_QUERY_TERMS: usize = 32;
/// Markers around each matched term in a snippet.
pub const HIGHLIGHT: (&str, &str) = ("**", "**");
/// Tokens of abstract in a snippet (FTS5 allows at most 64).
const SNIPPET_TOKENS: i32 = 48;

/// Common English stopwords dropped from a query unless every word in it is
/// one. The list of autobahn-server's knowledge search. Kept sorted for
/// `binary_search`.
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

fn is_stopword(word: &str) -> bool {
    STOPWORDS
        .binary_search(&word.to_lowercase().as_str())
        .is_ok()
}

fn is_contraction_suffix(suffix: &str) -> bool {
    matches!(
        suffix.to_ascii_lowercase().as_str(),
        "s" | "t" | "d" | "m" | "ll" | "re" | "ve"
    )
}

/// The words of `text` in order, each with whether it is a stopword.
/// Splits on characters other than alphanumerics, `_` and apostrophes, and
/// drops an English contraction remainder (`'s`, `'t`, ...).
fn words(text: &str) -> Vec<(&str, bool)> {
    let is_apostrophe = |c: char| c == '\'' || c == '\u{2019}';
    let mut out = Vec::new();
    for piece in text.split(|c: char| !c.is_alphanumeric() && c != '_' && !is_apostrophe(c)) {
        let trimmed = piece.trim_matches(is_apostrophe);
        let stem = match trimmed.rsplit_once(is_apostrophe) {
            Some((stem, rest)) if is_contraction_suffix(rest) => stem,
            _ => trimmed,
        };
        for part in stem.split(is_apostrophe) {
            // FTS5's tokenizer drops `_`, so a part of only `_` matches
            // nothing.
            if part.chars().any(char::is_alphanumeric) {
                out.push((part, is_stopword(part)));
            }
        }
    }
    out
}

/// The FTS5 queries for free text `text`: every term (`"a" "b"`), and any
/// term (`"a" OR "b"`). `None` when it has no searchable word. Stopwords are
/// dropped unless every word is one; terms are deduplicated ignoring case
/// and capped at [`MAX_QUERY_TERMS`]. Each term is quoted, so no input is
/// an FTS5 syntax error. No prefix `*`: the index stems words (`porter`),
/// and a short prefix over a million abstracts is slow.
pub fn fts_queries(text: &str) -> Option<(String, String)> {
    let words = words(text);
    let has_non_stop = words.iter().any(|&(_, stop)| !stop);
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for (w, stop) in words {
        if has_non_stop && stop {
            continue;
        }
        if !seen.insert(w.to_lowercase()) {
            continue;
        }
        terms.push(format!("\"{w}\""));
        if terms.len() >= MAX_QUERY_TERMS {
            break;
        }
    }
    if terms.is_empty() {
        return None;
    }
    Some((terms.join(" "), terms.join(" OR ")))
}

/// A search request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub q: String,
    /// 1 to [`MAX_K`].
    pub k: usize,
    /// A category the paper is in, primary or cross-list. Case is ignored.
    pub category: Option<String>,
    /// Submitted (v1) on or after this day, UTC.
    pub since: Option<NaiveDate>,
    /// Submitted (v1) on or before this day, UTC.
    pub until: Option<NaiveDate>,
}

/// Which form of the query found the hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Matched {
    /// Every term is in each hit.
    All,
    /// No paper had every term; each hit has at least one.
    Any,
}

/// One paper found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hit {
    pub id: String,
    pub title: String,
    /// Part of the abstract around the matches, each matched term between
    /// [`HIGHLIGHT`] markers; `…` marks text left out.
    pub snippet: String,
    /// Primary first, then the others in order.
    pub categories: Vec<String>,
    /// v1 posting time, RFC 3339 UTC, when known.
    pub submitted: Option<String>,
    pub link: String,
    /// bm25 score; lower is better.
    pub score: f64,
}

/// The result of a search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Found {
    /// The FTS5 query that found the hits (empty when none could be made).
    pub fts_query: String,
    pub matched: Matched,
    pub hits: Vec<Hit>,
}

/// Search `papers_fts` for `q`. Deleted papers are left out. A category
/// the database does not have finds nothing.
pub fn search(db: &Db, q: &SearchQuery) -> Result<Found> {
    let Some((all, any)) = fts_queries(&q.q) else {
        return Ok(Found {
            fts_query: String::new(),
            matched: Matched::All,
            hits: Vec::new(),
        });
    };
    let category = match &q.category {
        None => None,
        Some(c) => match crate::papers::categories(db)?
            .into_iter()
            .find(|a| a.eq_ignore_ascii_case(c))
        {
            Some(c) => Some(c),
            None => {
                return Ok(Found {
                    fts_query: all,
                    matched: Matched::All,
                    hits: Vec::new(),
                });
            }
        },
    };
    let hits = run(db, &all, q, category.as_deref())?;
    // A one-term query has no wider form.
    if !hits.is_empty() || all == any {
        return Ok(Found {
            fts_query: all,
            matched: Matched::All,
            hits,
        });
    }
    let hits = run(db, &any, q, category.as_deref())?;
    Ok(Found {
        fts_query: any,
        matched: Matched::Any,
        hits,
    })
}

fn run(db: &Db, fts: &str, q: &SearchQuery, category: Option<&str>) -> Result<Vec<Hit>> {
    let mut sql = format!(
        "SELECT p.id, coalesce(p.title, ''),
                snippet(papers_fts, 1, '{open}', '{close}', '…', {SNIPPET_TOKENS}),
                p.submitted, bm25(papers_fts, 2.0, 1.0) AS score
         FROM papers_fts JOIN papers p ON p.rowid = papers_fts.rowid
         WHERE papers_fts MATCH ? AND p.deleted = 0",
        open = HIGHLIGHT.0,
        close = HIGHLIGHT.1,
    );
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(fts.to_string())];
    if let Some(c) = category {
        sql.push_str(" AND p.id IN (SELECT paper_id FROM paper_categories WHERE category = ?)");
        args.push(Box::new(c.to_string()));
    }
    if let Some(d) = q.since {
        sql.push_str(" AND p.submitted >= ?");
        args.push(Box::new(d.to_string()));
    }
    if let Some(d) = q.until.and_then(|d| d.checked_add_days(Days::new(1))) {
        sql.push_str(" AND p.submitted < ?");
        args.push(Box::new(d.to_string()));
    }
    sql.push_str(" ORDER BY score, p.id LIMIT ?");
    args.push(Box::new(q.k.clamp(1, MAX_K) as i64));
    let mut stmt = db.conn.prepare_cached(&sql)?;
    let mut hits = stmt
        .query_map(params_from_iter(args), |r| {
            let id: String = r.get(0)?;
            Ok(Hit {
                link: format!("https://arxiv.org/abs/{id}"),
                id,
                title: r.get(1)?,
                snippet: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                categories: Vec::new(),
                submitted: r.get(3)?,
                score: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut cats = db.conn.prepare_cached(
        "SELECT category FROM paper_categories WHERE paper_id = ?1
         ORDER BY is_primary DESC, category",
    )?;
    for h in &mut hits {
        h.categories = cats
            .query_map(params![h.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors autobahn-server's
    /// `knowledge_query_handles_fts5_syntax_and_punctuation`.
    #[test]
    fn queries_handle_fts5_syntax_and_punctuation() {
        assert_eq!(fts_queries("-"), None);
        assert_eq!(fts_queries("*** \"\" ()"), None);
        assert_eq!(
            fts_queries("NEAR("),
            Some(("\"NEAR\"".into(), "\"NEAR\"".into()))
        );
        assert_eq!(
            fts_queries("\"deploy\"* - NEAR(a b)"),
            Some((
                "\"deploy\" \"NEAR\" \"b\"".into(),
                "\"deploy\" OR \"NEAR\" OR \"b\"".into()
            ))
        );
        // A column filter is a quoted word; boolean operators are
        // stopwords; carets and braces are punctuation.
        assert_eq!(
            fts_queries("title: AND ^cache OR NOT {x}"),
            Some((
                "\"title\" \"cache\" \"x\"".into(),
                "\"title\" OR \"cache\" OR \"x\"".into()
            ))
        );
        assert_eq!(
            fts_queries("AND OR NOT"),
            Some((
                "\"AND\" \"OR\" \"NOT\"".into(),
                "\"AND\" OR \"OR\" OR \"NOT\"".into()
            ))
        );
    }

    #[test]
    fn queries_drop_stopwords_contractions_and_repeats() {
        assert_eq!(
            fts_queries("What's the cost of LLM-based caching? caching!"),
            Some((
                "\"cost\" \"LLM\" \"based\" \"caching\"".into(),
                "\"cost\" OR \"LLM\" OR \"based\" OR \"caching\"".into()
            ))
        );
        // Only stopwords: keep them.
        assert_eq!(
            fts_queries("to be or not"),
            Some((
                "\"to\" \"be\" \"or\" \"not\"".into(),
                "\"to\" OR \"be\" OR \"or\" OR \"not\"".into()
            ))
        );
        let many: String = (0..100).map(|i| format!("w{i} ")).collect();
        let (all, _) = fts_queries(&many).unwrap();
        assert_eq!(all.split(' ').count(), MAX_QUERY_TERMS);
    }
}
