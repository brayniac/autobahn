//! The `search_papers` and `get_paper` MCP tools: the arXiv corpus of a
//! `researcher serve` instance, consulted mid-task. The server proxies
//! `GET /api/v1/papers/search` and `GET /api/v1/papers/<id>/text` (crate
//! `researcher`, `src/api.rs` and `src/fulltext.rs`); the corpus stays on the
//! researcher's host.
//!
//! The researcher's base URL is `serve --researcher-url`, the one the
//! `/research` pages read. Nothing the tools return names it. A 400's
//! message is passed on, cut to 300 characters, because it describes the
//! caller's arguments; every other researcher message, which can name its
//! paths, goes to the server log only: that tool error is written here from
//! the researcher's error code.

use chrono::NaiveDate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::web::research_client::{
    CorpusError, PaperSearchQuery, PaperSearchWire, PaperTextWire, ResearchClient, arxiv_abs_url,
    parse_date, validate_arxiv_id,
};

/// Hits when the call names no `k`.
pub const DEFAULT_K: usize = 10;
/// The most hits one `search_papers` call returns. The researcher allows
/// 100; a hit is about 600 bytes, so 25 keeps a result near 15 KB.
pub const MAX_K: usize = 25;
/// The longest query accepted, in bytes (the researcher's limit).
pub const MAX_QUERY_BYTES: usize = 1000;
/// The longest category accepted, in bytes (the researcher's limit).
pub const MAX_CATEGORY_BYTES: usize = 64;
/// Characters of text when the call names no `max_chars`.
pub const DEFAULT_MAX_CHARS: usize = 20_000;
/// The most characters of text one `get_paper` call returns. A 40-page
/// paper is about 150,000 characters, so it takes three calls or more.
pub const MAX_CHARS: usize = 50_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchPapersArgs {
    /// Free text, at most 1000 bytes. Common English words are dropped and
    /// the rest must all match a paper's title or abstract; when no paper
    /// has them all, papers with any of them are returned (matched "any").
    pub query: String,
    /// How many hits, 1 to 25. Default 10.
    pub k: Option<u32>,
    /// An arXiv category such as cs.DC, primary or cross-listed.
    pub category: Option<String>,
    /// YYYY-MM-DD: only papers first submitted on or after this day.
    pub since: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetPaperArgs {
    /// arXiv id, e.g. 2612.00001 or cs/0701001. An "arXiv:" prefix and a
    /// version suffix (v2) are accepted; the text is of the newest version.
    pub id: String,
    /// Character offset into the text to start at: 0 (default), or the
    /// next_offset of the previous call.
    pub offset: Option<u64>,
    /// Characters to return, 1 to 50000. Default 20000.
    pub max_chars: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema, PartialEq)]
pub struct PaperHits {
    /// all: every query word is in each hit; any: no paper had them all,
    /// so each hit has at least one.
    pub matched: String,
    /// Best first.
    pub hits: Vec<PaperHit>,
}

#[derive(Debug, Serialize, JsonSchema, PartialEq)]
pub struct PaperHit {
    pub id: String,
    pub title: String,
    /// Abstract text around the matches, each match between `**`; `…` marks
    /// text left out.
    pub snippet: String,
    /// Primary first.
    pub categories: Vec<String>,
    /// First submission, RFC 3339 UTC, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted: Option<String>,
    /// The arxiv.org abstract page.
    pub link: String,
}

#[derive(Debug, Serialize, JsonSchema, PartialEq)]
pub struct PaperText {
    pub id: String,
    /// The PDF version the text is of.
    pub version: u32,
    /// The arxiv.org abstract page.
    pub link: String,
    /// ok, or empty: the PDF has little text layer (a scan, say); the text
    /// is returned either way.
    pub status: String,
    /// Pages in the paper. The text marks each with a "[page N/M]" line.
    pub pages: usize,
    /// Characters in the whole text, page markers included.
    pub total_chars: usize,
    /// Where this part starts.
    pub offset: usize,
    pub text: String,
    /// Where the next part starts: pass it as offset. Absent after the last
    /// part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// The researcher's query for `args`, or why the arguments are refused.
pub fn search_query(args: &SearchPapersArgs) -> Result<PaperSearchQuery, String> {
    let q = args.query.trim();
    if q.is_empty() {
        return Err("query is required: the words to search titles and abstracts for".into());
    }
    if q.len() > MAX_QUERY_BYTES {
        return Err(format!("query must be at most {MAX_QUERY_BYTES} bytes"));
    }
    let k = match args.k {
        None => DEFAULT_K,
        Some(k) if (1..=MAX_K as u32).contains(&k) => k as usize,
        Some(k) => return Err(format!("k must be from 1 to {MAX_K}: {k}")),
    };
    let category = match args.category.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(c) if c.len() > MAX_CATEGORY_BYTES => {
            return Err(format!(
                "category must be at most {MAX_CATEGORY_BYTES} bytes"
            ));
        }
        Some(c) => Some(c.to_string()),
    };
    let since: Option<NaiveDate> = match args.since.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(d) => Some(parse_date(d).map_err(|e| format!("since: {e}"))?),
    };
    Ok(PaperSearchQuery {
        q: q.to_string(),
        k,
        category,
        since,
    })
}

/// The unversioned arXiv id in `raw`, or why it is not one.
pub fn paper_id(raw: &str) -> Result<String, String> {
    let mut id = raw.trim();
    if id.len() >= 6 && id[..6].eq_ignore_ascii_case("arxiv:") {
        id = id[6..].trim_start();
    }
    if let Some((base, v)) = id.rsplit_once('v')
        && !v.is_empty()
        && v.bytes().all(|b| b.is_ascii_digit())
        && validate_arxiv_id(base).is_ok()
    {
        id = base;
    }
    validate_arxiv_id(id)?;
    Ok(id.to_string())
}

/// The abstract page of `id`, falling back to the researcher's link.
fn link(id: &str, upstream: &str) -> String {
    arxiv_abs_url(id).unwrap_or_else(|| upstream.to_string())
}

/// The tool result for a search answer.
pub fn hits(wire: PaperSearchWire, k: usize) -> PaperHits {
    PaperHits {
        matched: wire.matched,
        hits: wire
            .hits
            .into_iter()
            .take(k)
            .map(|h| PaperHit {
                link: link(&h.id, &h.link),
                id: h.id,
                title: h.title,
                snippet: h.snippet,
                categories: h.categories,
                submitted: h.submitted,
            })
            .collect(),
    }
}

/// The part of the paper's text from `offset`, at most `max_chars`
/// characters. Offsets count characters (Unicode scalar values) of the
/// whole text, which is each page after a "[page N/M]" line.
pub fn text_part(
    wire: PaperTextWire,
    offset: Option<u64>,
    max_chars: Option<u64>,
) -> Result<PaperText, String> {
    let max = match max_chars {
        None => DEFAULT_MAX_CHARS,
        Some(n) if (1..=MAX_CHARS as u64).contains(&n) => n as usize,
        Some(n) => return Err(format!("max_chars must be from 1 to {MAX_CHARS}: {n}")),
    };
    let pages = wire.pages.len();
    let mut whole = String::new();
    for (i, page) in wire.pages.iter().enumerate() {
        whole.push_str(&format!("[page {}/{pages}]\n", i + 1));
        whole.push_str(page.trim_end());
        whole.push_str("\n\n");
    }
    let total = whole.chars().count();
    let start = usize::try_from(offset.unwrap_or(0)).unwrap_or(usize::MAX);
    if start > total || (start == total && total > 0) {
        return Err(format!(
            "offset {start} is past the end of the text of {} ({total} characters)",
            wire.id
        ));
    }
    let end = start.saturating_add(max).min(total);
    let text: String = whole.chars().skip(start).take(end - start).collect();
    Ok(PaperText {
        link: link(&wire.id, &wire.link),
        id: wire.id,
        version: wire.version,
        status: wire.status,
        pages,
        total_chars: total,
        offset: start,
        text,
        next_offset: (end < total).then_some(end),
    })
}

/// The tool error for a failed corpus call, naming its cause. `paper` is
/// the id asked for by `get_paper`.
pub fn corpus_error(e: &CorpusError, paper: Option<&str>) -> String {
    let what = match paper {
        Some(id) => format!("paper {id}"),
        None => "the paper".to_string(),
    };
    match e {
        CorpusError::Unreachable => "researcher_unavailable: the paper corpus cannot be reached \
             right now (the researcher is down or unreachable from this server); try again later"
            .into(),
        CorpusError::Timeout => "researcher_timeout: the paper corpus did not answer in time; \
             try again later, or a narrower query"
            .into(),
        CorpusError::Invalid => {
            "researcher_error: the paper corpus returned a response this server cannot read".into()
        }
        CorpusError::Status {
            status,
            code,
            message,
        } => match (status, code.as_str()) {
            (400, _) => {
                let m: String = message.chars().take(300).collect();
                if m.is_empty() {
                    "bad_request: the paper corpus refused the arguments".into()
                } else {
                    format!("bad_request: {m}")
                }
            }
            (401, _) => "researcher_unauthorized: the paper corpus refused this server's \
                 token; the server's --researcher-token-file is unset or does not match the \
                 researcher's"
                .into(),
            (404, "not_found") => format!(
                "not_found: {what} is not in the corpus (an unknown id, or withdrawn from \
                 arXiv's listing)"
            ),
            (404, "not_in_bucket") => format!(
                "not_in_bucket: {what} has no PDF in arXiv's bulk bucket, so its text cannot be \
                 retrieved; read it on arxiv.org"
            ),
            (404, _) => "researcher_outdated: the researcher does not serve this route; it \
                 needs researcher 0.9.11 or later"
                .into(),
            (422, "extraction_failed") => format!(
                "extraction_failed: the PDF of {what} could not be turned into text; read it on \
                 arxiv.org"
            ),
            (422, "too_large") => format!(
                "too_large: the PDF of {what} is too large to fetch on demand; read it on \
                 arxiv.org"
            ),
            (502, "bucket_error") => format!(
                "bucket_error: fetching the PDF of {what} from arXiv's bucket failed; try again \
                 later"
            ),
            (503, "busy") => "busy: the corpus is fetching another paper's text or is busy; \
                 retry in a few seconds"
                .into(),
            (503, "no_mirror") => {
                "no_mirror: the researcher has no PDF mirror set up, so it serves no full text"
                    .into()
            }
            (503, "no_extractor") => {
                "no_extractor: the researcher cannot run pdftotext, so it extracts no text".into()
            }
            (503, "read_only") => format!(
                "read_only: {what} has no extracted text yet, and the researcher runs read-only, \
                 so it fetches none"
            ),
            (503, "text_missing") => format!(
                "text_missing: the researcher has recorded text of {what} but cannot read it \
                 (its mirror storage is not mounted)"
            ),
            (504, _) => "researcher_timeout: the paper corpus timed out on the query; try a \
                 narrower query"
                .into(),
            (status, "") => {
                format!("researcher_error: the paper corpus answered HTTP {status}")
            }
            (status, code) => {
                format!("researcher_error: the paper corpus answered HTTP {status} ({code})")
            }
        },
    }
}

/// `search_papers`.
pub async fn search(
    client: Option<&ResearchClient>,
    args: &SearchPapersArgs,
) -> Result<PaperHits, String> {
    let query = search_query(args)?;
    let client = client.ok_or_else(unconfigured)?;
    let wire = client
        .paper_search(&query)
        .await
        .map_err(|e| corpus_error(&e, None))?;
    Ok(hits(wire, query.k))
}

/// `get_paper`.
pub async fn get(
    client: Option<&ResearchClient>,
    args: &GetPaperArgs,
) -> Result<PaperText, String> {
    let id = paper_id(&args.id)?;
    let client = client.ok_or_else(unconfigured)?;
    let wire = client
        .paper_text(&id)
        .await
        .map_err(|e| corpus_error(&e, Some(&id)))?;
    text_part(wire, args.offset, args.max_chars)
}

fn unconfigured() -> String {
    "not_configured: this autobahn server has no paper corpus (serve has no --researcher-url)"
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(pages: &[&str]) -> PaperTextWire {
        PaperTextWire {
            id: "2612.00001".into(),
            version: 2,
            status: "ok".into(),
            pages: pages.iter().map(|p| p.to_string()).collect(),
            link: String::new(),
        }
    }

    #[test]
    fn ids_lose_a_prefix_and_a_version() {
        assert_eq!(paper_id(" arXiv:2612.00001v3 ").unwrap(), "2612.00001");
        assert_eq!(paper_id("ARXIV: cs/0701001").unwrap(), "cs/0701001");
        assert_eq!(paper_id("cs/0701001v1").unwrap(), "cs/0701001");
        assert!(paper_id("../etc/passwd").is_err());
        assert!(paper_id("2612.00001?x=1").is_err());
        assert!(paper_id("").is_err());
    }

    #[test]
    fn search_arguments_are_checked() {
        let args = |q: &str, k: Option<u32>, since: Option<&str>| SearchPapersArgs {
            query: q.into(),
            k,
            category: Some("  ".into()),
            since: since.map(str::to_string),
        };
        let q = search_query(&args(" tail latency ", None, Some("2026-01-02"))).unwrap();
        assert_eq!((q.q.as_str(), q.k, q.category), ("tail latency", 10, None));
        assert_eq!(q.since, NaiveDate::from_ymd_opt(2026, 1, 2));
        assert!(search_query(&args("x", Some(26), None)).is_err());
        assert!(search_query(&args("x", Some(0), None)).is_err());
        assert_eq!(search_query(&args("x", Some(25), None)).unwrap().k, 25);
        assert!(search_query(&args("  ", None, None)).is_err());
        assert!(search_query(&args("x", None, Some("2026-1-2"))).is_err());
        assert!(search_query(&args(&"a".repeat(1001), None, None)).is_err());
    }

    #[test]
    fn text_comes_in_parts_that_join_to_the_whole() {
        let w = wire(&["héllo wörld\n", "second page"]);
        let whole = text_part(w.clone(), None, Some(50_000)).unwrap();
        assert_eq!(
            whole.text,
            "[page 1/2]\nhéllo wörld\n\n[page 2/2]\nsecond page\n\n"
        );
        assert_eq!(whole.next_offset, None);
        assert_eq!(whole.total_chars, whole.text.chars().count());
        assert_eq!(whole.link, "https://arxiv.org/abs/2612.00001");

        let mut joined = String::new();
        let mut offset = Some(0);
        let mut calls = 0;
        while let Some(o) = offset {
            let part = text_part(w.clone(), Some(o as u64), Some(7)).unwrap();
            assert!(part.text.chars().count() <= 7);
            assert_eq!(part.offset, o);
            joined.push_str(&part.text);
            offset = part.next_offset;
            calls += 1;
        }
        assert_eq!(joined, whole.text);
        assert_eq!(calls, whole.total_chars.div_ceil(7));
    }

    #[test]
    fn text_limits_are_checked() {
        let w = wire(&["abc"]);
        let total = text_part(w.clone(), None, None).unwrap().total_chars;
        assert!(text_part(w.clone(), Some(total as u64), None).is_err());
        assert!(text_part(w.clone(), Some(u64::MAX), None).is_err());
        assert!(text_part(w.clone(), None, Some(0)).is_err());
        assert!(text_part(w.clone(), None, Some(50_001)).is_err());
        let empty = text_part(wire(&[]), None, None).unwrap();
        assert_eq!((empty.text.as_str(), empty.next_offset), ("", None));
    }

    #[test]
    fn errors_name_the_cause_and_not_the_researcher() {
        let status = |s: u16, code: &str| CorpusError::Status {
            status: s,
            code: code.into(),
            message: "/srv/arxiv/pdf/2612/00001v2.pdf: no such file".into(),
        };
        for (e, want) in [
            (CorpusError::Unreachable, "researcher_unavailable"),
            (CorpusError::Timeout, "researcher_timeout"),
            (CorpusError::Invalid, "researcher_error"),
            (status(404, "not_found"), "not_found"),
            (status(404, "not_in_bucket"), "not_in_bucket"),
            (status(404, "unknown_route"), "researcher_outdated"),
            (status(422, "extraction_failed"), "extraction_failed"),
            (status(422, "too_large"), "too_large"),
            (status(502, "bucket_error"), "bucket_error"),
            (status(503, "busy"), "busy"),
            (status(503, "no_mirror"), "no_mirror"),
            (status(503, "no_extractor"), "no_extractor"),
            (status(503, "read_only"), "read_only"),
            (status(503, "text_missing"), "text_missing"),
            (status(504, "timeout"), "researcher_timeout"),
            (status(500, "internal"), "researcher_error"),
        ] {
            let text = corpus_error(&e, Some("2612.00001"));
            assert!(text.starts_with(&format!("{want}:")), "{e:?}: {text}");
            assert!(!text.contains("/srv"), "{text}");
        }
    }

    #[test]
    fn a_bad_request_passes_its_message_on_cut_to_300_chars() {
        let echo = "invalid k \"abc\": not a number";
        let bad = |message: String| CorpusError::Status {
            status: 400,
            code: "bad_request".into(),
            message,
        };
        let text = corpus_error(&bad(echo.into()), None);
        assert_eq!(text, format!("bad_request: {echo}"));

        let long = format!("{echo}{}", "x".repeat(400));
        let text = corpus_error(&bad(long.clone()), None);
        let kept: String = long.chars().take(300).collect();
        assert_eq!(text, format!("bad_request: {kept}"));

        let text = corpus_error(&bad(String::new()), None);
        assert_eq!(text, "bad_request: the paper corpus refused the arguments");
    }
}
