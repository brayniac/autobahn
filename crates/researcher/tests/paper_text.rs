//! `GET /api/v1/papers/<id>/text` of `serve`: mirror and extract one paper
//! on first demand from a fake bucket, then answer from `texts`.

use base64::Engine;
use md5::{Digest, Md5};
use researcher::db::Db;
use researcher::fulltext::FullText;
use researcher::mirror::Bucket;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A fake bucket: listings by prefix (`/o?prefix=`), objects by name
/// (`/d/<name>`). Returns its base URL and the request targets it saw.
fn bucket_server(
    lists: HashMap<String, String>,
    objects: HashMap<String, (Vec<u8>, i64)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
            }
            let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
            seen2.lock().unwrap().push(target.clone());
            let url = reqwest::Url::parse(&format!("http://x{target}")).unwrap();
            let (status, headers, body) = if url.path() == "/o" {
                let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
                let body = lists.get(&q["prefix"]).cloned().unwrap_or("{}".into());
                (200, String::new(), body.into_bytes())
            } else {
                let name = url.path().trim_start_matches("/d/");
                match objects.get(name) {
                    Some((b, g)) => (200, format!("x-goog-generation: {g}\r\n"), b.clone()),
                    None => (404, String::new(), b"<Error>NoSuchKey</Error>".to_vec()),
                }
            };
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    (format!("http://{addr}"), seen)
}

fn item(name: &str, body: &[u8], generation: i64) -> String {
    let md5: [u8; 16] = Md5::digest(body).into();
    format!(
        r#"{{"name":"{name}","size":"{}","md5Hash":"{}","generation":"{generation}"}}"#,
        body.len(),
        base64::engine::general_purpose::STANDARD.encode(md5)
    )
}

fn fixture_pdf() -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdftotext/two-pages.pdf"),
    )
    .unwrap()
}

/// A pdftotext that prints a version and fails on every PDF.
fn broken_pdftotext(dir: &Path) -> PathBuf {
    let path = dir.join("pdftotext-broken");
    std::fs::write(
        &path,
        "#!/bin/sh\nif [ \"$1\" = -v ]; then echo 'pdftotext version 0-test' >&2; exit 0; fi\n\
         echo \"Syntax Error: Couldn't find trailer dictionary\" >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn pdftotext_installed() -> bool {
    researcher::extract::extractor_version(Path::new("pdftotext")).is_ok()
}

struct Fixture {
    server: Server,
    seen: Arc<Mutex<Vec<String>>>,
    root: tempfile::TempDir,
    db_path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn get(&self, path: &str) -> (u16, Value) {
        let r = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap()
            .get(format!("http://{}{path}", self.server.addr()))
            .send()
            .unwrap();
        let status = r.status().as_u16();
        let body: Value = r.json().unwrap();
        assert_eq!(body["api_version"], 1, "{body}");
        (status, body)
    }

    fn bucket_requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

/// Papers:
/// - 2612.00001: listed in `gcs_objects` (v1 and v2), v2 in the bucket.
/// - 2612.00002: not listed; the bucket listing has v1.
/// - 2612.00003: not listed and not in the bucket.
/// - 2612.00004: listed; the bucket has a truncated PDF.
/// - 2612.00005: listed, but the bucket answers 404.
/// - 2612.00006: listed at 60 MB, over the on-demand cap.
/// - 2612.00009: deleted.
fn setup(pdftotext: Option<PathBuf>, read_only: bool, marker: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    if marker {
        std::fs::write(root.path().join(".researcher-mirror"), "").unwrap();
    }
    let db_path = dir.path().join("r.db");
    drop(Db::open(&db_path).unwrap());
    let c = Connection::open(&db_path).unwrap();
    for id in [
        "2612.00001",
        "2612.00002",
        "2612.00003",
        "2612.00004",
        "2612.00005",
        "2612.00006",
        "2612.00009",
    ] {
        c.execute(
            "INSERT INTO papers (id, datestamp, submitted, title, abstract, deleted, harvested_at)
             VALUES (?1, '2026-12-05', '2026-12-01T00:00:00Z', 'T', 'A', ?2, 'x')",
            params![id, id == "2612.00009"],
        )
        .unwrap();
    }
    let pdf = fixture_pdf();
    let truncated = pdf[..pdf.len() / 2].to_vec();
    let name = |id: &str, v: u32| format!("arxiv/arxiv/pdf/2612/{id}v{v}.pdf");
    let list = |id: &str, v: u32, size: u64, body: &[u8], generation: i64| {
        c.execute(
            "INSERT INTO gcs_objects (paper_id, version, name, size, md5, generation, listed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'x')",
            params![
                id,
                v,
                name(id, v),
                size as i64,
                Md5::digest(body).to_vec(),
                generation
            ],
        )
        .unwrap();
    };
    list("2612.00001", 1, 3, b"old", 1);
    list("2612.00001", 2, pdf.len() as u64, &pdf, 7);
    list("2612.00004", 1, truncated.len() as u64, &truncated, 3);
    list("2612.00005", 1, pdf.len() as u64, &pdf, 4);
    list("2612.00006", 1, 60_000_000, b"", 5);
    let mut lists = HashMap::new();
    lists.insert(
        "arxiv/arxiv/pdf/2612/2612.00002v".to_string(),
        format!(r#"{{"items":[{}]}}"#, item(&name("2612.00002", 1), &pdf, 9)),
    );
    let mut objects = HashMap::new();
    objects.insert(name("2612.00001", 2), (pdf.clone(), 7));
    objects.insert(name("2612.00002", 1), (pdf.clone(), 9));
    objects.insert(name("2612.00004", 1), (truncated, 3));
    let (base, seen) = bucket_server(lists, objects);
    let bucket = Bucket::new(&format!("{base}/o"), &format!("{base}/d/"))
        .unwrap()
        .with_max_retries(1)
        .with_retry_base(Duration::from_millis(1));
    let mut text = FullText::new(db_path.clone(), Some(root.path().to_path_buf()), bucket);
    if let Some(p) = pdftotext {
        text.pdftotext = p;
    }
    text.read_only = read_only;
    let portal = Portal {
        profiles: dir.path().join("profiles"),
        model: None,
        post_from: None,
        autobahn_url: None,
    };
    let server = Server::start_full(&db_path, "127.0.0.1:0", Some(portal), Some(text)).unwrap();
    Fixture {
        server,
        seen,
        root,
        db_path,
        _dir: dir,
    }
}

#[test]
fn first_demand_mirrors_and_extracts_then_texts_serves() {
    if !pdftotext_installed() {
        eprintln!("pdftotext not installed; skipping");
        return;
    }
    let f = setup(None, false, true);
    let (status, body) = f.get("/api/v1/papers/2612.00001/text");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], "2612.00001");
    assert_eq!(body["version"], 2, "the newest listed version");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["source"], "extracted");
    assert_eq!(body["link"], "https://arxiv.org/abs/2612.00001");
    let pages = body["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 2, "{body}");
    assert!(
        body["extractor"]
            .as_str()
            .unwrap()
            .starts_with("pdftotext version")
    );
    assert!(
        f.root
            .path()
            .join("arxiv/pdf/2612/2612.00001v2.pdf")
            .is_file()
    );
    assert!(
        f.root
            .path()
            .join("text/arxiv/pdf/2612/2612.00001v2.pdf.txt")
            .is_file()
    );
    let db = Connection::open(&f.db_path).unwrap();
    let (status, version, generation): (String, u32, i64) = db
        .query_row(
            "SELECT status, version, generation FROM texts WHERE paper_id = '2612.00001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), version, generation), ("ok", 2, 7));
    let pdfs: i64 = db
        .query_row("SELECT count(*) FROM pdfs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pdfs, 1, "one consulted paper, nothing else mirrored");

    // The second demand comes from `texts`, with no bucket request.
    let before = f.bucket_requests();
    let (status, again) = f.get("/api/v1/papers/2612.00001/text");
    assert_eq!(status, 200);
    assert_eq!(again["source"], "stored");
    assert_eq!(again["pages"], body["pages"]);
    assert_eq!(f.bucket_requests(), before);

    // Not in gcs_objects: the paper's versions are listed first.
    let (status, body) = f.get("/api/v1/papers/2612.00002/text");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["version"], 1);
    assert!(
        f.seen
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("prefix=arxiv%2Farxiv%2Fpdf%2F2612%2F2612.00002v")),
        "{:?}",
        f.seen.lock().unwrap()
    );
}

#[test]
fn missing_objects_and_unknown_papers_are_404() {
    let dir = tempfile::tempdir().unwrap();
    let f = setup(Some(broken_pdftotext(dir.path())), false, true);
    for (id, code) in [
        ("2612.00003", "not_in_bucket"),
        ("2612.00005", "not_in_bucket"),
        ("2612.99999", "not_found"),
        ("2612.00009", "not_found"),
    ] {
        let (status, body) = f.get(&format!("/api/v1/papers/{id}/text"));
        assert_eq!(status, 404, "{id}: {body}");
        assert_eq!(body["error"]["code"], code, "{id}: {body}");
    }
    let (status, body) = f.get("/api/v1/papers/2612.00006/text");
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["error"]["code"], "too_large");
    let (status, body) = f.get("/api/v1/papers/not-an-id/text");
    assert_eq!(status, 400, "{body}");
    let (status, body) = f.get("/api/v1/papers/2612.00001/text?full=1");
    assert_eq!(status, 400, "{body}");
    let db = Connection::open(&f.db_path).unwrap();
    let rows: i64 = db
        .query_row("SELECT count(*) FROM pdfs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn a_failed_extraction_is_422_with_stderr_and_is_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let f = setup(Some(broken_pdftotext(dir.path())), false, true);
    let (status, body) = f.get("/api/v1/papers/2612.00004/text");
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["error"]["code"], "extraction_failed");
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(msg.contains("Couldn't find trailer dictionary"), "{msg}");
    let db = Connection::open(&f.db_path).unwrap();
    let (status, error): (String, String) = db
        .query_row(
            "SELECT status, error FROM texts WHERE paper_id = '2612.00004'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "failed");
    assert!(error.contains("trailer"), "{error}");
    let before = f.bucket_requests();
    let (status, again) = f.get("/api/v1/papers/2612.00004/text");
    assert_eq!(status, 422);
    assert_eq!(again["error"]["code"], "extraction_failed");
    assert_eq!(f.bucket_requests(), before, "answered from texts");
}

#[test]
fn without_a_marker_or_in_read_only_mode_nothing_is_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let f = setup(Some(broken_pdftotext(dir.path())), false, false);
    let (status, body) = f.get("/api/v1/papers/2612.00001/text");
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "no_mirror");
    assert_eq!(f.bucket_requests(), 0);

    let f = setup(Some(broken_pdftotext(dir.path())), true, true);
    let (status, body) = f.get("/api/v1/papers/2612.00001/text");
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "read_only");
    assert_eq!(f.bucket_requests(), 0);
}

#[test]
fn serve_without_a_text_setup_answers_503() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("r.db");
    drop(Db::open(&db_path).unwrap());
    Connection::open(&db_path)
        .unwrap()
        .execute(
            "INSERT INTO papers (id, datestamp, harvested_at) VALUES ('2612.00001', 'd', 'x')",
            [],
        )
        .unwrap();
    let portal = Portal {
        profiles: dir.path().join("profiles"),
        model: None,
        post_from: None,
        autobahn_url: None,
    };
    let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
    let r = reqwest::blocking::get(format!(
        "http://{}/api/v1/papers/2612.00001/text",
        server.addr()
    ))
    .unwrap();
    assert_eq!(r.status().as_u16(), 503);
    let body: Value = r.json().unwrap();
    assert_eq!(body["error"]["code"], "no_mirror");
}
