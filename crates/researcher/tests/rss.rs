//! Integration and HTTP mock-server tests for RSS daily ingest + batched Atom
//! API enrichment, graceful Atom-down fallback, retry floor, non-destructive
//! upserts, harvests interaction, and CLI integration.

use chrono::{NaiveDate, TimeZone, Utc};
use researcher::db::Db;
use researcher::oai::{Metadata, Record, Version};
use researcher::plan::{DayState, day_state};
use researcher::rss_fetch::{RssFetchPlan, RssFetcher, run_rss_fetch};
use researcher::write::Target;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn fixture(dir: &str, name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
        .join(name);
    let raw = std::fs::read_to_string(&path).unwrap();
    let start = raw.find("<?xml").expect("fixture has XML body");
    raw[start..].to_string()
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "application/xml".into())],
            body: body.into(),
        }
    }

    fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/xml".into())],
            body: body.into(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

struct RecordedRequest {
    target: String,
    received_at: Instant,
}

struct MockServer {
    addr: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    _handle: std::thread::JoinHandle<()>,
}

impl MockServer {
    fn start<F>(expected: usize, handler: F) -> Self
    where
        F: Fn(&str, usize) -> MockResponse + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);
        let handle = std::thread::spawn(move || {
            for seq in 0..expected {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let target = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                reqs_clone.lock().unwrap().push(RecordedRequest {
                    target: target.clone(),
                    received_at: Instant::now(),
                });
                let resp = handler(&target, seq);
                let reason = match resp.status {
                    200 => "OK",
                    400 => "Bad Request",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let mut head = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    reason,
                    resp.body.len()
                );
                for (k, v) in resp.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(resp.body.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });
        Self {
            addr,
            requests,
            _handle: handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<(String, Instant)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.target.clone(), r.received_at))
            .collect()
    }
}

/// Extract individual `<entry>...</entry>` blocks keyed by unversioned arXiv id
/// from the captured Atom fixture, so the mock Atom server can answer arbitrary
/// `id_list` batches faithfully.
fn atom_entries_by_id() -> HashMap<String, String> {
    let body = fixture("atom", "atom_id_list_2026-12-17.txt");
    let mut map = HashMap::new();
    let mut rest = body.as_str();
    while let Some(start) = rest.find("<entry>") {
        let after = &rest[start..];
        let end = after.find("</entry>").unwrap() + "</entry>".len();
        let entry_xml = &after[..end];
        let parsed = researcher::atom::parse_feed(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">{entry_xml}</feed>"#
        ))
        .unwrap();
        map.insert(parsed.entries[0].id.clone(), entry_xml.to_string());
        rest = &after[end..];
    }
    map
}

fn build_atom_batch_response(target: &str, entries: &HashMap<String, String>) -> MockResponse {
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
    let id_list = url
        .query_pairs()
        .find(|(k, _)| k == "id_list")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    let mut matched = Vec::new();
    for id in id_list.split(',').filter(|s| !s.is_empty()) {
        if let Some(xml) = entries.get(id) {
            matched.push(xml.as_str());
        }
    }
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns="http://www.w3.org/2005/Atom">
  <updated>2026-12-17T16:00:00Z</updated>
  <opensearch:totalResults>{}</opensearch:totalResults>
  <opensearch:startIndex>0</opensearch:startIndex>
  <opensearch:itemsPerPage>{}</opensearch:itemsPerPage>
  {}
</feed>"#,
        matched.len(),
        matched.len(),
        matched.join("\n")
    );
    MockResponse::ok(xml)
}

#[test]
fn multi_set_rss_fetch_deduplicates_batches_atom_enrichment_with_pacing_and_stores_all_fields() {
    let cs_rss = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    // Second set (`stat`) overlaps with `2612.25151` and adds one old-style ID `cs/0701001`.
    let stat_rss = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:dc="http://purl.org/dc/elements/1.1/" version="2.0">
  <channel>
    <title>stat updates on arXiv.org</title>
    <lastBuildDate>Thu, 17 Dec 2026 05:36:38 +0000</lastBuildDate>
    <pubDate>Thu, 17 Dec 2026 00:00:00 -0500</pubDate>
    <item>
      <title>Deep Monkey Studio: An AI-Native Platform for Programmable 3D Worlds</title>
      <link>https://arxiv.org/abs/2612.25151</link>
      <description>arXiv:2612.25151v1 Announce Type: cross
Abstract: Duplicate cross-listed item.</description>
      <guid isPermaLink="false">oai:arXiv.org:2612.25151v1</guid>
      <category>cs.HC</category>
      <pubDate>Thu, 17 Dec 2026 00:00:00 -0500</pubDate>
      <arxiv:announce_type>cross</arxiv:announce_type>
      <dc:creator>Wenpeng Zhang</dc:creator>
    </item>
    <item>
      <title>On High Spatial Reuse Link Scheduling in STDMA Wireless Ad Hoc Networks</title>
      <link>https://arxiv.org/abs/cs/0701001</link>
      <description>arXiv:cs/0701001v1 Announce Type: new
Abstract: Old style paper in second set.</description>
      <guid isPermaLink="false">oai:arXiv.org:cs/0701001v1</guid>
      <category>cs.PF</category>
      <pubDate>Thu, 17 Dec 2026 00:00:00 -0500</pubDate>
      <arxiv:announce_type>new</arxiv:announce_type>
      <dc:rights>http://arxiv.org/licenses/nonexclusive-distrib/1.0/</dc:rights>
      <dc:creator>Ashutosh Deepak Gore</dc:creator>
    </item>
  </channel>
</rss>"#
        .to_string();

    let entries = atom_entries_by_id();
    // 2 RSS requests + 3 Atom batches (9 unique papers / batch_size 4 -> 4, 4, 1) = 5 requests.
    let server = MockServer::start(5, move |target, _| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss.clone())
        } else if target == "/rss/stat" {
            MockResponse::ok(stat_rss.clone())
        } else if target.starts_with("/api/query?") {
            build_atom_batch_response(target, &entries)
        } else {
            MockResponse::status(404, "not found")
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("multi.db");
    let mut db = Db::open(&db_path).unwrap();
    let delay = Duration::from_millis(80);
    let fetcher = RssFetcher::new(
        &format!("{}/rss", server.base_url()),
        &format!("{}/api/query", server.base_url()),
        delay,
    )
    .unwrap();
    let plan = RssFetchPlan {
        sets: vec!["cs".into(), "stat".into()],
        atom_batch_size: 4,
        accept_skipped: false,
        writes: Target::Direct,
    };
    let now = Utc.with_ymd_and_hms(2026, 12, 17, 16, 10, 0).unwrap();
    let report = run_rss_fetch(&mut db, &fetcher, &plan, now).unwrap();

    assert_eq!(report.rss_items, 10);
    assert_eq!(report.unique_papers, 9);
    assert_eq!(report.enriched, 9);
    assert_eq!(report.fallback, 0);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.atom_batches, 3);
    assert_eq!(report.atom_failed_batches, 0);
    assert!(report.failed_sets.is_empty());
    assert_eq!(db.paper_count().unwrap(), 9);

    // Verify batch sizes (4, 4, 1) and pacing (>= delay) between Atom requests.
    let reqs = server.requests();
    let atom_reqs: Vec<_> = reqs
        .iter()
        .filter(|(t, _)| t.starts_with("/api/query?"))
        .collect();
    assert_eq!(atom_reqs.len(), 3);
    let batch_counts: Vec<usize> = atom_reqs
        .iter()
        .map(|(t, _)| {
            let url = reqwest::Url::parse(&format!("http://localhost{t}")).unwrap();
            let ids = url
                .query_pairs()
                .find(|(k, _)| k == "id_list")
                .unwrap()
                .1
                .split(',')
                .count();
            let max_results: usize = url
                .query_pairs()
                .find(|(k, _)| k == "max_results")
                .unwrap()
                .1
                .parse()
                .unwrap();
            assert_eq!(ids, max_results);
            ids
        })
        .collect();
    assert_eq!(batch_counts, vec![4, 4, 1]);
    for pair in atom_reqs.windows(2) {
        let gap = pair[1].1.duration_since(pair[0].1);
        assert!(
            gap >= Duration::from_millis(70),
            "Atom batch pacing gap {gap:?} was shorter than delay {delay:?}"
        );
    }

    // Verify enriched fields + RSS license + cross-list datestamp + aliases in SQLite.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (authors, license, comments, primary): (String, Option<String>, Option<String>, String) = conn
        .query_row(
            "SELECT authors, license, comments, primary_category FROM papers WHERE id = '2409.05706'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(authors, "Zimo Hao, Khoa Lê, Chengcheng Ling");
    assert_eq!(
        license.as_deref(),
        Some("http://creativecommons.org/publicdomain/zero/1.0/")
    );
    assert!(
        comments
            .as_deref()
            .is_some_and(|c| c.contains("strong convergence")),
        "comments: {comments:?}"
    );
    assert_eq!(primary, "math.PR");
    let cats: Vec<String> = conn
        .prepare(
            "SELECT category FROM paper_categories WHERE paper_id = '2409.05706' ORDER BY category",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(cats, vec!["cs.NA", "math.AP", "math.NA", "math.PR"]);

    let (cross_ds, cross_sub, cross_lic, cross_comm): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT datestamp, submitted, license, comments FROM papers WHERE id = '2010.06356'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(cross_ds, "2026-12-17");
    assert_eq!(cross_sub.as_deref(), Some("2020-10-05T02:13:29Z"));
    assert_eq!(
        cross_lic.as_deref(),
        Some("http://creativecommons.org/licenses/by-nc-sa/4.0/")
    );
    assert_eq!(cross_comm, None);

    let (old_sub, old_primary, old_comm): (Option<String>, String, Option<String>) = conn
        .query_row(
            "SELECT submitted, primary_category, comments FROM papers WHERE id = 'cs/0701001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(old_sub.as_deref(), Some("2007-01-02T14:14:11Z"));
    assert_eq!(old_primary, "cs.PF");
    assert_eq!(
        old_comm.as_deref(),
        Some("10 pages (double column), 10 figures")
    );

    let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
    let cs_row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!(cs_row.records, 8);
    assert_eq!(cs_row.error, None);
    assert_eq!(
        cs_row.as_of,
        Some(Utc.with_ymd_and_hms(2026, 12, 17, 5, 36, 38).unwrap())
    );
    let stat_row = db.harvest_row("stat", day).unwrap().unwrap();
    assert_eq!(stat_row.records, 2);
    assert_eq!(stat_row.error, None);

    // Check cross-listed 2010.06356 got announce day datestamp 2026-12-17 while keeping 2020 submitted.
    let sub_counts = db
        .submissions_per_day(
            NaiveDate::from_ymd_opt(2020, 10, 1).unwrap(),
            NaiveDate::from_ymd_opt(2020, 10, 10).unwrap(),
            &["cs.SE".into()],
            true,
        )
        .unwrap();
    assert_eq!(
        sub_counts,
        vec![(
            NaiveDate::from_ymd_opt(2020, 10, 5).unwrap(),
            "cs.SE".into(),
            1
        )]
    );
}

#[test]
fn retry_waits_on_429_and_503_are_floored_at_delay_even_when_retry_after_is_zero() {
    let cs_rss = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    let entries = atom_entries_by_id();
    // 1 RSS + 3 Atom attempts (429 Retry-After: 0, 503 Retry-After: 0, 200 OK) = 4 requests.
    let server = MockServer::start(4, move |target, seq| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss.clone())
        } else if seq == 1 {
            MockResponse::status(429, "rate limited").with_header("Retry-After", "0")
        } else if seq == 2 {
            MockResponse::status(503, "busy").with_header("Retry-After", "0")
        } else {
            build_atom_batch_response(target, &entries)
        }
    });

    let mut db = Db::open_in_memory().unwrap();
    let delay = Duration::from_millis(120);
    let fetcher = RssFetcher::new(
        &format!("{}/rss", server.base_url()),
        &format!("{}/api/query", server.base_url()),
        delay,
    )
    .unwrap()
    .with_retry_base(Duration::from_millis(10))
    .with_max_retries(3);

    let plan = RssFetchPlan {
        sets: vec!["cs".into()],
        atom_batch_size: 50,
        accept_skipped: false,
        writes: Target::Direct,
    };
    let start = Instant::now();
    let report = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(report.enriched, 8);
    assert_eq!(report.fallback, 0);
    assert_eq!(report.atom_failed_batches, 0);
    assert!(
        elapsed >= Duration::from_millis(220),
        "two retries with Retry-After: 0 should floor at 2 * delay ({:?}), elapsed {elapsed:?}",
        delay * 2
    );
}

#[test]
fn atom_unreachable_falls_back_to_rss_metadata_and_stops_retrying_remaining_batches() {
    let cs_rss = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    // 1 RSS request + 2 Atom attempts for batch 1 (initial + 1 retry -> Exhausted),
    // and NO request for batch 2 because Unreachable short-circuits remaining batches.
    let server = MockServer::start(3, move |target, _| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss.clone())
        } else {
            MockResponse::status(503, "down")
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("fallback.db");
    let mut db = Db::open(&db_path).unwrap();

    // Pre-populate one existing OAI paper (`1407.0950`, replace v5 in RSS) with
    // richer metadata to prove Atom-down RSS fallback preserves it.
    let oai_submitted = Utc.with_ymd_and_hms(2014, 7, 3, 15, 29, 40).unwrap();
    db.upsert_records(
        &[Record {
            id: "1407.0950".into(),
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
            sets: vec!["cs:cs:DS".into()],
            metadata: Some(Metadata {
                title: "Old Title".into(),
                authors: "Carl Barton".into(),
                abstract_text: "Old".into(),
                categories: vec!["cs.DS".into()],
                comments: Some("Existing OAI comment".into()),
                license: Some("http://creativecommons.org/licenses/by/4.0/".into()),
                versions: vec![
                    Version {
                        label: "v1".into(),
                        date: oai_submitted,
                    },
                    Version {
                        label: "v4".into(),
                        date: Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap(),
                    },
                ],
            }),
        }],
        Utc::now(),
    )
    .unwrap();

    let fetcher = RssFetcher::new(
        &format!("{}/rss", server.base_url()),
        &format!("{}/api/query", server.base_url()),
        Duration::from_millis(5),
    )
    .unwrap()
    .with_retry_base(Duration::from_millis(5))
    .with_max_retries(1);

    let plan = RssFetchPlan {
        sets: vec!["cs".into()],
        atom_batch_size: 4,
        accept_skipped: false,
        writes: Target::Direct,
    };
    let report = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap();

    assert_eq!(report.unique_papers, 8);
    assert_eq!(report.enriched, 0);
    assert_eq!(report.fallback, 8);
    assert_eq!(report.atom_batches, 1);
    assert_eq!(report.atom_failed_batches, 1);
    assert!(report.failed_sets.is_empty());
    assert_eq!(db.paper_count().unwrap(), 8);

    // Inspect stored rows directly in SQLite.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    // New paper got fallback submitted (2026-12-17T05:00:00Z) and RSS license so daily judge runs.
    let (new_sub, new_lic): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT submitted, license FROM papers WHERE id = '2612.25151'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(new_sub.as_deref(), Some("2026-12-17T05:00:00Z"));
    assert_eq!(
        new_lic.as_deref(),
        Some("http://arxiv.org/licenses/nonexclusive-distrib/1.0/")
    );

    // Replace paper NOT previously in DB (`2409.05706`) has submitted = NULL (no fabricated date).
    let rep_cross_sub: Option<String> = conn
        .query_row(
            "SELECT submitted FROM papers WHERE id = '2409.05706'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rep_cross_sub, None);

    // Existing OAI paper (`1407.0950`) preserved its 2014 submitted, comment, and license,
    // while updating latest_version to v5.
    let (sub, ver, comm, lic): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT submitted, latest_version, comments, license FROM papers WHERE id = '1407.0950'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(sub.as_deref(), Some("2014-07-03T15:29:40Z"));
    assert_eq!(ver.as_deref(), Some("v5"));
    assert_eq!(comm.as_deref(), Some("Existing OAI comment"));
    assert_eq!(
        lic.as_deref(),
        Some("http://creativecommons.org/licenses/by/4.0/")
    );

    // Harvest row records incomplete with Atom fallback note.
    let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!(row.as_of, None);
    assert!(
        row.error
            .as_deref()
            .is_some_and(|e| e.contains("Atom enrichment unavailable")),
        "error: {:?}",
        row.error
    );
}

#[test]
fn rss_fetch_never_downgrades_an_existing_final_oai_harvest_row() {
    let cs_rss = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    let server = MockServer::start(2, move |target, _| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss.clone())
        } else {
            MockResponse::status(503, "down")
        }
    });

    let mut db = Db::open_in_memory().unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
    let final_as_of = Utc.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap();
    db.record_harvest("cs", day, 1462, 0, final_as_of, final_as_of)
        .unwrap();
    assert_eq!(
        day_state(db.harvest_row("cs", day).unwrap().as_ref(), 3),
        DayState::Final
    );

    let fetcher = RssFetcher::new(
        &format!("{}/rss", server.base_url()),
        &format!("{}/api/query", server.base_url()),
        Duration::from_millis(1),
    )
    .unwrap()
    .with_retry_base(Duration::from_millis(1))
    .with_max_retries(0);
    let plan = RssFetchPlan {
        sets: vec!["cs".into()],
        atom_batch_size: 50,
        accept_skipped: false,
        writes: Target::Direct,
    };
    run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap();

    let after = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!(after.as_of, Some(final_as_of));
    assert_eq!(after.error, None);
    assert_eq!(day_state(Some(&after), 3), DayState::Final);
}

#[test]
fn bad_rss_archive_400_surfaces_arxiv_error_message() {
    let bad_xml = fixture("rss", "rss_error_bad_archive_2026-12-17.txt");
    let server = MockServer::start(1, move |_, _| MockResponse::status(400, bad_xml.clone()));

    let mut db = Db::open_in_memory().unwrap();
    let fetcher = RssFetcher::new(
        &format!("{}/rss", server.base_url()),
        &format!("{}/api/query", server.base_url()),
        Duration::from_millis(1),
    )
    .unwrap();
    let plan = RssFetchPlan {
        sets: vec!["bogus_set_xyz".into()],
        atom_batch_size: 50,
        accept_skipped: false,
        writes: Target::Direct,
    };
    let report = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now()).unwrap();
    assert_eq!(report.failed_sets.len(), 1);
    assert!(
        report.failed_sets[0].contains("Bad archive 'bogus_set_xyz'"),
        "{:?}",
        report.failed_sets
    );
}

#[test]
fn cli_fetch_source_rss_ingests_papers_and_validates_flags() {
    let cs_rss = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    let entries = atom_entries_by_id();
    let server = MockServer::start(3, move |target, _| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss.clone())
        } else if target.starts_with("/api/query?") {
            build_atom_batch_response(target, &entries)
        } else {
            MockResponse::status(404, "not found")
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("cli.db");

    // 1. Happy path: `fetch --source rss` against mock RSS + Atom servers.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "fetch",
            "--source",
            "rss",
            "--rss-url",
            &format!("{}/rss", server.base_url()),
            "--atom-url",
            &format!("{}/api/query", server.base_url()),
            "--delay-secs",
            "0",
            "--atom-batch-size",
            "4",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ingested 8 unique papers (8 enriched via Atom, 0 from RSS fallback)"),
        "stdout: {stdout}"
    );
    assert_eq!(Db::open(&db_path).unwrap().paper_count().unwrap(), 8);

    // 2. Date `--from` with `--source rss` is rejected with guidance to use `--source oai`.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "fetch",
            "--source",
            "rss",
            "--from",
            "2026-12-01",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--source oai"), "stderr: {stderr}");

    // 3. `--delay-secs` below 3 against the live default Atom URL is refused.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "fetch",
            "--source",
            "rss",
            "--delay-secs",
            "1",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("at least 3"), "stderr: {stderr}");

    // 4. Atom unreachable on CLI: still exits 0 with warning on stderr and persists RSS items.
    let cs_rss2 = fixture("rss", "rss_cs_sample_2026-12-17.txt");
    let down_server = MockServer::start(5, move |target, _| {
        if target == "/rss/cs" {
            MockResponse::ok(cs_rss2.clone())
        } else {
            MockResponse::status(404, "atom unavailable")
        }
    });
    let db_path2 = dir.path().join("cli-fallback.db");
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_path2.to_str().unwrap(),
            "fetch",
            "--source",
            "rss",
            "--rss-url",
            &format!("{}/rss", down_server.base_url()),
            "--atom-url",
            &format!("{}/api/query", down_server.base_url()),
            "--delay-secs",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "Atom-down CLI fetch should succeed with fallback; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("0 enriched via Atom, 8 from RSS fallback"),
        "stdout: {stdout}"
    );
    assert!(
        stderr.contains("warning: Atom enrichment unavailable for 8 paper(s)"),
        "stderr: {stderr}"
    );
    assert_eq!(Db::open(&db_path2).unwrap().paper_count().unwrap(), 8);
}
