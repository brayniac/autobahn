//! Parser for arXiv Atom 1.0 API responses (`https://export.arxiv.org/api/query`).
//!
//! Pure: takes the response body, returns typed entries. No I/O, no clock.
//! The shapes handled here come from live captures in `tests/fixtures/atom/`;
//! see the README there for what each capture showed.

use anyhow::{Result, bail};
use chrono::{DateTime, NaiveDate, Utc};

use crate::rss::split_version;

const NS_ATOM: &str = "http://www.w3.org/2005/Atom";
const NS_ARXIV: &str = "http://arxiv.org/schemas/atom";
const NS_OPENSEARCH: &str = "http://a9.com/-/spec/opensearch/1.1/";

/// One parsed arXiv Atom 1.0 API feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Feed {
    pub updated: Option<DateTime<Utc>>,
    pub total_results: Option<u64>,
    pub start_index: Option<u64>,
    pub items_per_page: Option<u64>,
    pub entries: Vec<Entry>,
    /// Entries that could not be parsed, with the reason. Remaining entries
    /// in the feed are still returned.
    pub skipped: Vec<ParseError>,
}

/// One entry in an arXiv Atom 1.0 API feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Unversioned arXiv identifier, e.g. `2612.25151` or `cs/0701001`.
    pub id: String,
    /// Latest version suffix if present in `<id>` (e.g. `v1`, `v5`).
    pub latest_version: Option<String>,
    /// v1 submission time (`<published>`), RFC 3339 UTC.
    pub submitted: DateTime<Utc>,
    /// Latest version posting time (`<updated>`), RFC 3339 UTC.
    pub latest_posted: DateTime<Utc>,
    /// `YYYY-MM-DD` derived from `latest_posted` (`<updated>`).
    pub datestamp: NaiveDate,
    pub title: String,
    /// Authors joined with `", "`.
    pub authors: String,
    /// Abstract text from `<summary>`.
    pub abstract_text: String,
    /// Primary category from `<arxiv:primary_category term="..."/>`, falling
    /// back to the first `<category term="..."/>`.
    pub primary_category: String,
    /// All categories in order with `primary_category` first and no duplicates.
    pub categories: Vec<String>,
    /// Optional comments from `<arxiv:comment>`.
    pub comments: Option<String>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParseError {
    #[error("response is not XML: {0}")]
    Xml(String),
    #[error("arXiv Atom API error: {message}")]
    Api { message: String },
    #[error("entry {id:?}: {reason}")]
    Entry { id: String, reason: String },
    #[error("response has no Atom feed root element")]
    Unexpected,
}

impl From<roxmltree::Error> for ParseError {
    fn from(e: roxmltree::Error) -> Self {
        Self::Xml(e.to_string())
    }
}

/// Parse an arXiv Atom 1.0 XML response body.
///
/// An API error entry (`<id>https://arxiv.org/api/errors#...</id>`) returns
/// `Err(ParseError::Api { .. })`. An empty result set (`totalResults = 0`,
/// zero `<entry>` elements) returns `Ok(Feed)` with `entries` empty.
///
/// Individual malformed `<entry>` elements are collected in `Feed::skipped`;
/// valid entries in the same feed are still returned.
pub fn parse_feed(body: &str) -> Result<Feed, ParseError> {
    let doc = roxmltree::Document::parse(body)?;
    let root = doc.root_element();
    if !is_atom(&root, "feed") {
        return Err(ParseError::Unexpected);
    }

    let updated = atom_text(root, "updated")
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc));
    let total_results =
        ns_text(root, NS_OPENSEARCH, "totalResults").and_then(|s| s.parse::<u64>().ok());
    let start_index =
        ns_text(root, NS_OPENSEARCH, "startIndex").and_then(|s| s.parse::<u64>().ok());
    let items_per_page =
        ns_text(root, NS_OPENSEARCH, "itemsPerPage").and_then(|s| s.parse::<u64>().ok());

    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for node in root.children().filter(|n| is_atom(n, "entry")) {
        if let Some(msg) = api_error_entry(node) {
            return Err(ParseError::Api { message: msg });
        }
        match parse_entry(node) {
            Ok(entry) => entries.push(entry),
            Err(err) => skipped.push(err),
        }
    }

    Ok(Feed {
        updated,
        total_results,
        start_index,
        items_per_page,
        entries,
        skipped,
    })
}

fn api_error_entry(node: roxmltree::Node) -> Option<String> {
    let raw_id = atom_text(node, "id")?;
    let fragment = raw_id
        .strip_prefix("https://arxiv.org/api/errors#")
        .or_else(|| raw_id.strip_prefix("http://arxiv.org/api/errors#"))?;
    let msg = atom_text(node, "summary").unwrap_or_else(|| fragment.to_string());
    Some(msg)
}

fn parse_entry(node: roxmltree::Node) -> Result<Entry, ParseError> {
    let raw_id = atom_text(node, "id").unwrap_or_default();
    let err = |reason: &str| ParseError::Entry {
        id: raw_id.clone(),
        reason: reason.to_string(),
    };

    let (id, latest_version) =
        extract_arxiv_id(&raw_id).ok_or_else(|| err("id lacks arxiv.org/abs/ prefix"))?;

    let published_raw = atom_text(node, "published").ok_or_else(|| err("missing published"))?;
    let submitted = DateTime::parse_from_rfc3339(&published_raw)
        .map_err(|e| err(&format!("published {published_raw:?}: {e}")))?
        .with_timezone(&Utc);

    let updated_raw = atom_text(node, "updated").ok_or_else(|| err("missing updated"))?;
    let latest_posted = DateTime::parse_from_rfc3339(&updated_raw)
        .map_err(|e| err(&format!("updated {updated_raw:?}: {e}")))?
        .with_timezone(&Utc);
    let datestamp = latest_posted.date_naive();

    let title = atom_text(node, "title").ok_or_else(|| err("missing title"))?;
    let abstract_text = atom_text(node, "summary").unwrap_or_default();

    let authors = node
        .children()
        .filter(|n| is_atom(n, "author"))
        .filter_map(|a| atom_text(a, "name"))
        .collect::<Vec<_>>()
        .join(", ");

    let explicit_primary = node
        .children()
        .find(|n| is_ns(n, NS_ARXIV, "primary_category"))
        .and_then(|n| n.attribute("term"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let mut raw_categories: Vec<String> = Vec::new();
    for c in node
        .children()
        .filter(|n| is_atom(n, "category"))
        .filter_map(|n| n.attribute("term"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !raw_categories.iter().any(|existing| existing == c) {
            raw_categories.push(c.to_string());
        }
    }

    let primary_category = explicit_primary
        .or_else(|| raw_categories.first().cloned())
        .ok_or_else(|| err("no categories"))?;

    let mut categories = Vec::with_capacity(raw_categories.len() + 1);
    categories.push(primary_category.clone());
    for c in raw_categories {
        if !categories.iter().any(|existing| existing == &c) {
            categories.push(c);
        }
    }

    let comments = ns_text(node, NS_ARXIV, "comment");

    Ok(Entry {
        id,
        latest_version,
        submitted,
        latest_posted,
        datestamp,
        title,
        authors,
        abstract_text,
        primary_category,
        categories,
        comments,
    })
}

fn extract_arxiv_id(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim().trim_end_matches('/');
    let tail = trimmed
        .strip_prefix("http://arxiv.org/abs/")
        .or_else(|| trimmed.strip_prefix("https://arxiv.org/abs/"))
        .or_else(|| trimmed.strip_prefix("http://export.arxiv.org/abs/"))
        .or_else(|| trimmed.strip_prefix("https://export.arxiv.org/abs/"))?;
    if tail.is_empty() || tail.chars().any(char::is_whitespace) {
        return None;
    }
    let (base, version) = split_version(tail);
    if base.is_empty() || base.ends_with('/') {
        return None;
    }
    Some((base.to_string(), version.map(String::from)))
}

fn is_atom(n: &roxmltree::Node, name: &str) -> bool {
    n.is_element()
        && n.tag_name().name() == name
        && matches!(n.tag_name().namespace(), Some(NS_ATOM) | None | Some(""))
}

fn is_ns(n: &roxmltree::Node, ns: &str, name: &str) -> bool {
    n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == Some(ns)
}

fn atom_text(n: roxmltree::Node, name: &str) -> Option<String> {
    let t = n.children().find(|c| is_atom(c, name))?.text()?;
    let t = collapse_ws(t);
    (!t.is_empty()).then_some(t)
}

fn ns_text(n: roxmltree::Node, ns: &str, name: &str) -> Option<String> {
    let t = n.children().find(|c| is_ns(c, ns, name))?.text()?;
    let t = collapse_ws(t);
    (!t.is_empty()).then_some(t)
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Archives whose papers carry only the bare archive name (no `.CAT`
/// subcategory). On `export.arxiv.org/api/query`, `cat:<arch>.*` returns zero
/// results for these; `cat:<arch>` must be queried instead.
const SINGLE_CATEGORY_ARCHIVES: &[&str] = &[
    "gr-qc", "hep-ex", "hep-lat", "hep-ph", "hep-th", "math-ph", "nucl-ex", "nucl-th", "quant-ph",
];

/// Archives whose papers always carry a `.CAT` subcategory (`cat:<arch>` alone
/// returns zero results on `export.arxiv.org/api/query`).
const SUBCATEGORY_ONLY_ARCHIVES: &[&str] =
    &["cs", "econ", "eess", "math", "q-bio", "q-fin", "stat"];

/// Full OAI-PMH `physics` group expression matching `plan::PHYSICS_ARCHIVES`.
const PHYSICS_GROUP_QUERY: &str = "(cat:astro-ph OR cat:astro-ph.* OR cat:cond-mat OR cat:cond-mat.* \
     OR cat:gr-qc OR cat:hep-ex OR cat:hep-lat OR cat:hep-ph OR cat:hep-th OR cat:math-ph \
     OR cat:nlin OR cat:nlin.* OR cat:nucl-ex OR cat:nucl-th OR cat:physics OR cat:physics.* \
     OR cat:quant-ph)";

fn archive_query(archive: &str) -> String {
    if SINGLE_CATEGORY_ARCHIVES.contains(&archive) {
        format!("cat:{archive}")
    } else if SUBCATEGORY_ONLY_ARCHIVES.contains(&archive) {
        format!("cat:{archive}.*")
    } else {
        // Covers archives with both subcategories and pre-2009 bare-archive
        // papers (`astro-ph`, `cond-mat`, `nlin`, `physics`) as well as any
        // future archive whose subcategory structure is unknown.
        format!("(cat:{archive} OR cat:{archive}.*)")
    }
}

fn single_set_query(spec: &str) -> Result<String> {
    if spec.is_empty()
        || !spec
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_'))
    {
        bail!("invalid arXiv set for Atom query: {spec:?}");
    }
    if spec.contains(':') {
        let parts: Vec<&str> = spec.split(':').collect();
        if parts.iter().any(|p| p.is_empty() || p.contains('.')) {
            bail!("invalid arXiv set for Atom query: {spec:?}");
        }
        return match parts.as_slice() {
            [_, archive] => Ok(archive_query(archive)),
            [_, archive, category] => Ok(format!("cat:{archive}.{category}")),
            _ => bail!("invalid arXiv set for Atom query: {spec:?}"),
        };
    }
    if spec == "physics" {
        return Ok(PHYSICS_GROUP_QUERY.to_string());
    }
    if spec.contains('.') {
        if spec.starts_with('.') || spec.ends_with('.') || spec.contains("..") {
            bail!("invalid arXiv set for Atom query: {spec:?}");
        }
        return Ok(format!("cat:{spec}"));
    }
    Ok(archive_query(spec))
}

/// Build the Atom API `search_query` category clause for a `--set` value.
///
/// Accepts OAI-PMH set specs (`cs`, `physics`, `cs:cs`, `cs:cs:DC`,
/// `physics:astro-ph`, `physics:quant-ph`), native categories (`cs.DC`,
/// `quant-ph`), and `+`-joined compound specs (`cs+stat`).
pub fn category_query(set: &str) -> Result<String> {
    let trimmed = set.trim();
    if trimmed.is_empty() {
        bail!("invalid arXiv set for Atom query: {set:?}");
    }
    if !trimmed.contains('+') {
        return single_set_query(trimmed);
    }
    let mut clauses = Vec::new();
    for part in trimmed.split('+') {
        if part.is_empty() {
            bail!("invalid arXiv set for Atom query: {set:?}");
        }
        clauses.push(single_set_query(part)?);
    }
    Ok(format!("({})", clauses.join(" OR ")))
}

/// Build an Atom API `search_query` matching `set` and v1 `submittedDate`
/// within `[start_minute, end_minute]` (inclusive UTC minute-of-day, `0..1440`)
/// on `day`.
///
/// Live probes against `export.arxiv.org/api/query` (2026-12-17) showed that
/// `lastUpdatedDate:[...]` is rewritten server-side to `submittedDate`, and
/// that timestamps are truncated to 12-digit UTC minutes (`YYYYMMDDHHMM`).
pub fn date_window_query(
    set: &str,
    day: NaiveDate,
    start_minute: u16,
    end_minute: u16,
) -> Result<String> {
    if start_minute > end_minute || end_minute >= 1440 {
        bail!("invalid minute window [{start_minute}, {end_minute}] for {day}");
    }
    let cat = category_query(set)?;
    let date = day.format("%Y%m%d");
    let start = format!("{date}{:02}{:02}", start_minute / 60, start_minute % 60);
    let end = format!("{date}{:02}{:02}", end_minute / 60, end_minute % 60);
    Ok(format!("{cat} AND submittedDate:[{start} TO {end}]"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::Path;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/atom")
            .join(name);
        let raw = std::fs::read_to_string(&path).unwrap();
        let start = raw.find("<?xml").expect("fixture has XML body");
        raw[start..].to_string()
    }

    #[test]
    fn captured_id_list_parses_all_entries_including_old_style_ids() {
        let feed = parse_feed(&fixture("atom_id_list_2026-12-17.txt")).unwrap();
        assert_eq!(feed.total_results, Some(10));
        assert_eq!(feed.start_index, Some(0));
        assert_eq!(feed.items_per_page, Some(20));
        assert!(feed.skipped.is_empty(), "skipped: {:?}", feed.skipped);
        assert_eq!(feed.entries.len(), 10);

        // Old-style v1 ID
        let old_v1 = feed.entries.iter().find(|e| e.id == "cs/0701001").unwrap();
        assert_eq!(old_v1.latest_version.as_deref(), Some("v1"));
        assert_eq!(
            old_v1.submitted,
            Utc.with_ymd_and_hms(2007, 1, 2, 14, 14, 11).unwrap()
        );
        assert_eq!(
            old_v1.datestamp,
            NaiveDate::from_ymd_opt(2007, 1, 2).unwrap()
        );
        assert_eq!(old_v1.primary_category, "cs.PF");
        assert_eq!(old_v1.categories, ["cs.PF", "cs.NI"]);
        assert_eq!(
            old_v1.authors,
            "Ashutosh Deepak Gore, Srikanth Jagabathula, Abhay Karandikar"
        );
        assert_eq!(
            old_v1.comments.as_deref(),
            Some("10 pages (double column), 10 figures")
        );

        // Old-style v4 ID where published != updated
        let old_v4 = feed.entries.iter().find(|e| e.id == "cs/0701004").unwrap();
        assert_eq!(old_v4.latest_version.as_deref(), Some("v4"));
        assert_eq!(
            old_v4.submitted,
            Utc.with_ymd_and_hms(2007, 1, 2, 18, 12, 52).unwrap()
        );
        assert_eq!(
            old_v4.latest_posted,
            Utc.with_ymd_and_hms(2008, 4, 6, 5, 7, 19).unwrap()
        );
        assert_eq!(
            old_v4.datestamp,
            NaiveDate::from_ymd_opt(2008, 4, 6).unwrap()
        );
        assert_eq!(old_v4.primary_category, "cs.CC");
        assert_eq!(old_v4.categories, ["cs.CC"]);
        assert_eq!(old_v4.comments.as_deref(), Some("Revised version"));

        // Multi-version new-style ID (replace)
        let rep = feed.entries.iter().find(|e| e.id == "1407.0950").unwrap();
        assert_eq!(rep.latest_version.as_deref(), Some("v5"));
        assert_eq!(
            rep.submitted,
            Utc.with_ymd_and_hms(2014, 7, 3, 15, 29, 40).unwrap()
        );
        assert_eq!(
            rep.latest_posted,
            Utc.with_ymd_and_hms(2026, 12, 16, 9, 52, 50).unwrap()
        );
        assert_eq!(
            rep.datestamp,
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
        );
        assert_eq!(rep.primary_category, "cs.DS");
        assert_eq!(rep.categories, ["cs.DS", "cs.CC"]);

        // Entry with no comments and clean UTF-8 authors
        let cross = feed.entries.iter().find(|e| e.id == "2010.06356").unwrap();
        assert_eq!(cross.comments, None);
        assert_eq!(cross.authors, "Yigong Hu, Gongqi Huang, Peng Huang");

        let utf8 = feed.entries.iter().find(|e| e.id == "2409.05706").unwrap();
        assert_eq!(utf8.authors, "Zimo Hao, Khoa Lê, Chengcheng Ling");
        assert_eq!(utf8.primary_category, "math.PR");
        assert_eq!(utf8.categories, ["math.PR", "math.AP", "math.NA"]);
    }

    #[test]
    fn captured_empty_atom_feed_returns_zero_entries() {
        let feed = parse_feed(&fixture("atom_empty_2026-12-17.txt")).unwrap();
        assert_eq!(feed.total_results, Some(0));
        assert!(feed.entries.is_empty());
        assert!(feed.skipped.is_empty());
    }

    #[test]
    fn captured_malformed_id_error_entry_returns_api_error() {
        let err = parse_feed(&fixture("atom_error_malformed_id_2026-12-17.txt")).unwrap_err();
        match err {
            ParseError::Api { message } => {
                assert_eq!(message, "incorrect id format for not-an-id");
            }
            other => panic!("expected Api error, got {other:?}"),
        }
    }

    #[test]
    fn primary_category_is_placed_first_even_when_listed_later() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <id>https://arxiv.org/abs/cs/0701001v2</id>
    <title>Test   title
      with newlines</title>
    <published>2007-01-02T14:14:11Z</published>
    <updated>2007-02-03T10:00:00Z</updated>
    <summary>Line one &amp; line two.</summary>
    <category term="cs.NI"/>
    <category term="cs.PF"/>
    <arxiv:primary_category term="cs.PF"/>
    <author><name>Alice</name></author>
  </entry>
  <entry>
    <id>http://arxiv.org/abs/2612.00001</id>
    <title>Unversioned id</title>
    <published>2026-12-15T00:00:00Z</published>
    <updated>2026-12-15T00:00:00Z</updated>
    <category term="cs.OS"/>
    <author><name>Bob</name></author>
  </entry>
  <entry>
    <id>http://arxiv.org/abs/2612.00002v1</id>
    <title>Missing timestamps</title>
    <category term="cs.OS"/>
  </entry>
</feed>"#;
        let feed = parse_feed(xml).unwrap();
        assert_eq!(feed.entries.len(), 2);
        assert_eq!(feed.skipped.len(), 1);

        let e0 = &feed.entries[0];
        assert_eq!(e0.id, "cs/0701001");
        assert_eq!(e0.latest_version.as_deref(), Some("v2"));
        assert_eq!(e0.title, "Test title with newlines");
        assert_eq!(e0.abstract_text, "Line one & line two.");
        assert_eq!(e0.primary_category, "cs.PF");
        assert_eq!(e0.categories, ["cs.PF", "cs.NI"]);

        let e1 = &feed.entries[1];
        assert_eq!(e1.id, "2612.00001");
        assert_eq!(e1.latest_version, None);
        assert_eq!(e1.primary_category, "cs.OS");
        assert_eq!(e1.categories, ["cs.OS"]);
    }

    #[test]
    fn non_atom_xml_and_invalid_xml_fail() {
        assert!(matches!(parse_feed("<broken"), Err(ParseError::Xml(_))));
        assert!(matches!(
            parse_feed(r#"<?xml version="1.0"?><rss version="2.0"><channel/></rss>"#),
            Err(ParseError::Unexpected)
        ));
    }

    #[test]
    fn captured_date_window_pages_parse_non_overlapping_results_and_totals() {
        let p1 = parse_feed(&fixture("atom_search_cs_2026-12-15_page1_2026-12-17.txt")).unwrap();
        assert_eq!(p1.total_results, Some(885));
        assert_eq!(p1.start_index, Some(0));
        assert_eq!(p1.items_per_page, Some(5));
        assert_eq!(
            p1.updated,
            Some(Utc.with_ymd_and_hms(2026, 12, 17, 16, 55, 13).unwrap())
        );
        assert!(p1.skipped.is_empty());
        assert_eq!(p1.entries.len(), 5);
        assert_eq!(p1.entries[0].id, "2612.23471");
        // Cross-listed entry: primary is stat.ML, matched cat:cs.* via cs.LG.
        assert_eq!(p1.entries[3].id, "2612.23478");
        assert_eq!(p1.entries[3].primary_category, "stat.ML");
        assert!(p1.entries[3].categories.contains(&"cs.LG".to_string()));

        let p2 = parse_feed(&fixture("atom_search_cs_2026-12-15_page2_2026-12-17.txt")).unwrap();
        assert_eq!(p2.total_results, Some(885));
        assert_eq!(p2.start_index, Some(5));
        assert_eq!(p2.items_per_page, Some(5));
        assert!(p2.skipped.is_empty());
        assert_eq!(p2.entries.len(), 5);
        let ids1: std::collections::HashSet<&str> =
            p1.entries.iter().map(|e| e.id.as_str()).collect();
        for e in &p2.entries {
            assert!(!ids1.contains(e.id.as_str()), "page overlap on {}", e.id);
        }
    }

    #[test]
    fn captured_empty_and_past_end_date_window_feeds_parse_cleanly() {
        let empty = parse_feed(&fixture("atom_search_empty_2026-12-17.txt")).unwrap();
        assert_eq!(empty.total_results, Some(0));
        assert_eq!(empty.start_index, Some(0));
        assert_eq!(empty.items_per_page, Some(10));
        assert!(empty.entries.is_empty());
        assert!(empty.skipped.is_empty());

        let past_end = parse_feed(&fixture("atom_search_past_end_2026-12-17.txt")).unwrap();
        assert_eq!(past_end.total_results, Some(26));
        assert_eq!(past_end.start_index, Some(50));
        assert_eq!(past_end.items_per_page, Some(5));
        assert!(past_end.entries.is_empty());
        assert!(past_end.skipped.is_empty());
    }

    #[test]
    fn captured_quant_ph_date_window_parses_single_category_archive() {
        let feed = parse_feed(&fixture("atom_search_quant_ph_2026-12-15_2026-12-17.txt")).unwrap();
        assert_eq!(feed.total_results, Some(131));
        assert_eq!(feed.entries.len(), 5);
        assert!(feed.skipped.is_empty());
        assert!(
            feed.entries
                .iter()
                .all(|e| e.primary_category == "quant-ph")
        );
    }

    #[test]
    fn category_query_maps_top_level_colon_single_archive_physics_and_compound_sets() {
        assert_eq!(category_query("cs").unwrap(), "cat:cs.*");
        assert_eq!(category_query("stat").unwrap(), "cat:stat.*");
        assert_eq!(category_query("math").unwrap(), "cat:math.*");
        assert_eq!(category_query("cs:cs").unwrap(), "cat:cs.*");
        assert_eq!(category_query("cs:cs:DC").unwrap(), "cat:cs.DC");
        assert_eq!(category_query("cs.DC").unwrap(), "cat:cs.DC");
        assert_eq!(category_query("quant-ph").unwrap(), "cat:quant-ph");
        assert_eq!(category_query("physics:quant-ph").unwrap(), "cat:quant-ph");
        assert_eq!(
            category_query("physics:astro-ph").unwrap(),
            "(cat:astro-ph OR cat:astro-ph.*)"
        );
        assert_eq!(
            category_query("physics:astro-ph:CO").unwrap(),
            "cat:astro-ph.CO"
        );
        assert_eq!(
            category_query("cs+stat").unwrap(),
            "(cat:cs.* OR cat:stat.*)"
        );
        let phys = category_query("physics").unwrap();
        assert!(phys.contains("cat:astro-ph.*"), "{phys}");
        assert!(phys.contains("cat:quant-ph"), "{phys}");
        assert!(!phys.contains("cat:quant-ph.*"), "{phys}");

        for bad in [
            "",
            "  ",
            "cs/dc",
            "cs?a=1",
            "cs#x",
            "cs:",
            ":cs",
            "a:b:c:d",
            "cs..DC",
            ".cs",
            "cs.",
            "cs+",
            "+cs",
            "cs OR all:foo",
        ] {
            assert!(category_query(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn date_window_query_formats_twelve_digit_utc_bounds_and_rejects_bad_minutes() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        assert_eq!(
            date_window_query("cs", day, 0, 1439).unwrap(),
            "cat:cs.* AND submittedDate:[202612150000 TO 202612152359]"
        );
        assert_eq!(
            date_window_query("cs:cs:DC", day, 720, 1439).unwrap(),
            "cat:cs.DC AND submittedDate:[202612151200 TO 202612152359]"
        );
        assert!(date_window_query("cs", day, 720, 719).is_err());
        assert!(date_window_query("cs", day, 0, 1440).is_err());
    }
}
