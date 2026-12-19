//! Integration and HTTP mock-server tests for Atom API date-window backfill,
//! automatic OAI-PMH `Unreachable` -> Atom fallback, pagination & window
//! splitting, empty-day handling, `Retry-After: 0` / past-date delay floors in
//! both `Harvester` and `AtomHarvester`, non-destructive upserts, `harvests`
//! state, and CLI flags.

use chrono::{NaiveDate, TimeZone, Utc};
use researcher::atom_fetch::{
    AtomFetchPlan, AtomHarvester, run_atom_fetch, run_fetch_with_atom_fallback,
};
use researcher::db::Db;
use researcher::harvest::{FetchPlan, Harvester};
use researcher::oai::{Metadata, Record, Version};
use researcher::plan::{DayState, day_state};
use researcher::write::Target;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn atom_fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/atom")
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

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn targets(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.target.clone())
            .collect()
    }

    fn times(&self) -> Vec<Instant> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.received_at)
            .collect()
    }
}

struct TestEntry<'a> {
    id: &'a str,
    published: &'a str,
    updated: &'a str,
    title: &'a str,
    cat: &'a str,
    comment: Option<&'a str>,
}

fn synthetic_atom_feed(
    updated: &str,
    total_results: u64,
    start_index: u64,
    items_per_page: u64,
    entries: &[TestEntry<'_>],
) -> String {
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
  <updated>{updated}</updated>
  <opensearch:totalResults>{total_results}</opensearch:totalResults>
  <opensearch:startIndex>{start_index}</opensearch:startIndex>
  <opensearch:itemsPerPage>{items_per_page}</opensearch:itemsPerPage>
"#
    );
    for e in entries {
        xml.push_str(&format!(
            r#"  <entry>
    <id>http://arxiv.org/abs/{id}v1</id>
    <published>{published}</published>
    <updated>{entry_updated}</updated>
    <title>{title}</title>
    <summary>Abstract for {id}</summary>
    <author><name>Author {id}</name></author>
    <arxiv:primary_category term="{cat}"/>
    <category term="{cat}"/>
"#,
            id = e.id,
            published = e.published,
            entry_updated = e.updated,
            title = e.title,
            cat = e.cat,
        ));
        if let Some(c) = e.comment {
            xml.push_str(&format!("    <arxiv:comment>{c}</arxiv:comment>\n"));
        }
        xml.push_str("  </entry>\n");
    }
    xml.push_str("</feed>\n");
    xml
}

fn oai_list_sets_single() -> String {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
  <responseDate>2026-12-17T16:00:00Z</responseDate>
  <ListSets>
    <set><setSpec>cs</setSpec><setName>Computer Science</setName></set>
  </ListSets>
</OAI-PMH>"#
        .to_string()
}

fn oai_one_record_page(
    id: &str,
    datestamp: &str,
    submitted_rfc2822: &str,
    license: &str,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
  <responseDate>2026-12-17T16:00:00Z</responseDate>
  <ListRecords>
    <record>
      <header>
        <identifier>oai:arXiv.org:{id}</identifier>
        <datestamp>{datestamp}</datestamp>
        <setSpec>cs</setSpec>
      </header>
      <metadata>
        <arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/">
          <id>{id}</id>
          <submitter>Author</submitter>
          <version version="v1"><date>{submitted_rfc2822}</date></version>
          <title>OAI Paper {id}</title>
          <authors>OAI Author</authors>
          <categories>cs.DC</categories>
          <comments>OAI comments</comments>
          <license>{license}</license>
          <abstract>OAI abstract</abstract>
        </arXivRaw>
      </metadata>
    </record>
  </ListRecords>
</OAI-PMH>"#
    )
}

fn oai_no_records_match(response_date: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/">
  <responseDate>{response_date}</responseDate>
  <error code="noRecordsMatch">No records match</error>
</OAI-PMH>"#
    )
}

#[test]
fn oai_list_sets_503_outage_falls_back_to_atom_and_marks_final_vs_unrefreshed() {
    let oai_srv = MockServer::start(2, |_, _| {
        MockResponse::status(503, "overloaded").with_header("Retry-After", "0")
    });
    let atom_srv = MockServer::start(3, |target, _| {
        if target.contains("202612160000") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                1,
                0,
                500,
                &[TestEntry {
                    id: "2612.16001",
                    published: "2026-12-16T08:00:00Z",
                    updated: "2026-12-16T08:00:00Z",
                    title: "Recent Day Paper",
                    cat: "cs.DC",
                    comment: Some("8 pages"),
                }],
            ))
        } else if target.contains("202612100000") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                1,
                0,
                500,
                &[TestEntry {
                    id: "2612.10001",
                    published: "2026-12-10T09:30:00Z",
                    updated: "2026-12-10T09:30:00Z",
                    title: "Older Day Paper",
                    cat: "cs.OS",
                    comment: None,
                }],
            ))
        } else {
            panic!("unexpected Atom target: {target}");
        }
    });

    let mut db = Db::open_in_memory().unwrap();
    let oai = Harvester::new(&oai_srv.url("/oai"), Duration::ZERO)
        .unwrap()
        .with_max_retries(1)
        .with_retry_base(Duration::ZERO);
    let atom = AtomHarvester::new(&atom_srv.url("/api/query"), Duration::ZERO)
        .unwrap()
        .with_max_retries(1)
        .with_retry_base(Duration::ZERO);

    let dec10 = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let dec16 = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

    // Pre-seed Dec 9 and Dec 11..=15 as Final so only Dec 16 and Dec 10 need
    // harvesting (and incremental `from = None` with 7-day lookback to Dec 9
    // sees Dec 9..=15 all Final).
    let final_as_of = Utc.with_ymd_and_hms(2026, 12, 17, 16, 0, 0).unwrap();
    for d in [9, 11, 12, 13, 14, 15] {
        let day = NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let as_of = if d <= 14 {
            final_as_of
        } else {
            Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).unwrap()
        };
        db.record_harvest("cs", day, 0, 0, as_of, final_as_of)
            .unwrap();
    }

    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(dec10),
        until: dec16,
        refresh_days: 3,
        accept_skipped: false,
        writes: Target::Direct,
    };

    let combined = run_fetch_with_atom_fallback(&mut db, &oai, Some(&atom), &plan, today).unwrap();
    assert!(combined.oai.aborted.is_some());
    let atom_report = combined.atom.as_ref().expect("Atom fallback ran");
    assert_eq!(atom_report.days_attempted, 2);
    assert_eq!(atom_report.records, 2);
    assert!(combined.effective_aborted().is_none());
    assert!(combined.effective_incomplete().is_empty());

    // Older day (Dec 10) is Final; recent day (Dec 16) stays Unrefreshed.
    let r10 = db.harvest_row("cs", dec10).unwrap().unwrap();
    assert_eq!(day_state(Some(&r10), 3), DayState::Final);
    assert_eq!(r10.records, 1);
    assert_eq!(r10.error, None);

    let r16 = db.harvest_row("cs", dec16).unwrap().unwrap();
    assert_eq!(day_state(Some(&r16), 3), DayState::Unrefreshed);
    assert_eq!(r16.records, 1);
    assert_eq!(r16.error, None);

    assert_eq!(db.paper_count().unwrap(), 2);

    // Subsequent incremental Atom run (from = None) skips Final Dec 10 and
    // only refreshes Unrefreshed Dec 16 (1 request total).
    let inc = run_atom_fetch(
        &mut db,
        &atom,
        &AtomFetchPlan {
            sets: vec!["cs".into()],
            from: None,
            until: dec16,
            refresh_days: 3,
            accept_skipped: false,
            skip_days: BTreeSet::new(),
            writes: Target::Direct,
        },
        today,
    )
    .unwrap();
    assert_eq!(inc.days_attempted, 1);
    let targets = atom_srv.targets();
    assert_eq!(targets.len(), 3);
    assert!(targets[2].contains("202612160000"), "{}", targets[2]);
}

#[test]
fn oai_mid_run_429_outage_skips_completed_oai_days_and_falls_back_for_remaining_only() {
    // OAI-PMH returns ListSets + Dec 16 cleanly, then 429 on Dec 15 (2 attempts).
    let oai_srv = MockServer::start(4, |target, _| {
        if target.contains("verb=ListSets") {
            MockResponse::ok(oai_list_sets_single())
        } else if target.contains("from=2026-12-16") {
            MockResponse::ok(oai_one_record_page(
                "2612.16001",
                "2026-12-16",
                "Wed, 16 Dec 2026 04:00:00 GMT",
                "http://creativecommons.org/licenses/by/4.0/",
            ))
        } else {
            MockResponse::status(429, "rate limited").with_header("Retry-After", "0")
        }
    });

    // Atom should receive ONLY Dec 15 and Dec 14 — never Dec 16!
    let atom_srv = MockServer::start(2, |target, _| {
        assert!(
            !target.contains("20261216"),
            "Atom must not re-fetch Dec 16 completed by OAI-PMH: {target}"
        );
        if target.contains("202612150000") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                1,
                0,
                500,
                &[TestEntry {
                    id: "2612.15001",
                    published: "2026-12-15T10:00:00Z",
                    updated: "2026-12-15T10:00:00Z",
                    title: "Atom Dec 15",
                    cat: "cs.LG",
                    comment: None,
                }],
            ))
        } else if target.contains("202612140000") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                1,
                0,
                500,
                &[TestEntry {
                    id: "2612.14001",
                    published: "2026-12-14T10:00:00Z",
                    updated: "2026-12-14T10:00:00Z",
                    title: "Atom Dec 14",
                    cat: "cs.AI",
                    comment: None,
                }],
            ))
        } else {
            panic!("unexpected Atom target: {target}");
        }
    });

    let mut db = Db::open_in_memory().unwrap();
    let oai = Harvester::new(&oai_srv.url("/oai"), Duration::ZERO)
        .unwrap()
        .with_max_retries(1)
        .with_retry_base(Duration::ZERO);
    let atom = AtomHarvester::new(&atom_srv.url("/api/query"), Duration::ZERO)
        .unwrap()
        .with_max_retries(1)
        .with_retry_base(Duration::ZERO);

    let dec14 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let dec15 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let dec16 = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

    let plan = FetchPlan {
        sets: vec!["cs".into()],
        from: Some(dec14),
        until: dec16,
        refresh_days: 3,
        accept_skipped: false,
        writes: Target::Direct,
    };

    let combined = run_fetch_with_atom_fallback(&mut db, &oai, Some(&atom), &plan, today).unwrap();
    assert_eq!(combined.oai.completed, vec![("cs".to_string(), dec16)]);
    assert!(combined.oai.aborted.is_some());
    let atom_report = combined.atom.as_ref().unwrap();
    assert_eq!(atom_report.days_attempted, 2);
    assert_eq!(atom_report.records, 2);
    assert!(combined.effective_aborted().is_none());
    assert!(combined.effective_incomplete().is_empty());

    assert_eq!(atom_srv.targets().len(), 2);
    assert_eq!(db.paper_count().unwrap(), 3);
    assert_eq!(
        day_state(db.harvest_row("cs", dec14).unwrap().as_ref(), 3),
        DayState::Final
    );
    assert_eq!(
        day_state(db.harvest_row("cs", dec15).unwrap().as_ref(), 3),
        DayState::Unrefreshed
    );
    assert_eq!(
        day_state(db.harvest_row("cs", dec16).unwrap().as_ref(), 3),
        DayState::Unrefreshed
    );
}

#[test]
fn atom_pagination_walks_captured_pages_with_pacing() {
    let page1 = atom_fixture("atom_search_cs_2026-12-15_page1_2026-12-17.txt").replace(
        "<opensearch:totalResults>885</opensearch:totalResults>",
        "<opensearch:totalResults>10</opensearch:totalResults>",
    );
    let page2 = atom_fixture("atom_search_cs_2026-12-15_page2_2026-12-17.txt").replace(
        "<opensearch:totalResults>885</opensearch:totalResults>",
        "<opensearch:totalResults>10</opensearch:totalResults>",
    );

    let srv = MockServer::start(2, move |target, _| {
        if target.contains("start=0&") {
            MockResponse::ok(page1.clone())
        } else if target.contains("start=5&") {
            MockResponse::ok(page2.clone())
        } else {
            panic!("unexpected pagination target: {target}");
        }
    });

    let delay = Duration::from_millis(80);
    let mut db = Db::open_in_memory().unwrap();
    let harvester = AtomHarvester::new(&srv.url("/api/query"), delay)
        .unwrap()
        .with_page_size(5);
    let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let res = harvester.harvest_day(&mut db, "cs", day, false).unwrap();

    assert!(res.complete);
    assert_eq!(res.pages, 2);
    assert_eq!(res.records, 10);
    assert_eq!(res.skipped, 0);
    assert_eq!(db.paper_count().unwrap(), 10);

    let times = srv.times();
    assert_eq!(times.len(), 2);
    let gap = times[1].duration_since(times[0]);
    assert!(
        gap >= Duration::from_millis(65),
        "expected paced gap >= 65ms between Atom pages, got {gap:?}"
    );
}

#[test]
fn atom_splits_day_into_subwindows_when_total_results_exceeds_limit() {
    let srv = MockServer::start(3, |target, _| {
        if target.contains("202612150000+TO+202612152359") {
            // Full day exceeds limit=4 -> triggers split into [00:00..11:59] and [12:00..23:59].
            MockResponse::ok(synthetic_atom_feed("2026-12-17T16:00:00Z", 10, 0, 5, &[]))
        } else if target.contains("202612150000+TO+202612151159") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                2,
                0,
                5,
                &[
                    TestEntry {
                        id: "2612.00001",
                        published: "2026-12-15T01:00:00Z",
                        updated: "2026-12-15T01:00:00Z",
                        title: "Morning 1",
                        cat: "cs.DC",
                        comment: None,
                    },
                    TestEntry {
                        id: "2612.00002",
                        published: "2026-12-15T06:00:00Z",
                        updated: "2026-12-15T06:00:00Z",
                        title: "Morning 2",
                        cat: "cs.DC",
                        comment: None,
                    },
                ],
            ))
        } else if target.contains("202612151200+TO+202612152359") {
            MockResponse::ok(synthetic_atom_feed(
                "2026-12-17T16:00:00Z",
                2,
                0,
                5,
                &[
                    TestEntry {
                        id: "2612.00003",
                        published: "2026-12-15T14:00:00Z",
                        updated: "2026-12-15T14:00:00Z",
                        title: "Afternoon 1",
                        cat: "cs.OS",
                        comment: None,
                    },
                    TestEntry {
                        id: "2612.00004",
                        published: "2026-12-15T20:00:00Z",
                        updated: "2026-12-15T20:00:00Z",
                        title: "Afternoon 2",
                        cat: "cs.OS",
                        comment: None,
                    },
                ],
            ))
        } else {
            panic!("unexpected split target: {target}");
        }
    });

    let mut db = Db::open_in_memory().unwrap();
    let harvester = AtomHarvester::new(&srv.url("/api/query"), Duration::ZERO)
        .unwrap()
        .with_page_size(5)
        .with_max_window_results(4);
    let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let res = harvester.harvest_day(&mut db, "cs", day, false).unwrap();

    assert!(res.complete);
    assert_eq!(res.pages, 3);
    assert_eq!(res.records, 4);
    assert_eq!(db.paper_count().unwrap(), 4);
}

#[test]
fn atom_empty_day_completes_cleanly_and_is_skipped_on_next_run() {
    let empty_body = atom_fixture("atom_search_empty_2026-12-17.txt");
    let srv = MockServer::start(1, move |_, _| MockResponse::ok(empty_body.clone()));

    let mut db = Db::open_in_memory().unwrap();
    let harvester = AtomHarvester::new(&srv.url("/api/query"), Duration::ZERO).unwrap();
    let dec13 = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

    let r1 = run_atom_fetch(
        &mut db,
        &harvester,
        &AtomFetchPlan {
            sets: vec!["cs:cs:GL".into()],
            from: Some(dec13),
            until: dec13,
            refresh_days: 3,
            accept_skipped: false,
            skip_days: BTreeSet::new(),
            writes: Target::Direct,
        },
        today,
    )
    .unwrap();
    assert_eq!(r1.days_attempted, 1);
    assert_eq!(r1.records, 0);
    assert!(r1.incomplete.is_empty());

    let row = db.harvest_row("cs:cs:GL", dec13).unwrap().unwrap();
    assert_eq!(day_state(Some(&row), 3), DayState::Final);
    assert_eq!(row.records, 0);
    assert_eq!(row.error, None);

    // Second run must skip Dec 13 (0 requests sent).
    let r2 = run_atom_fetch(
        &mut db,
        &harvester,
        &AtomFetchPlan {
            sets: vec!["cs:cs:GL".into()],
            from: Some(dec13),
            until: dec13,
            refresh_days: 3,
            accept_skipped: false,
            skip_days: BTreeSet::new(),
            writes: Target::Direct,
        },
        today,
    )
    .unwrap();
    assert_eq!(r2.days_attempted, 0);
    assert_eq!(srv.targets().len(), 1);
}

#[test]
fn atom_zero_entries_before_total_results_marks_day_incomplete() {
    let truncated = atom_fixture("atom_search_past_end_2026-12-17.txt");
    let srv = MockServer::start(1, move |_, _| MockResponse::ok(truncated.clone()));

    let mut db = Db::open_in_memory().unwrap();
    let harvester = AtomHarvester::new(&srv.url("/api/query"), Duration::ZERO).unwrap();
    let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();

    let err = harvester
        .harvest_day(&mut db, "cs.DC", day, false)
        .unwrap_err();
    assert!(format!("{err:#}").contains("returned 0 entries"), "{err:#}");
    let row = db.harvest_row("cs.DC", day).unwrap().unwrap();
    assert_eq!(day_state(Some(&row), 3), DayState::Incomplete);
}

#[test]
fn oai_retry_after_zero_and_past_http_date_are_floored_at_delay() {
    let fresh_now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let srv = MockServer::start(3, move |_, seq| match seq {
        0 => MockResponse::status(503, "busy").with_header("Retry-After", "0"),
        1 => MockResponse::status(429, "slow down")
            .with_header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT"),
        _ => MockResponse::ok(oai_no_records_match(&fresh_now)),
    });

    let delay = Duration::from_millis(80);
    let mut db = Db::open_in_memory().unwrap();
    let harvester = Harvester::new(&srv.url("/oai"), delay)
        .unwrap()
        .with_retry_base(Duration::from_millis(5))
        .with_max_retries(3);

    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let res = harvester.harvest_day(&mut db, "cs", day, false).unwrap();
    assert!(res.complete);

    let times = srv.times();
    assert_eq!(times.len(), 3);
    let gap1 = times[1].duration_since(times[0]);
    let gap2 = times[2].duration_since(times[1]);
    assert!(
        gap1 >= Duration::from_millis(65),
        "Retry-After: 0 was not floored at delay: gap1={gap1:?}"
    );
    assert!(
        gap2 >= Duration::from_millis(65),
        "past HTTP-date Retry-After was not floored at delay: gap2={gap2:?}"
    );
}

#[test]
fn atom_retry_after_zero_and_past_http_date_are_floored_at_delay() {
    let empty_body = atom_fixture("atom_search_empty_2026-12-17.txt");
    let srv = MockServer::start(3, move |_, seq| match seq {
        0 => MockResponse::status(503, "busy").with_header("Retry-After", "0"),
        1 => MockResponse::status(429, "slow down")
            .with_header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT"),
        _ => MockResponse::ok(empty_body.clone()),
    });

    let delay = Duration::from_millis(80);
    let mut db = Db::open_in_memory().unwrap();
    let harvester = AtomHarvester::new(&srv.url("/api/query"), delay)
        .unwrap()
        .with_retry_base(Duration::from_millis(5))
        .with_max_retries(3);

    let day = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
    let res = harvester.harvest_day(&mut db, "cs.GL", day, false).unwrap();
    assert!(res.complete);

    let times = srv.times();
    assert_eq!(times.len(), 3);
    let gap1 = times[1].duration_since(times[0]);
    let gap2 = times[2].duration_since(times[1]);
    assert!(
        gap1 >= Duration::from_millis(65),
        "Atom Retry-After: 0 was not floored at delay: gap1={gap1:?}"
    );
    assert!(
        gap2 >= Duration::from_millis(65),
        "Atom past HTTP-date Retry-After was not floored at delay: gap2={gap2:?}"
    );
}

#[test]
fn atom_backfill_preserves_existing_oai_license_submitted_and_comments() {
    let srv = MockServer::start(1, |_, _| {
        // Same paper without <arxiv:comment> and without license (Atom never has license).
        MockResponse::ok(synthetic_atom_feed(
            "2026-12-17T16:00:00Z",
            1,
            0,
            500,
            &[TestEntry {
                id: "2612.23471",
                published: "2026-12-15T00:01:16Z",
                updated: "2026-12-15T00:01:16Z",
                title: "Refreshed Title From Atom",
                cat: "cs.CL",
                comment: None,
            }],
        ))
    });

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("papers.db");
    let mut db = Db::open(&db_path).unwrap();
    let dec15 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let submitted = Utc.with_ymd_and_hms(2026, 12, 15, 0, 1, 16).unwrap();

    db.upsert_records(
        &[Record {
            id: "2612.23471".into(),
            datestamp: dec15,
            sets: vec!["cs".into()],
            metadata: Some(Metadata {
                title: "Original OAI Title".into(),
                authors: "OAI Author".into(),
                categories: vec!["cs.CL".into()],
                abstract_text: "Original abstract".into(),
                comments: Some("14 pages, 6 figures".into()),
                license: Some("http://creativecommons.org/licenses/by/4.0/".into()),
                versions: vec![Version {
                    label: "v1".into(),
                    date: submitted,
                }],
            }),
        }],
        Utc::now(),
    )
    .unwrap();

    let harvester = AtomHarvester::new(&srv.url("/api/query"), Duration::ZERO).unwrap();
    let res = harvester.harvest_day(&mut db, "cs", dec15, false).unwrap();
    assert!(res.complete);

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (title, license, comments, stored_submitted): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT title, license, comments, submitted FROM papers WHERE id = '2612.23471'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(title, "Refreshed Title From Atom");
    assert_eq!(
        license.as_deref(),
        Some("http://creativecommons.org/licenses/by/4.0/")
    );
    assert_eq!(comments.as_deref(), Some("14 pages, 6 figures"));
    assert_eq!(stored_submitted.as_deref(), Some("2026-12-15T00:01:16Z"));
}

#[test]
fn cli_fetch_auto_fallback_no_fallback_and_source_atom_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let db_auto = dir.path().join("auto.db");
    let db_nofb = dir.path().join("nofb.db");
    let db_oai = dir.path().join("oai.db");
    let db_atom = dir.path().join("atom.db");

    // Refused (404) triggers immediate Unreachable without burning 5x10s backoff!
    let oai_down = MockServer::start(3, |_, _| MockResponse::status(404, "down"));
    let atom_ok = MockServer::start(2, |_, _| {
        MockResponse::ok(synthetic_atom_feed(
            "2026-12-17T16:00:00Z",
            1,
            0,
            500,
            &[TestEntry {
                id: "2612.15999",
                published: "2026-12-15T12:00:00Z",
                updated: "2026-12-15T12:00:00Z",
                title: "CLI Fallback Paper",
                cat: "cs.DC",
                comment: Some("5 pages"),
            }],
        ))
    });

    // 1. Default `fetch --from ... --until ...` falls back to Atom automatically on Unreachable.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_auto.to_str().unwrap(),
            "fetch",
            "--from",
            "2026-12-15",
            "--until",
            "2026-12-15",
            "--delay-secs",
            "0",
            "--base-url",
            &oai_down.url("/oai"),
            "--atom-url",
            &atom_ok.url("/api/query"),
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "default fetch fallback failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Atom fallback: 1 records / 1 set-day(s)"),
        "{stdout}"
    );
    assert!(stderr.contains("fell back to Atom API"), "{stderr}");

    let db = Db::open(&db_auto).unwrap();
    assert_eq!(db.paper_count().unwrap(), 1);
    let row = db
        .harvest_row("cs", NaiveDate::from_ymd_opt(2026, 12, 15).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(row.records, 1);
    assert_eq!(row.error, None);

    // 2. `--no-fallback` disables fallback and exits non-zero without touching Atom.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_nofb.to_str().unwrap(),
            "fetch",
            "--from",
            "2026-12-15",
            "--until",
            "2026-12-15",
            "--delay-secs",
            "0",
            "--no-fallback",
            "--base-url",
            &oai_down.url("/oai"),
            "--atom-url",
            &atom_ok.url("/api/query"),
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "--no-fallback unexpectedly succeeded"
    );
    assert_eq!(atom_ok.targets().len(), 1);

    // 3. `--source oai` forces OAI-PMH only (no fallback).
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_oai.to_str().unwrap(),
            "fetch",
            "--source",
            "oai",
            "--from",
            "2026-12-15",
            "--until",
            "2026-12-15",
            "--delay-secs",
            "0",
            "--base-url",
            &oai_down.url("/oai"),
            "--atom-url",
            &atom_ok.url("/api/query"),
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(!out.status.success(), "--source oai unexpectedly fell back");
    assert_eq!(atom_ok.targets().len(), 1);

    // 4. `--source atom` queries Atom directly without touching OAI-PMH.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_atom.to_str().unwrap(),
            "fetch",
            "--source",
            "atom",
            "--from",
            "2026-12-15",
            "--until",
            "2026-12-15",
            "--delay-secs",
            "0",
            "--atom-url",
            &atom_ok.url("/api/query"),
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "--source atom failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("via Atom"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(atom_ok.targets().len(), 2);

    // 5. `--source atom --delay-secs 1` against default live export.arxiv.org is rejected.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_atom.to_str().unwrap(),
            "fetch",
            "--source",
            "atom",
            "--delay-secs",
            "1",
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("at least 3"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 6. `--source atom --no-fallback` is rejected.
    let out = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .args([
            "--db",
            db_atom.to_str().unwrap(),
            "fetch",
            "--source",
            "atom",
            "--no-fallback",
        ])
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--no-fallback applies only"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
