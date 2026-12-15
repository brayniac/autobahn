//! Parser for arXiv OAI-PMH `ListRecords` responses in the `arXivRaw` format.
//!
//! Pure: takes the response body, returns typed records. No I/O. The shapes
//! handled here come from captures in `tests/fixtures/oai/`; see the README
//! there for what each one showed.

use chrono::{DateTime, NaiveDate, Utc};

/// One page of a `ListRecords` harvest.
#[derive(Debug)]
pub struct Page {
    pub records: Vec<Record>,
    /// The token for the next page. `None` when the harvest is complete,
    /// which arXiv signals either with an empty `<resumptionToken/>` (last
    /// page of a multi-page harvest) or with no element at all (single page).
    pub resumption_token: Option<String>,
    /// The `<responseDate>`: when the origin server generated the response.
    /// arXiv's CDN can serve a response generated hours or weeks earlier,
    /// so this is the time the page's data is current as of.
    pub response_date: Option<DateTime<Utc>>,
    /// The response was an OAI-PMH `noRecordsMatch` error.
    pub no_records_match: bool,
    /// Records that could not be parsed, with the reason. The rest of the
    /// page is still returned.
    pub skipped: Vec<ParseError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// arXiv id, e.g. `2612.02924`, kept as an opaque string because old
    /// identifiers look like `cs/0112017`.
    pub id: String,
    /// Date the record last changed. Includes revisions of old papers.
    pub datestamp: NaiveDate,
    /// `setSpec` values from the header, e.g. `cs:cs:PF`.
    pub sets: Vec<String>,
    /// `None` for a deleted record, which has a header and no metadata.
    pub metadata: Option<Metadata>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Metadata {
    pub title: String,
    pub authors: String,
    pub abstract_text: String,
    /// Space-separated in the source; the first is the primary category.
    pub categories: Vec<String>,
    pub comments: Option<String>,
    pub license: Option<String>,
    /// Every version with its posting time, in source order (v1 first).
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    /// `v1`, `v2`, ...
    pub label: String,
    pub date: DateTime<Utc>,
}

impl Metadata {
    /// The v1 posting time: when the paper was first submitted. The
    /// `arXiv` format's `<created>` is not this; it holds the latest
    /// version's date.
    pub fn submitted(&self) -> Option<DateTime<Utc>> {
        self.versions
            .iter()
            .find(|v| v.label == "v1")
            .map(|v| v.date)
    }

    pub fn primary_category(&self) -> Option<&str> {
        self.categories.first().map(String::as_str)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("response is not XML: {0}")]
    Xml(#[from] roxmltree::Error),
    #[error("OAI-PMH error {code}: {message}")]
    Oai { code: String, message: String },
    #[error("record {id:?}: {reason}")]
    Record { id: String, reason: String },
    #[error("response has no ListRecords, ListSets or error element")]
    Unexpected,
}

/// Parse a `ListRecords` response body.
///
/// `noRecordsMatch` is returned as an empty page with `no_records_match`
/// set. arXiv sends it, with HTTP 200, for a date range with no records and
/// also for a resumption token past the end of the list; the caller decides
/// which it is. Every other OAI-PMH error is an `Err`.
///
/// A record that cannot be parsed goes into `Page::skipped`; the other
/// records on the page are returned.
pub fn parse_list_records(body: &str) -> Result<Page, ParseError> {
    let doc = roxmltree::Document::parse(body)?;
    let root = doc.root_element();
    let response_date = text(root, "responseDate")
        .and_then(|d| DateTime::parse_from_rfc3339(&d).ok())
        .map(|d| d.with_timezone(&Utc));

    if let Some(err) = child(root, "error") {
        let code = err.attribute("code").unwrap_or("").to_string();
        if code == "noRecordsMatch" {
            return Ok(Page {
                records: Vec::new(),
                resumption_token: None,
                response_date,
                no_records_match: true,
                skipped: Vec::new(),
            });
        }
        return Err(ParseError::Oai {
            code,
            message: err.text().unwrap_or("").trim().to_string(),
        });
    }

    let list = child(root, "ListRecords").ok_or(ParseError::Unexpected)?;
    let mut records = Vec::new();
    let mut skipped = Vec::new();
    for rec in list.children().filter(|n| is(n, "record")) {
        match parse_record(rec) {
            Ok(r) => records.push(r),
            Err(e) => skipped.push(e),
        }
    }

    let resumption_token = child(list, "resumptionToken")
        .and_then(|t| t.text())
        .map(str::trim)
        // Captured last pages use an empty element, which has no text; the
        // filter also covers a whitespace-only token, not seen in a capture.
        .filter(|t| !t.is_empty())
        .map(String::from);

    Ok(Page {
        records,
        resumption_token,
        response_date,
        no_records_match: false,
        skipped,
    })
}

/// One page of a `ListSets` response.
#[derive(Debug)]
pub struct SetsPage {
    /// `setSpec` values in source order, without repeats. arXiv lists the
    /// `physics:` archives that have no categories twice
    /// (tests/fixtures/oai/README.md).
    pub sets: Vec<String>,
    /// The token for the next page; `None` when the list is complete.
    pub resumption_token: Option<String>,
}

/// Parse a `ListSets` response body. Every OAI-PMH error is an `Err`.
pub fn parse_list_sets(body: &str) -> Result<SetsPage, ParseError> {
    let doc = roxmltree::Document::parse(body)?;
    let root = doc.root_element();
    if let Some(err) = child(root, "error") {
        return Err(ParseError::Oai {
            code: err.attribute("code").unwrap_or("").to_string(),
            message: err.text().unwrap_or("").trim().to_string(),
        });
    }
    let list = child(root, "ListSets").ok_or(ParseError::Unexpected)?;
    let mut sets: Vec<String> = Vec::new();
    for spec in list
        .children()
        .filter(|n| is(n, "set"))
        .filter_map(|n| text(n, "setSpec"))
    {
        if !sets.contains(&spec) {
            sets.push(spec);
        }
    }
    let resumption_token = child(list, "resumptionToken")
        .and_then(|t| t.text())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from);
    Ok(SetsPage {
        sets,
        resumption_token,
    })
}

fn parse_record(rec: roxmltree::Node) -> Result<Record, ParseError> {
    let header = child(rec, "header").ok_or_else(|| ParseError::Record {
        id: String::new(),
        reason: "no header".into(),
    })?;
    let identifier = text(header, "identifier").unwrap_or_default();
    let err = |reason: &str| ParseError::Record {
        id: identifier.clone(),
        reason: reason.to_string(),
    };
    let id = identifier
        .strip_prefix("oai:arXiv.org:")
        .ok_or_else(|| err("identifier lacks oai:arXiv.org: prefix"))?
        .to_string();
    let datestamp = text(header, "datestamp")
        .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
        .ok_or_else(|| err("missing or malformed datestamp"))?;
    let sets = header
        .children()
        .filter(|n| is(n, "setSpec"))
        .filter_map(|n| n.text().map(|t| t.trim().to_string()))
        .collect();

    if header.attribute("status") == Some("deleted") {
        return Ok(Record {
            id,
            datestamp,
            sets,
            metadata: None,
        });
    }

    let raw = child(rec, "metadata")
        .and_then(|m| child(m, "arXivRaw"))
        .ok_or_else(|| err("no arXivRaw metadata (wrong metadataPrefix?)"))?;

    let mut versions = Vec::new();
    for v in raw.children().filter(|n| is(n, "version")) {
        let label = v.attribute("version").unwrap_or("").to_string();
        let date_text = text(v, "date").ok_or_else(|| err("version without date"))?;
        let date = DateTime::parse_from_rfc2822(&date_text)
            .map_err(|e| err(&format!("version {label} date {date_text:?}: {e}")))?
            .with_timezone(&Utc);
        versions.push(Version { label, date });
    }
    if versions.is_empty() {
        return Err(err("no versions"));
    }

    let metadata = Metadata {
        title: text(raw, "title").ok_or_else(|| err("no title"))?,
        authors: text(raw, "authors").unwrap_or_default(),
        abstract_text: text(raw, "abstract").unwrap_or_default(),
        categories: text(raw, "categories")
            .ok_or_else(|| err("no categories"))?
            .split_whitespace()
            .map(String::from)
            .collect(),
        comments: text(raw, "comments"),
        license: text(raw, "license"),
        versions,
    };

    Ok(Record {
        id,
        datestamp,
        sets,
        metadata: Some(metadata),
    })
}

fn is(n: &roxmltree::Node, name: &str) -> bool {
    n.is_element() && n.tag_name().name() == name
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| is(c, name))
}

/// Trimmed text of a named child, with internal whitespace runs collapsed.
fn text(n: roxmltree::Node, name: &str) -> Option<String> {
    let t = child(n, name)?.text()?;
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    (!t.is_empty()).then_some(t)
}
