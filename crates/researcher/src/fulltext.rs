//! The full text of one paper on demand, for
//! `GET /api/v1/papers/<id>/text`.
//!
//! A paper whose newest stored PDF has an extraction in `texts` is answered
//! from the text file. Otherwise `serve` mirrors that one PDF (the newest
//! version the bucket listing has, listing the paper's versions first when
//! `gcs_objects` has none), extracts it with `pdftotext`, records both in
//! `pdfs` and `texts` as `mirror fetch` and `mirror extract` do, and answers
//! with the text. Nothing else is fetched: the mirror's full texts grow one
//! consulted paper at a time. One fetch runs at a time; a second request
//! that needs one meanwhile is answered `503 busy`.

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Mutex, TryLockError};
use std::time::Duration;
use tracing::{info, warn};

use crate::api::{self, API_VERSION, JsonResponse};
use crate::db::Db;
use crate::extract::{self, ExtractPlan, Outcome};
use crate::gcs::Object;
use crate::mirror::{self, Bucket, Downloaded};

/// PDFs larger than this are not fetched on demand.
pub const DEFAULT_MAX_PDF_BYTES: u64 = 50_000_000;
/// How long `pdftotext` may run on one PDF on demand.
pub const DEFAULT_EXTRACT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a write on the demand's own connection waits for the lock.
const WRITE_BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// What `serve` needs to answer `/api/v1/papers/<id>/text`.
pub struct FullText {
    /// The database, opened read-write for each fetch.
    pub db_path: PathBuf,
    /// The mirror root (`RESEARCHER_MIRROR`). Without it every request
    /// answers `503 no_mirror`.
    pub root: Option<PathBuf>,
    pub pdftotext: PathBuf,
    pub extract_timeout: Duration,
    pub max_pdf_bytes: u64,
    pub bucket: Bucket,
    /// `serve --read-only`: answer stored texts only.
    pub read_only: bool,
    /// Held while one paper is fetched and extracted.
    pub(crate) busy: Mutex<()>,
}

impl FullText {
    pub fn new(db_path: PathBuf, root: Option<PathBuf>, bucket: Bucket) -> Self {
        Self {
            db_path,
            root,
            pdftotext: PathBuf::from("pdftotext"),
            extract_timeout: DEFAULT_EXTRACT_TIMEOUT,
            max_pdf_bytes: DEFAULT_MAX_PDF_BYTES,
            bucket,
            read_only: false,
            busy: Mutex::new(()),
        }
    }
}

/// The body of a `200` answer.
#[derive(Debug, Serialize)]
pub struct TextResponse {
    pub api_version: u32,
    pub id: String,
    /// The PDF version the text is of.
    pub version: u32,
    /// `ok`, or `empty`: under 200 non-whitespace characters per page, as
    /// for a scan with no text layer. The text is returned either way.
    pub status: String,
    /// `stored`: extracted before this request; `extracted`: by it.
    pub source: &'static str,
    /// The text of each page, in order: pdftotext's output split at the
    /// form feed it writes after each page.
    pub pages: Vec<String>,
    pub bytes: u64,
    pub extractor: String,
    pub extracted_at: String,
    pub link: String,
}

/// The newest stored PDF of a paper and its extraction of the same
/// generation, if any.
struct Stored {
    version: u32,
    generation: i64,
    pdf_path: String,
    text: Option<StoredText>,
}

struct StoredText {
    status: String,
    path: Option<String>,
    error: Option<String>,
    extractor: String,
    extracted_at: String,
}

fn stored(db: &Db, id: &str) -> Result<Option<Stored>> {
    Ok(db
        .conn
        .query_row(
            "SELECT f.version, f.generation, f.path, t.status, t.path, t.error, t.extractor,
                    t.extracted_at
             FROM pdfs f
             LEFT JOIN texts t ON t.paper_id = f.paper_id AND t.version = f.version
                              AND t.generation = f.generation
             WHERE f.paper_id = ?1 ORDER BY f.version DESC LIMIT 1",
            params![id],
            |r| {
                let status: Option<String> = r.get(3)?;
                Ok(Stored {
                    version: r.get(0)?,
                    generation: r.get(1)?,
                    pdf_path: r.get(2)?,
                    text: match status {
                        None => None,
                        Some(status) => Some(StoredText {
                            status,
                            path: r.get(4)?,
                            error: r.get(5)?,
                            extractor: r.get(6)?,
                            extracted_at: r.get(7)?,
                        }),
                    },
                })
            },
        )
        .optional()?)
}

/// The newest version of `id` the bucket listing has.
fn newest_object(db: &Db, id: &str) -> Result<Option<Object>> {
    Ok(db
        .conn
        .query_row(
            "SELECT name, size, md5, generation FROM gcs_objects
             WHERE paper_id = ?1 ORDER BY version DESC LIMIT 1",
            params![id],
            |r| {
                let md5: Option<Vec<u8>> = r.get(2)?;
                Ok(Object {
                    name: r.get(0)?,
                    size: r.get::<_, i64>(1)? as u64,
                    md5: md5.and_then(|m| m.try_into().ok()),
                    generation: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Split pdftotext's output into pages at its form feeds. The feed after
/// the last page ends that page; it does not start an empty one.
pub fn pages(text: &str) -> Vec<String> {
    let text = text.strip_suffix('\u{c}').unwrap_or(text);
    text.split('\u{c}').map(str::to_string).collect()
}

/// A failure answered with its own status and code.
struct Refused(JsonResponse);

fn refuse(status: u16, code: &'static str, message: impl Into<String>) -> Refused {
    Refused(api::error_response(status, code, message, None))
}

fn internal(e: anyhow::Error) -> Refused {
    refuse(500, "internal", format!("{e:#}"))
}

/// Answer `GET /api/v1/papers/<id>/text` for a valid unversioned `id`.
/// `db` is the worker's read-only connection.
pub(crate) fn handle(db: &Db, text: Option<&FullText>, id: &str) -> JsonResponse {
    match answer(db, text, id) {
        Ok(resp) => match serde_json::to_vec(&resp) {
            Ok(body) => JsonResponse {
                status: 200,
                body,
                retry_after: None,
            },
            Err(e) => api::error_response(500, "internal", format!("encoding: {e}"), None),
        },
        Err(Refused(resp)) => resp,
    }
}

fn answer(db: &Db, text: Option<&FullText>, id: &str) -> Result<TextResponse, Refused> {
    let deleted: Option<bool> = db
        .conn
        .query_row(
            "SELECT deleted FROM papers WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| internal(e.into()))?;
    match deleted {
        None => return Err(refuse(404, "not_found", format!("paper {id:?} not found"))),
        Some(true) => {
            return Err(refuse(
                404,
                "not_found",
                format!("paper {id:?} is withdrawn from arXiv's listing (deleted)"),
            ));
        }
        Some(false) => {}
    }
    let Some(cfg) = text else {
        return Err(refuse(
            503,
            "no_mirror",
            "this serve has no full-text setup",
        ));
    };
    let Some(root) = cfg.root.as_ref() else {
        return Err(refuse(
            503,
            "no_mirror",
            "serve has no mirror root: set RESEARCHER_MIRROR or pass serve --mirror",
        ));
    };
    let found = stored(db, id).map_err(internal)?;
    if let Some(s) = &found
        && let Some(t) = &s.text
    {
        return from_stored(root, id, s.version, t, "stored");
    }
    if cfg.read_only {
        return Err(refuse(
            503,
            "read_only",
            format!(
                "paper {id} has no extracted text, and serve runs with --read-only, \
                 so it fetches none"
            ),
        ));
    }
    // A panic while the guard is held poisons the mutex, and serve survives
    // the panic, so a poisoned lock must still be taken: it guards no data,
    // and refusing it would answer 503 busy to every demand until a restart.
    let _held = match cfg.busy.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => {
            return Err(Refused(api::busy(
                "another paper's text is being fetched; retry shortly",
            )));
        }
    };
    mirror::check_marker(root).map_err(|e| refuse(503, "no_mirror", format!("{e:#}")))?;
    let mut wdb = Db::open(&cfg.db_path)
        .and_then(|d| {
            d.set_busy_timeout(WRITE_BUSY_TIMEOUT)?;
            Ok(d)
        })
        .map_err(internal)?;
    // Read again on the writable connection: another request or a mirror
    // run may have stored it since.
    let pdf = match stored(&wdb, id).map_err(internal)? {
        Some(s) => {
            if let Some(t) = &s.text {
                return from_stored(root, id, s.version, t, "stored");
            }
            s
        }
        None => fetch(cfg, &mut wdb, root, id)?,
    };
    let plan = ExtractPlan {
        root: root.clone(),
        pdftotext: cfg.pdftotext.clone(),
        jobs: 1,
        limit: None,
        timeout: cfg.extract_timeout,
        retry: false,
    };
    let extractor = extract::extractor_version(&cfg.pdftotext)
        .map_err(|e| refuse(503, "no_extractor", format!("{e:#}")))?;
    let outcome = extract::extract_one(&plan, &pdf.pdf_path).map_err(|e| {
        refuse(
            503,
            "no_mirror",
            format!("extracting {}: {e:#}", pdf.pdf_path),
        )
    })?;
    extract::record_text(
        &wdb,
        id,
        pdf.version,
        pdf.generation,
        &pdf.pdf_path,
        &outcome,
        &extractor,
    )
    .map_err(internal)?;
    match &outcome {
        Outcome::Failed { error } => {
            warn!(paper = id, error = %error, "on-demand extraction failed")
        }
        _ => info!(paper = id, path = %pdf.pdf_path, "extracted on demand"),
    }
    let t = stored(&wdb, id)
        .map_err(internal)?
        .and_then(|s| s.text)
        .ok_or_else(|| internal(anyhow::anyhow!("the texts row just written is gone")))?;
    from_stored(root, id, pdf.version, &t, "extracted")
}

/// Download the newest listed version of `id` and record it in `pdfs`.
fn fetch(cfg: &FullText, db: &mut Db, root: &std::path::Path, id: &str) -> Result<Stored, Refused> {
    let relist = |db: &mut Db| -> Result<(), Refused> {
        let Some(prefix) = mirror::paper_prefix(id) else {
            return Err(refuse(
                404,
                "not_in_bucket",
                format!("no bucket folder for {id}"),
            ));
        };
        let objects = cfg
            .bucket
            .list(&prefix)
            .map_err(|e| refuse(502, "bucket_error", format!("listing {prefix}: {e:#}")))?;
        mirror::store_listing(db, &prefix, &objects, Utc::now()).map_err(internal)?;
        Ok(())
    };
    let not_in_bucket = || {
        refuse(
            404,
            "not_in_bucket",
            format!("arXiv's bucket has no PDF of {id}"),
        )
    };
    let mut listed_now = false;
    let mut obj = newest_object(db, id).map_err(internal)?;
    if obj.is_none() {
        relist(db)?;
        listed_now = true;
        obj = newest_object(db, id).map_err(internal)?;
    }
    // Two tries: a listing older than the object may name a version or a
    // generation the bucket no longer has; the paper is listed again once.
    for _ in 0..2 {
        let Some(o) = obj.take() else {
            return Err(not_in_bucket());
        };
        if o.size > cfg.max_pdf_bytes {
            return Err(refuse(
                422,
                "too_large",
                format!(
                    "the PDF of {id} is {} bytes, over the {} fetched on demand",
                    o.size, cfg.max_pdf_bytes
                ),
            ));
        }
        match cfg.bucket.download(&o, root) {
            Ok(Downloaded::Stored) => {
                mirror::record_pdf(db, id, &o, Utc::now()).map_err(internal)?;
                info!(paper = id, object = %o.name, bytes = o.size, "mirrored on demand");
                return stored(db, id)
                    .map_err(internal)?
                    .ok_or_else(|| internal(anyhow::anyhow!("the pdfs row just written is gone")));
            }
            Ok(Downloaded::Missing | Downloaded::Changed { .. }) => {
                if listed_now {
                    return Err(not_in_bucket());
                }
                relist(db)?;
                listed_now = true;
                obj = newest_object(db, id).map_err(internal)?;
            }
            Err(e) => {
                return Err(refuse(
                    502,
                    "bucket_error",
                    format!("downloading {}: {e:#}", o.name),
                ));
            }
        }
    }
    Err(not_in_bucket())
}

fn from_stored(
    root: &std::path::Path,
    id: &str,
    version: u32,
    t: &StoredText,
    source: &'static str,
) -> Result<TextResponse, Refused> {
    if t.status == "failed" {
        return Err(refuse(
            422,
            "extraction_failed",
            format!(
                "pdftotext could not extract {id} v{version}: {}",
                t.error.as_deref().unwrap_or("no error recorded")
            ),
        ));
    }
    let path = t
        .path
        .as_ref()
        .ok_or_else(|| internal(anyhow::anyhow!("texts row for {id} has no path")))?;
    let full = root.join(path);
    let bytes = std::fs::read(&full)
        .with_context(|| format!("reading {}", full.display()))
        .map_err(|e| {
            refuse(
                503,
                "text_missing",
                format!("{e:#}; is the mirror share mounted?"),
            )
        })?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(TextResponse {
        api_version: API_VERSION,
        id: id.to_string(),
        version,
        status: t.status.clone(),
        source,
        pages: pages(&text),
        bytes: bytes.len() as u64,
        extractor: t.extractor.clone(),
        extracted_at: t.extracted_at.clone(),
        link: format!("https://arxiv.org/abs/{id}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_split_at_form_feeds() {
        assert_eq!(pages("one\u{c}two\u{c}"), ["one", "two"]);
        assert_eq!(pages("one\u{c}two"), ["one", "two"]);
        assert_eq!(pages(""), [""]);
        assert_eq!(pages("a\u{c}\u{c}b\u{c}"), ["a", "", "b"]);
    }

    /// A panic that poisoned the fetch lock does not leave every later
    /// demand answered `503 busy`: this one gets past the lock to the
    /// marker check, which refuses it with `no_mirror`.
    #[test]
    fn a_poisoned_fetch_lock_is_still_taken() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("researcher.db");
        let db = Db::open(&db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO papers (id, datestamp, submitted, title, abstract, deleted, \
                 harvested_at) VALUES ('2612.00001', '2026-12-05', \
                 '2026-12-01T00:00:00Z', 'T', 'A', 0, 'x')",
                [],
            )
            .unwrap();
        let bucket = Bucket::new("http://127.0.0.1:9/o", "http://127.0.0.1:9/d/").unwrap();
        let root = dir.path().join("mirror");
        std::fs::create_dir(&root).unwrap();
        let cfg = FullText::new(db_path, Some(root), bucket);
        let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cfg.busy.lock().unwrap();
            panic!("poison the lock");
        }));
        assert!(poison.is_err());
        assert!(cfg.busy.is_poisoned());
        let resp = handle(&db, Some(&cfg), "2612.00001");
        let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(resp.status, 503);
        assert_eq!(body["error"]["code"], "no_mirror", "{body}");
    }
}
