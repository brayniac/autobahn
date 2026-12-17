//! Parser for arXiv RSS 2.0 daily announcement feeds (`https://rss.arxiv.org/rss/<set>`).
//!
//! Pure: takes the response body, returns typed records. No I/O, no clock.
//! The shapes handled here come from live captures in `tests/fixtures/rss/`;
//! see the README there for what each capture showed.

use chrono::{DateTime, Utc};

const NS_ARXIV: &str = "http://arxiv.org/schemas/atom";
const NS_DC: &str = "http://purl.org/dc/elements/1.1/";

/// Announcement kind reported on an arXiv RSS item (`<arxiv:announce_type>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnounceType {
    New,
    Replace,
    Cross,
    ReplaceCross,
    Other(String),
}

impl AnnounceType {
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "new" => Some(Self::New),
            "replace" => Some(Self::Replace),
            "cross" => Some(Self::Cross),
            "replace-cross" => Some(Self::ReplaceCross),
            other => Some(Self::Other(other.to_string())),
        }
    }
}

/// One parsed arXiv RSS 2.0 feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Feed {
    pub title: Option<String>,
    /// Channel `<pubDate>`, UTC.
    pub pub_date: Option<DateTime<Utc>>,
    /// Channel `<lastBuildDate>`, UTC.
    pub last_build_date: Option<DateTime<Utc>>,
    pub items: Vec<Item>,
    /// Items that could not be parsed, with the reason. Remaining items in
    /// the feed are still returned.
    pub skipped: Vec<ParseError>,
}

/// One item in an arXiv RSS 2.0 feed.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Unversioned arXiv identifier, e.g. `2612.25151` or `cs/0701001`.
    pub id: String,
    /// Version suffix if present (e.g. `v1`, `v5`).
    pub version: Option<String>,
    pub announce_type: Option<AnnounceType>,
    pub title: String,
    /// Authors from `<dc:creator>`, joined with `", "` if repeated.
    pub authors: String,
    /// Abstract text stripped of the `arXiv:... Announce Type: ...\nAbstract: `
    /// header when present.
    pub abstract_text: String,
    /// Categories in source order without duplicates; the first is primary.
    pub categories: Vec<String>,
    /// License URI from `<dc:rights>`, if present.
    pub license: Option<String>,
    /// Item `<pubDate>`, UTC.
    pub pub_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParseError {
    #[error("response is not XML: {0}")]
    Xml(String),
    #[error("arXiv RSS feed error: {0}")]
    FeedError(String),
    #[error("item {id:?}: {reason}")]
    Item { id: String, reason: String },
    #[error("response is not an RSS 2.0 channel")]
    Unexpected,
}

impl From<roxmltree::Error> for ParseError {
    fn from(e: roxmltree::Error) -> Self {
        Self::Xml(e.to_string())
    }
}

/// Split an optional `vN` version suffix from a raw arXiv identifier.
///
/// Handles both new-style (`2612.25151v1` -> `("2612.25151", Some("v1"))`)
/// and old-style (`cs/0701001v2` -> `("cs/0701001", Some("v2"))`) IDs.
pub fn split_version(raw: &str) -> (&str, Option<&str>) {
    if let Some(pos) = raw.rfind('v') {
        let base = &raw[..pos];
        let digits = &raw[pos + 1..];
        if !base.is_empty()
            && !base.ends_with('/')
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return (base, Some(&raw[pos..]));
        }
    }
    (raw, None)
}

/// Parse an arXiv RSS 2.0 XML response body.
///
/// An arXiv RSS error document (`<title>Feed error for query: ...</title>`
/// with zero items, returned on HTTP 400 for invalid archives) returns
/// `Err(ParseError::FeedError(_))`. A normal empty feed (e.g. weekend)
/// returns `Ok(Feed)` with `items` empty.
///
/// Individual malformed `<item>` elements are collected in `Feed::skipped`;
/// valid items in the same feed are still returned.
pub fn parse_feed(body: &str) -> Result<Feed, ParseError> {
    let doc = roxmltree::Document::parse(body)?;
    let root = doc.root_element();
    if !is_plain(&root, "rss") {
        return Err(ParseError::Unexpected);
    }
    let channel = plain_child(root, "channel").ok_or(ParseError::Unexpected)?;

    let title = plain_text(channel, "title");
    let description = plain_text(channel, "description");
    let pub_date = plain_text(channel, "pubDate").and_then(|s| parse_rfc2822_utc(&s));
    let last_build_date = plain_text(channel, "lastBuildDate").and_then(|s| parse_rfc2822_utc(&s));

    let item_nodes: Vec<_> = channel
        .children()
        .filter(|n| is_plain(n, "item"))
        .collect();

    if item_nodes.is_empty()
        && title
            .as_deref()
            .is_some_and(|t| t.starts_with("Feed error for query:"))
    {
        let msg = description.unwrap_or_else(|| title.unwrap_or_default());
        return Err(ParseError::FeedError(msg));
    }

    let mut items = Vec::with_capacity(item_nodes.len());
    let mut skipped = Vec::new();
    for node in item_nodes {
        match parse_item(node) {
            Ok(item) => items.push(item),
            Err(err) => skipped.push(err),
        }
    }

    Ok(Feed {
        title,
        pub_date,
        last_build_date,
        items,
        skipped,
    })
}

fn parse_item(node: roxmltree::Node) -> Result<Item, ParseError> {
    let guid_raw = plain_text(node, "guid");
    let link_raw = plain_text(node, "link");

    let from_guid = guid_raw.as_deref().and_then(extract_id_from_guid);
    let from_link = link_raw.as_deref().and_then(extract_id_from_link);

    let (id, version) = match (from_guid, from_link) {
        (Some((gid, gver)), Some((_, lver))) => (gid, gver.or(lver)),
        (Some((gid, gver)), None) => (gid, gver),
        (None, Some((lid, lver))) => (lid, lver),
        (None, None) => {
            return Err(ParseError::Item {
                id: guid_raw.or(link_raw).unwrap_or_default(),
                reason: "missing or unrecognised arXiv id in guid/link".into(),
            });
        }
    };

    let err = |reason: &str| ParseError::Item {
        id: id.clone(),
        reason: reason.to_string(),
    };

    let title = plain_text(node, "title").ok_or_else(|| err("missing title"))?;

    let mut categories = Vec::new();
    for c in node
        .children()
        .filter(|n| is_plain(n, "category"))
        .filter_map(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !categories.iter().any(|existing| existing == c) {
            categories.push(c.to_string());
        }
    }
    if categories.is_empty() {
        return Err(err("no categories"));
    }

    let raw_desc = plain_child(node, "description")
        .and_then(|n| n.text())
        .unwrap_or("");
    let (desc_announce, abstract_text) = parse_description(raw_desc);

    let announce_type = ns_text(node, NS_ARXIV, "announce_type")
        .and_then(|s| AnnounceType::parse(&s))
        .or(desc_announce);

    let creators: Vec<String> = node
        .children()
        .filter(|n| is_ns(n, NS_DC, "creator"))
        .filter_map(|n| n.text().map(collapse_ws))
        .filter(|s| !s.is_empty())
        .collect();
    let authors = creators.join(", ");

    let license = ns_text(node, NS_DC, "rights");
    let pub_date = plain_text(node, "pubDate").and_then(|s| parse_rfc2822_utc(&s));

    Ok(Item {
        id,
        version,
        announce_type,
        title,
        authors,
        abstract_text,
        categories,
        license,
        pub_date,
    })
}

fn extract_id_from_guid(guid: &str) -> Option<(String, Option<String>)> {
    let trimmed = guid.trim();
    if let Some(rest) = trimmed.strip_prefix("oai:arXiv.org:") {
        return parse_id_tail(rest);
    }
    extract_id_from_link(trimmed)
}

fn extract_id_from_link(link: &str) -> Option<(String, Option<String>)> {
    let trimmed = link.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://arxiv.org/abs/")
        .or_else(|| trimmed.strip_prefix("http://arxiv.org/abs/"))
        .or_else(|| trimmed.strip_prefix("https://export.arxiv.org/abs/"))
        .or_else(|| trimmed.strip_prefix("http://export.arxiv.org/abs/"))?;
    parse_id_tail(rest)
}

fn parse_id_tail(raw: &str) -> Option<(String, Option<String>)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let (base, version) = split_version(raw);
    if base.is_empty() || base.ends_with('/') {
        return None;
    }
    Some((base.to_string(), version.map(String::from)))
}

/// Extract optional fallback `AnnounceType` and stripped abstract from `<description>`.
///
/// Live arXiv RSS `<description>` values look like:
/// `arXiv:2612.25151v1 Announce Type: new \nAbstract: ...`
fn parse_description(raw: &str) -> (Option<AnnounceType>, String) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }
    let mut announce = None;
    let body = if let Some(rest) = trimmed.strip_prefix("Abstract:") {
        rest
    } else if trimmed.starts_with("arXiv:") {
        let mut lines = trimmed.splitn(2, '\n');
        let first = lines.next().unwrap_or("");
        let rest = lines.next().unwrap_or("");
        if let Some((_, after)) = first.split_once("Announce Type:") {
            announce = AnnounceType::parse(after);
        }
        let rest_trimmed = rest.trim_start();
        if let Some(after_abs) = rest_trimmed.strip_prefix("Abstract:") {
            after_abs
        } else if !rest_trimmed.is_empty() {
            rest_trimmed
        } else if let Some((_, after_abs)) = first.split_once("Abstract:") {
            after_abs
        } else {
            ""
        }
    } else {
        trimmed
    };
    (announce, collapse_ws(body))
}

fn parse_rfc2822_utc(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(s.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn is_plain(n: &roxmltree::Node, name: &str) -> bool {
    n.is_element()
        && n.tag_name().name() == name
        && n.tag_name().namespace().is_none_or(str::is_empty)
}

fn is_ns(n: &roxmltree::Node, ns: &str, name: &str) -> bool {
    n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == Some(ns)
}

fn plain_child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| is_plain(c, name))
}

fn plain_text(n: roxmltree::Node, name: &str) -> Option<String> {
    let t = plain_child(n, name)?.text()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::path::Path;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rss")
            .join(name);
        let raw = std::fs::read_to_string(&path).unwrap();
        let start = raw.find("<?xml").expect("fixture has XML body");
        raw[start..].to_string()
    }

    #[test]
    fn split_version_handles_new_and_old_style_ids() {
        assert_eq!(split_version("2612.25151v1"), ("2612.25151", Some("v1")));
        assert_eq!(split_version("1407.0950v12"), ("1407.0950", Some("v12")));
        assert_eq!(split_version("2612.25151"), ("2612.25151", None));
        assert_eq!(split_version("cs/0701001v2"), ("cs/0701001", Some("v2")));
        assert_eq!(split_version("cs/0701001"), ("cs/0701001", None));
        assert_eq!(
            split_version("math.cv/0701001"),
            ("math.cv/0701001", None)
        );
        assert_eq!(split_version("cs/v1"), ("cs/v1", None));
        assert_eq!(split_version("v1"), ("v1", None));
    }

    #[test]
    fn captured_cs_sample_parses_all_announce_types_and_fields() {
        let feed = parse_feed(&fixture("rss_cs_sample_2026-12-17.txt")).unwrap();
        assert_eq!(feed.title.as_deref(), Some("cs updates on arXiv.org"));
        assert_eq!(
            feed.last_build_date,
            Some(Utc.with_ymd_and_hms(2026, 12, 17, 5, 36, 38).unwrap())
        );
        assert_eq!(
            feed.pub_date,
            Some(Utc.with_ymd_and_hms(2026, 12, 17, 5, 0, 0).unwrap())
        );
        assert!(feed.skipped.is_empty(), "skipped: {:?}", feed.skipped);
        assert_eq!(feed.items.len(), 8);

        let new_item = feed.items.iter().find(|i| i.id == "2612.25151").unwrap();
        assert_eq!(new_item.version.as_deref(), Some("v1"));
        assert_eq!(new_item.announce_type, Some(AnnounceType::New));
        assert_eq!(
            new_item.title,
            "Deep Monkey Studio: An AI-Native Platform for Programmable 3D Worlds"
        );
        assert_eq!(new_item.authors, "Wenpeng Zhang");
        assert_eq!(new_item.categories, ["cs.HC", "cs.SE"]);
        assert_eq!(
            new_item.license.as_deref(),
            Some("http://arxiv.org/licenses/nonexclusive-distrib/1.0/")
        );
        assert!(
            new_item
                .abstract_text
                .starts_with("AI-assisted 3D creation requires addressable objects"),
            "abstract: {}",
            new_item.abstract_text
        );
        assert!(!new_item.abstract_text.contains("Announce Type:"));
        assert!(!new_item.abstract_text.starts_with("Abstract:"));

        let cross = feed.items.iter().find(|i| i.id == "2010.06356").unwrap();
        assert_eq!(cross.announce_type, Some(AnnounceType::Cross));
        assert_eq!(cross.version.as_deref(), Some("v1"));
        assert_eq!(cross.categories, ["cs.SE", "cs.OS"]);

        let replace = feed.items.iter().find(|i| i.id == "1407.0950").unwrap();
        assert_eq!(replace.announce_type, Some(AnnounceType::Replace));
        assert_eq!(replace.version.as_deref(), Some("v5"));
        assert_eq!(replace.categories, ["cs.DS", "cs.CC"]);
        assert_eq!(
            replace.license.as_deref(),
            Some("http://creativecommons.org/licenses/by/4.0/")
        );

        let replace_cross = feed.items.iter().find(|i| i.id == "2409.05706").unwrap();
        assert_eq!(
            replace_cross.announce_type,
            Some(AnnounceType::ReplaceCross)
        );
        assert_eq!(replace_cross.version.as_deref(), Some("v2"));
        assert_eq!(
            replace_cross.categories,
            ["math.PR", "cs.NA", "math.AP", "math.NA"]
        );
    }

    #[test]
    fn xml_entities_in_rss_abstracts_are_decoded() {
        let feed = parse_feed(&fixture("rss_cs_sample_2026-12-17.txt")).unwrap();
        let lt_amp = feed.items.iter().find(|i| i.id == "2612.25519").unwrap();
        assert!(lt_amp.abstract_text.contains("(p<0.001)"));
        assert!(lt_amp.abstract_text.contains("Know & Understand"));
        assert!(!lt_amp.abstract_text.contains("&lt;"));
        assert!(!lt_amp.abstract_text.contains("&amp;"));

        let gt_amp = feed.items.iter().find(|i| i.id == "2612.25560").unwrap();
        assert!(gt_amp.abstract_text.contains("(p > 0.05)"));
        assert!(gt_amp.abstract_text.contains("S&P 500"));
        assert!(!gt_amp.abstract_text.contains("&gt;"));
    }

    #[test]
    fn captured_bad_archive_error_document_returns_feed_error() {
        let err = parse_feed(&fixture("rss_error_bad_archive_2026-12-17.txt")).unwrap_err();
        match err {
            ParseError::FeedError(msg) => {
                assert!(msg.contains("Bad archive 'bogus_set_xyz'"), "{msg}");
            }
            other => panic!("expected FeedError, got {other:?}"),
        }
    }

    #[test]
    fn empty_weekend_feed_returns_zero_items() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>cs updates on arXiv.org</title>
    <lastBuildDate>Sat, 19 Dec 2026 05:00:00 +0000</lastBuildDate>
    <pubDate>Sat, 19 Dec 2026 00:00:00 -0500</pubDate>
  </channel>
</rss>"#;
        let feed = parse_feed(xml).unwrap();
        assert!(feed.items.is_empty());
        assert!(feed.skipped.is_empty());
        assert_eq!(
            feed.pub_date,
            Some(Utc.with_ymd_and_hms(2026, 12, 19, 5, 0, 0).unwrap())
        );
    }

    #[test]
    fn old_style_id_link_fallback_and_malformed_items_are_handled() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>cs updates on arXiv.org</title>
    <item>
      <title>Old style paper</title>
      <link>https://arxiv.org/abs/cs/0701001v2</link>
      <description>arXiv:cs/0701001v2 Announce Type: replace
Abstract: A classic systems paper.</description>
      <guid isPermaLink="false">oai:arXiv.org:cs/0701001v2</guid>
      <category>cs.PF</category>
      <category>cs.PF</category>
      <category>cs.NI</category>
      <dc:creator>Alice</dc:creator>
      <dc:creator>Bob</dc:creator>
    </item>
    <item>
      <title>Broken item without id</title>
      <category>cs.OS</category>
    </item>
    <item>
      <guid>oai:arXiv.org:2612.99999v1</guid>
      <title>Missing categories</title>
    </item>
  </channel>
</rss>"#;
        let feed = parse_feed(xml).unwrap();
        assert_eq!(feed.items.len(), 1);
        assert_eq!(feed.skipped.len(), 2);
        let item = &feed.items[0];
        assert_eq!(item.id, "cs/0701001");
        assert_eq!(item.version.as_deref(), Some("v2"));
        assert_eq!(item.announce_type, Some(AnnounceType::Replace));
        assert_eq!(item.authors, "Alice, Bob");
        assert_eq!(item.categories, ["cs.PF", "cs.NI"]);
        assert_eq!(item.abstract_text, "A classic systems paper.");
    }

    #[test]
    fn non_rss_xml_and_invalid_xml_fail() {
        assert!(matches!(parse_feed("<not valid"), Err(ParseError::Xml(_))));
        assert!(matches!(
            parse_feed(r#"<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom"/>"#),
            Err(ParseError::Unexpected)
        ));
    }
}
