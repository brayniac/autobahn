//! Parser, storage and harvester tests driven by the captures in
//! tests/fixtures/oai/.

use chrono::{NaiveDate, TimeZone, Utc};
use researcher::db::{Db, Slot};
use researcher::harvest::{FetchPlan, Harvester, first_page_query, run_fetch};
use researcher::oai::{ParseError, parse_list_records, parse_list_sets};
use researcher::plan::{gaps, leaf_subsets};
use researcher::write::Target;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/oai")
        .join(name);
    let bytes = std::fs::read(&path).unwrap();
    let text = if name.ends_with(".gz") {
        let mut s = String::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .read_to_string(&mut s)
            .unwrap();
        s
    } else {
        String::from_utf8(bytes).unwrap()
    };
    // Strip the capture's timestamp line, request line and HTTP headers.
    let start = text.find("<?xml").expect("fixture has an XML body");
    text[start..].to_string()
}

const PAGE1: &str = "arxivraw_cs_2026-12-03_page1.txt.gz";
const PAGE2: &str = "arxivraw_cs_2026-12-03_page2-final.txt";

#[test]
fn multi_page_harvest_ends_with_empty_token() {
    let p1 = parse_list_records(&fixture(PAGE1)).unwrap();
    assert_eq!(p1.records.len(), 1300);
    // Kept exactly as received: already percent-encoded.
    assert_eq!(
        p1.resumption_token.as_deref(),
        Some(
            "verb%3DListRecords%26metadataPrefix%3DarXivRaw%26from%3D2026-12-03%26until%3D2026-12-03%26set%3Dcs%26skip%3D1300"
        )
    );
    let p2 = parse_list_records(&fixture(PAGE2)).unwrap();
    assert_eq!(p2.records.len(), 208);
    assert_eq!(p2.resumption_token, None, "<resumptionToken/> means done");
}

#[test]
fn single_page_harvest_has_no_token_element() {
    let page = parse_list_records(&fixture("arxivraw_cs-PF_2026-12-03_single-page.txt")).unwrap();
    assert_eq!(page.records.len(), 4);
    assert_eq!(page.resumption_token, None);
}

#[test]
fn no_records_match_is_an_empty_complete_page() {
    let page = parse_list_records(&fixture("error_noRecordsMatch.txt")).unwrap();
    assert!(page.records.is_empty());
    assert_eq!(page.resumption_token, None);
}

#[test]
fn other_oai_errors_are_errors() {
    for (file, want) in [
        ("error_badResumptionToken.txt", "badResumptionToken"),
        ("error_badArgument_decoded-token.txt", "badArgument"),
    ] {
        match parse_list_records(&fixture(file)) {
            Err(ParseError::Oai { code, .. }) => assert_eq!(code, want, "{file}"),
            other => panic!("{file}: expected OAI error, got {other:?}"),
        }
    }
}

#[test]
fn submission_date_comes_from_v1_not_latest_version() {
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    let r = page.records.iter().find(|r| r.id == "2003.03731").unwrap();
    assert_eq!(r.datestamp, NaiveDate::from_ymd_opt(2026, 12, 3).unwrap());
    let m = r.metadata.as_ref().unwrap();
    assert_eq!(
        m.submitted(),
        Some(Utc.with_ymd_and_hms(2020, 3, 8, 6, 20, 10).unwrap())
    );
    assert_eq!(m.versions.len(), 5);
    assert_eq!(m.versions.last().unwrap().label, "v5");
    assert_eq!(
        m.versions.last().unwrap().date,
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 12, 16).unwrap()
    );
}

#[test]
fn first_category_is_primary_and_sets_match_categories() {
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    let r = page.records.iter().find(|r| r.id == "2003.03731").unwrap();
    let m = r.metadata.as_ref().unwrap();
    assert_eq!(m.categories, ["math.OC", "cs.LG", "math.AG"]);
    assert_eq!(m.primary_category(), Some("math.OC"));
    assert!(r.sets.contains(&"cs:cs:LG".to_string()));
}

#[test]
fn entities_are_decoded() {
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    let r = page.records.iter().find(|r| r.id == "2612.02924").unwrap();
    let m = r.metadata.as_ref().unwrap();
    assert!(
        m.abstract_text
            .starts_with("Images of visual illusions are spread over scientists' pages")
    );
    assert!(!m.abstract_text.contains("&#39;"));
}

#[test]
fn arxiv_format_is_rejected() {
    // The arXiv format's <created> holds the latest version's date, so its
    // records must not be accepted in place of arXivRaw. Every record is
    // skipped, which leaves the day incomplete.
    let page = parse_list_records(&fixture("arxiv-format_cs_2026-12-03_page1.txt.gz")).unwrap();
    assert!(page.records.is_empty());
    assert_eq!(page.skipped.len(), 1300);
    match &page.skipped[0] {
        ParseError::Record { reason, .. } => assert!(reason.contains("arXivRaw"), "{reason}"),
        other => panic!("expected a record error, got {other:?}"),
    }
}

/// Synthetic: no deleted record appeared in the capture. Shape taken from
/// the OAI-PMH 2.0 spec (header with status="deleted", no metadata).
#[test]
fn deleted_record_has_no_metadata() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/"><ListRecords>
<record><header status="deleted"><identifier>oai:arXiv.org:2601.00001</identifier>
<datestamp>2026-12-03</datestamp><setSpec>cs:cs:DC</setSpec></header></record>
</ListRecords></OAI-PMH>"#;
    let page = parse_list_records(body).unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].id, "2601.00001");
    assert!(page.records[0].metadata.is_none());
}

#[test]
fn stats_count_by_v1_date_and_skip_revisions() {
    let mut db = Db::open_in_memory().unwrap();
    let now = Utc::now();
    for f in [PAGE1, PAGE2] {
        db.upsert_records(&parse_list_records(&fixture(f)).unwrap().records, now)
            .unwrap();
    }
    // Storing the same pages again changes nothing.
    db.upsert_records(&parse_list_records(&fixture(PAGE2)).unwrap().records, now)
        .unwrap();
    assert_eq!(db.paper_count().unwrap(), 1508);

    let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let rows = db.submissions_per_day(dec2, dec2, &[], true).unwrap();
    // An aliased primary is stored under both names; count one name per pair.
    let second_names = [
        "math.IT", "math.NA", "eess.SY", "math-ph", "stat.TH", "econ.GN",
    ];
    let primary_total: i64 = rows
        .iter()
        .filter(|r| !second_names.contains(&r.1.as_str()))
        .map(|r| r.2)
        .sum();
    // 708 records in the capture have a v1 date of 2 Dec. Some have a
    // non-cs primary category; every one has exactly one primary.
    assert_eq!(primary_total, 708);

    // 2003.03731's v5 was posted 2 Dec 2026 but it was submitted in 2020.
    let y2020 = NaiveDate::from_ymd_opt(2020, 3, 8).unwrap();
    let old = db
        .submissions_per_day(y2020, y2020, &["math.OC".into()], true)
        .unwrap();
    assert_eq!(old, vec![(y2020, "math.OC".to_string(), 1)]);

    let only_pf = db
        .submissions_per_day(dec2, dec2, &["cs.PF".into()], false)
        .unwrap();
    assert_eq!(only_pf, vec![(dec2, "cs.PF".to_string(), 1)]);
}

#[test]
fn response_date_is_parsed() {
    let p1 = parse_list_records(&fixture(PAGE1)).unwrap();
    // Page 1 came from the CDN (age: 52316); page 2 was generated at request time.
    assert_eq!(
        p1.response_date,
        Some(Utc.with_ymd_and_hms(2026, 12, 7, 6, 15, 21).unwrap())
    );
    let p2 = parse_list_records(&fixture(PAGE2)).unwrap();
    assert_eq!(
        p2.response_date,
        Some(Utc.with_ymd_and_hms(2026, 12, 7, 20, 47, 58).unwrap())
    );
    let nrm = parse_list_records(&fixture("error_noRecordsMatch.txt")).unwrap();
    assert!(nrm.no_records_match);
    assert_eq!(
        nrm.response_date,
        Some(Utc.with_ymd_and_hms(2026, 12, 7, 0, 2, 33).unwrap())
    );
    assert!(!p1.no_records_match);
}

/// Synthetic: a record with an empty title, next to a good one.
#[test]
fn malformed_record_is_skipped_not_fatal() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/"><responseDate>2026-12-07T20:00:00Z</responseDate><ListRecords>
<record><header><identifier>oai:arXiv.org:2612.00001</identifier><datestamp>2026-12-03</datestamp></header>
<metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>2612.00001</id>
<version version="v1"><date>Tue, 01 Dec 2026 10:00:00 GMT</date></version>
<title></title><categories>cs.DC</categories></arXivRaw></metadata></record>
<record><header><identifier>oai:arXiv.org:2612.00002</identifier><datestamp>2026-12-03</datestamp></header>
<metadata><arXivRaw xmlns="http://arxiv.org/OAI/arXivRaw/"><id>2612.00002</id>
<version version="v1"><date>Tue, 01 Dec 2026 10:00:00 GMT</date></version>
<title>Good</title><categories>cs.DC</categories></arXivRaw></metadata></record>
</ListRecords></OAI-PMH>"#;
    let page = parse_list_records(body).unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].id, "2612.00002");
    assert_eq!(page.skipped.len(), 1);
}

#[test]
fn older_datestamp_does_not_overwrite() {
    let mut db = Db::open_in_memory().unwrap();
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    let mut rec = page
        .records
        .iter()
        .find(|r| r.id == "2003.03731")
        .unwrap()
        .clone();
    db.upsert_records(std::slice::from_ref(&rec), Utc::now())
        .unwrap();
    // The same paper from an older (stale) page with different metadata.
    rec.datestamp = NaiveDate::from_ymd_opt(2020, 10, 24).unwrap();
    let m = rec.metadata.as_mut().unwrap();
    m.categories = vec!["math.AG".into()];
    m.versions.truncate(1);
    db.upsert_records(&[rec], Utc::now()).unwrap();
    let y2020 = NaiveDate::from_ymd_opt(2020, 3, 8).unwrap();
    // Still primary math.OC from the newer record, not math.AG.
    let rows = db.submissions_per_day(y2020, y2020, &[], true).unwrap();
    assert_eq!(rows, vec![(y2020, "math.OC".to_string(), 1)]);
}

#[test]
fn deleted_record_keeps_metadata_and_is_not_counted() {
    let mut db = Db::open_in_memory().unwrap();
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    let rec = page
        .records
        .iter()
        .find(|r| r.id == "2003.03731")
        .unwrap()
        .clone();
    db.upsert_records(std::slice::from_ref(&rec), Utc::now())
        .unwrap();
    let deleted = researcher::oai::Record {
        datestamp: NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
        metadata: None,
        ..rec
    };
    db.upsert_records(&[deleted], Utc::now()).unwrap();
    assert_eq!(db.paper_count().unwrap(), 0);
    let y2020 = NaiveDate::from_ymd_opt(2020, 3, 8).unwrap();
    assert!(
        db.submissions_per_day(y2020, y2020, &[], true)
            .unwrap()
            .is_empty()
    );
    // Categories are still stored for the deleted paper.
    assert!(db.categories().unwrap().contains(&"math.OC".to_string()));
}

/// A local HTTP server that answers each connection with the next raw
/// response and returns the request lines it saw.
fn serve(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        // Stop waiting after 10 s without a request, so that a client that
        // sends fewer requests than expected fails the test's count instead
        // of hanging.
        listener.set_nonblocking(true).unwrap();
        for response in responses {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break Some(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() > deadline {
                            break None;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            let Some(mut stream) = stream else {
                break;
            };
            stream.set_nonblocking(false).unwrap();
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
            requests.push(line.trim().to_string());
            stream.write_all(response.as_bytes()).unwrap();
        }
        requests
    });
    (format!("http://{addr}/oai"), handle)
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn harvester(url: &str) -> Harvester {
    Harvester::new(url, Duration::ZERO)
        .unwrap()
        .with_retry_base(Duration::from_millis(10))
}

const DEC3: (i32, u32, u32) = (2026, 12, 3);

fn dec3() -> NaiveDate {
    NaiveDate::from_ymd_opt(DEC3.0, DEC3.1, DEC3.2).unwrap()
}

#[test]
fn harvester_follows_token_to_the_end() {
    // Page 2 re-dated to 2 minutes after page 1, inside the allowed lag.
    let page2 = fixture(PAGE2).replace("2026-12-07T20:47:58Z", "2026-12-07T06:17:21Z");
    let (url, server) = serve(vec![ok(&fixture(PAGE1)), ok(&page2)]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert_eq!((r.records, r.pages, r.skipped), (1508, 2, 0));
    assert_eq!(db.paper_count().unwrap(), 1508);
    // as_of is the older of the two pages' responseDates.
    assert_eq!(
        db.harvest_row("cs", dec3()).unwrap().unwrap().as_of,
        Some(Utc.with_ymd_and_hms(2026, 12, 7, 6, 15, 21).unwrap())
    );

    let requests = server.join().unwrap();
    assert_eq!(
        requests[0],
        "GET /oai?verb=ListRecords&metadataPrefix=arXivRaw&set=cs&from=2026-12-03&until=2026-12-03 HTTP/1.1"
    );
    // The token from page 1, sent back alone, percent-encoded once more.
    assert_eq!(
        requests[1],
        "GET /oai?verb=ListRecords&resumptionToken=verb%253DListRecords%2526metadataPrefix%253DarXivRaw%2526from%253D2026-12-03%2526until%253D2026-12-03%2526set%253Dcs%2526skip%253D1300 HTTP/1.1"
    );
}

#[test]
fn no_records_match_after_a_token_leaves_day_incomplete() {
    let (url, server) = serve(vec![
        ok(&fixture(PAGE1)),
        ok(&fixture("error_noRecordsMatch.txt")),
    ]);
    let mut db = Db::open_in_memory().unwrap();
    let err = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap_err();
    assert!(
        err.to_string().contains("noRecordsMatch on page 2"),
        "{err}"
    );
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!(row.as_of, None);
    assert!(row.error.unwrap().contains("noRecordsMatch"));
    // Page 1's records are kept.
    assert_eq!(db.paper_count().unwrap(), 1300);
    server.join().unwrap();
}

#[test]
fn no_records_match_on_first_page_completes_day() {
    let (url, server) = serve(vec![ok(&fresh_empty())]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert_eq!((r.records, r.pages), (0, 1));
    assert!(
        db.harvest_row("cs", dec3())
            .unwrap()
            .unwrap()
            .as_of
            .is_some()
    );
    server.join().unwrap();
}

#[test]
fn truncated_body_is_retried() {
    let page = fixture(PAGE2);
    let truncated = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        page.len(),
        &page[..1000]
    );
    let (url, server) = serve(vec![truncated, ok(&page)]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert_eq!(r.records, 208);
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn rate_limit_is_retried() {
    let limited = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let unavailable = "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![limited, unavailable, ok(&fixture(PAGE2))]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert_eq!(r.records, 208);
    assert_eq!(server.join().unwrap().len(), 3);
}

#[test]
fn skipped_record_leaves_day_incomplete() {
    let body = fixture("arxivraw_cs-PF_2026-12-03_single-page.txt");
    // Empty one record's title.
    let start = body.find("<title>").unwrap();
    let end = body[start..].find("</title>").unwrap() + start;
    let broken = format!("{}<title>{}", &body[..start], &body[end..]);
    let (url, server) = serve(vec![ok(&broken)]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs:cs:PF", dec3(), false)
        .unwrap();
    assert_eq!((r.records, r.skipped), (3, 1));
    let row = db.harvest_row("cs:cs:PF", dec3()).unwrap().unwrap();
    assert_eq!((row.as_of, row.skipped), (None, 1));
    server.join().unwrap();
}

/// Store a set list in which `cs` has no sets under it, so `run_fetch`
/// harvests it whole without asking the server for the list.
fn whole(db: &mut Db, url: &str) {
    db.store_listed_sets(url, &["cs".to_string()], Utc::now())
        .unwrap();
}

fn plan(sets: &[&str], from: Option<NaiveDate>, until: NaiveDate) -> FetchPlan {
    FetchPlan {
        sets: sets.iter().map(|s| s.to_string()).collect(),
        from,
        until,
        refresh_days: 3,
        accept_skipped: false,
        writes: Target::Direct,
    }
}

fn day(d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, d).unwrap()
}

/// A responseDate-only noRecordsMatch body generated at `at`.
fn empty_day(at: &str) -> String {
    fixture("error_noRecordsMatch.txt").replace("2026-12-07T00:02:33Z", at)
}

/// The time `ago` before now, to the second, as a `responseDate` and as parsed.
fn stamp(ago: chrono::Duration) -> (String, chrono::DateTime<Utc>) {
    let t = chrono::DateTime::from_timestamp((Utc::now() - ago).timestamp(), 0).unwrap();
    (t.format("%Y-%m-%dT%H:%M:%SZ").to_string(), t)
}

/// A noRecordsMatch generated now: an answer the CDN did not serve from cache.
fn fresh_empty() -> String {
    empty_day(&stamp(chrono::Duration::zero()).0)
}

#[test]
fn skipped_records_can_be_accepted() {
    let body = fixture("arxivraw_cs-PF_2026-12-03_single-page.txt");
    let start = body.find("<title>").unwrap();
    let end = body[start..].find("</title>").unwrap() + start;
    let broken = format!("{}<title>{}", &body[..start], &body[end..]);
    let (url, server) = serve(vec![ok(&broken)]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs:cs:PF", dec3(), true)
        .unwrap();
    assert!(r.complete);
    let row = db.harvest_row("cs:cs:PF", dec3()).unwrap().unwrap();
    assert!(row.as_of.is_some());
    assert_eq!(row.skipped, 1);
    server.join().unwrap();
}

/// A day that failed weeks ago is still picked up by a default fetch.
#[test]
fn default_fetch_retries_an_old_incomplete_day() {
    let mut db = Db::open_in_memory().unwrap();
    let final_as_of = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap();
    for d in 1..=30 {
        if d == 5 {
            db.record_incomplete("cs", day(5), 0, 0, "HTTP 500", Utc::now())
                .unwrap();
        } else {
            db.record_harvest("cs", day(d), 0, 0, final_as_of, Utc::now())
                .unwrap();
        }
    }
    let (url, server) = serve(vec![ok(&fresh_empty())]);
    whole(&mut db, &url);
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], None, day(30)),
        day(30),
    )
    .unwrap();
    assert_eq!(report.from, Some(day(5)));
    assert_eq!(report.days_attempted, 1);
    assert!(report.incomplete.is_empty());
    let requests = server.join().unwrap();
    assert!(requests[0].contains("from=2026-11-05"), "{}", requests[0]);
    assert!(
        db.harvest_row("cs", day(5))
            .unwrap()
            .unwrap()
            .as_of
            .is_some()
    );
}

/// The datestamp a first-page request asks for, from its `from=` parameter.
fn requested_day(request: &str) -> Option<NaiveDate> {
    let query = request.split_whitespace().nth(1)?.strip_prefix('/')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("from="))
        .and_then(|v| v.parse::<NaiveDate>().ok())
}

#[test]
fn fetch_walks_the_days_newest_first() {
    let body = fresh_empty();
    let (url, server) = serve((1..=10).map(|_| ok(&body)).collect());
    let mut db = Db::open_in_memory().unwrap();
    whole(&mut db, &url);
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(10)),
        day(30),
    )
    .unwrap();
    assert_eq!(report.days_attempted, 10);
    assert!(report.incomplete.is_empty(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 10);
    let asked: Vec<Option<NaiveDate>> = requests.iter().map(|r| requested_day(r)).collect();
    assert_eq!(asked, (1..=10).rev().map(day).map(Some).collect::<Vec<_>>());
}

/// A fresh backfill stopped partway by an unreachable endpoint is resumed by
/// a run with no `--from`: the days it did not try have rows, so the default
/// `--from` reaches them.
#[test]
fn a_stopped_run_leaves_the_older_days_for_the_next_fetch() {
    let unavailable =
        "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            .to_string();
    let body = fresh_empty();
    // Days 20 to 16 answer; day 15 does not.
    let mut responses: Vec<String> = (16..=20).map(|_| ok(&body)).collect();
    responses.extend([unavailable.clone(), unavailable]);
    let (url, server) = serve(responses);
    let mut db = Db::open_in_memory().unwrap();
    whole(&mut db, &url);
    let h = harvester(&url).with_max_retries(1);
    let report = run_fetch(&mut db, &h, &plan(&["cs"], Some(day(1)), day(20)), day(30)).unwrap();
    assert!(report.aborted.is_some(), "{report:?}");
    assert_eq!(report.days_attempted, 6);
    server.join().unwrap();
    // The untried days read as never harvested, and the row of the day that
    // failed is kept.
    let rows = db.harvests("cs").unwrap();
    assert_eq!(
        gaps(&rows, day(1), day(20), 3),
        [
            ("incomplete", vec![day(15)]),
            ("not harvested", (1..=14).map(day).collect()),
        ]
        .into()
    );
    assert!(rows[..14].iter().all(|r| r.attempts == 0), "{rows:?}");
    assert_eq!(rows[14].attempts, 1);

    let (url, server) = serve((1..=15).map(|_| ok(&body)).collect());
    whole(&mut db, &url);
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], None, day(20)),
        day(30),
    )
    .unwrap();
    assert_eq!(report.from, Some(day(1)));
    assert!(report.incomplete.is_empty(), "{report:?}");
    let requests = server.join().unwrap();
    let asked: Vec<Option<NaiveDate>> = requests.iter().map(|r| requested_day(r)).collect();
    assert_eq!(asked, (1..=15).rev().map(day).map(Some).collect::<Vec<_>>());
    // A first real attempt counts as the first, so its requests had the same
    // form as for a day with no row.
    assert_eq!(db.harvest_row("cs", day(1)).unwrap().unwrap().attempts, 1);
    assert_eq!(requests[14], {
        let (url, server) = serve(vec![ok(&body)]);
        let mut fresh = Db::open_in_memory().unwrap();
        whole(&mut fresh, &url);
        run_fetch(
            &mut fresh,
            &harvester(&url),
            &plan(&["cs"], Some(day(1)), day(1)),
            day(30),
        )
        .unwrap();
        server.join().unwrap().remove(0)
    });
}

/// An aborted run records every set it did not try, on the day it stopped at
/// and the older ones, and leaves stored rows as they are. A set with only
/// such rows does not count as harvested.
#[test]
fn a_stopped_run_records_every_set_it_did_not_try() {
    let refused =
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![refused]);
    let mut db = Db::open_in_memory().unwrap();
    whole(&mut db, &url);
    let as_of = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    db.record_harvest("cs", day(2), 7, 0, as_of, as_of).unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs", "math"], Some(day(1)), day(3)),
        day(30),
    )
    .unwrap();
    assert!(report.aborted.is_some(), "{report:?}");
    server.join().unwrap();
    for d in 1..=3 {
        let row = db.harvest_row("math", day(d)).unwrap().unwrap();
        assert_eq!((row.attempts, row.as_of), (0, None), "day {d}");
    }
    let kept = db.harvest_row("cs", day(2)).unwrap().unwrap();
    assert_eq!(
        (kept.records, kept.as_of, kept.attempts),
        (7, Some(as_of), 1)
    );
    assert_eq!(db.harvested_sets().unwrap(), ["cs"]);
}

/// An endpoint that never answers ends the run at the first day, recorded
/// as incomplete, instead of retrying every day.
#[test]
fn unreachable_endpoint_stops_the_run() {
    let unavailable =
        "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            .to_string();
    let (url, server) = serve(vec![unavailable.clone(), unavailable]);
    let mut db = Db::open_in_memory().unwrap();
    let h = harvester(&url).with_max_retries(1);
    whole(&mut db, &url);
    let report = run_fetch(&mut db, &h, &plan(&["cs"], Some(day(1)), day(10)), day(30)).unwrap();
    assert!(report.aborted.is_some(), "{report:?}");
    assert_eq!(report.days_attempted, 1);
    assert_eq!(server.join().unwrap().len(), 2);
    // The newest day of the range was the one tried.
    let row = db.harvest_row("cs", day(10)).unwrap().unwrap();
    assert!(row.as_of.is_none());
    assert!(row.error.unwrap().contains("giving up after 2 attempts"));
    let untried = db.harvest_row("cs", day(9)).unwrap().unwrap();
    assert_eq!(untried.attempts, 0);
}

#[test]
fn long_retry_after_stops_the_run() {
    let limited =
        "HTTP/1.1 429 Too Many Requests\r\nretry-after: 3600\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            .to_string();
    let (url, server) = serve(vec![limited]);
    let mut db = Db::open_in_memory().unwrap();
    // A short maximum wait, so a regression fails fast instead of sleeping.
    let h = harvester(&url)
        .with_max_wait(Duration::from_millis(50))
        .with_max_retries(0);
    whole(&mut db, &url);
    let report = run_fetch(&mut db, &h, &plan(&["cs"], Some(day(1)), day(10)), day(30)).unwrap();
    assert!(report.aborted.unwrap().contains("3600"));
    assert_eq!(server.join().unwrap().len(), 1);
}

/// A day the CDN keeps serving from cache is reported as stale.
#[test]
fn cached_response_is_reported_stale() {
    let mut db = Db::open_in_memory().unwrap();
    // Generated on the day itself, fetched 10 days later.
    let (url, server) = serve(
        (0..4)
            .map(|_| ok(&empty_day("2026-11-01T01:00:00Z")))
            .collect(),
    );
    whole(&mut db, &url);
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(11),
    )
    .unwrap();
    assert_eq!(report.stale, vec![("cs".to_string(), day(1))]);
    server.join().unwrap();
}

#[test]
fn missing_response_date_keeps_day_unrefreshed() {
    let body = empty_day("X").replace("<responseDate>X</responseDate>", "");
    assert!(!body.contains("responseDate"));
    let (url, server) = serve(vec![ok(&body)]);
    let mut db = Db::open_in_memory().unwrap();
    harvester(&url)
        .harvest_day(&mut db, "cs", day(1), false)
        .unwrap();
    let as_of = db
        .harvest_row("cs", day(1))
        .unwrap()
        .unwrap()
        .as_of
        .unwrap();
    assert_eq!(as_of, Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap());
    server.join().unwrap();
}

#[test]
fn aliased_categories_count_under_both_names() {
    let mut db = Db::open_in_memory().unwrap();
    let mut page = parse_list_records(&fixture(PAGE1)).unwrap().records;
    page.extend(parse_list_records(&fixture(PAGE2)).unwrap().records);
    db.upsert_records(&page, Utc::now()).unwrap();
    let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let cats: Vec<String> = ["cs.SY", "eess.SY"].iter().map(|s| s.to_string()).collect();
    for primary in [true, false] {
        let rows = db.submissions_per_day(dec2, dec2, &cats, primary).unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].2, rows[1].2, "primary={primary}: {rows:?}");
        assert!(rows[0].2 > 0);
    }
}

#[test]
fn earlier_schema_versions_are_refused() {
    for v in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE harvests (x); PRAGMA user_version = {v};"
        ))
        .unwrap();
        drop(conn);
        let err = Db::open(&path).err().unwrap();
        assert!(
            err.to_string().contains("delete the file"),
            "version {v}: {err}"
        );
    }
}

/// The captured page 2 was generated 14.5 hours after page 1: the day is
/// stored but recorded as incomplete, and the next attempt uses other
/// forms of the page 1 and token URLs.
#[test]
fn pages_generated_far_apart_leave_day_incomplete_and_retry_with_new_urls() {
    let (url, server) = serve(vec![ok(&fixture(PAGE1)), ok(&fixture(PAGE2))]);
    let mut db = Db::open_in_memory().unwrap();
    let err = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap_err();
    assert!(err.to_string().contains("52357 s after"), "{err}");
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!((row.as_of, row.records, row.attempts), (None, 1508, 1));
    server.join().unwrap();

    // Second attempt: pages generated 2 minutes apart.
    let page2 = fixture(PAGE2).replace("2026-12-07T20:47:58Z", "2026-12-07T06:17:21Z");
    let (url, server) = serve(vec![ok(&fixture(PAGE1)), ok(&page2)]);
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert!(r.complete);
    let requests = server.join().unwrap();
    assert_eq!(
        requests[0],
        "GET /oai?verb=ListRecords&metadataPrefix=arXivRaw&set=cs&until=2026-12-03&from=2026-12-03 HTTP/1.1"
    );
    // The token request in its second form: resumptionToken first.
    assert_eq!(
        requests[1],
        "GET /oai?resumptionToken=verb%253DListRecords%2526metadataPrefix%253DarXivRaw%2526from%253D2026-12-03%2526until%253D2026-12-03%2526set%253Dcs%2526skip%253D1300&verb=ListRecords HTTP/1.1"
    );
    assert_eq!(db.harvest_row("cs", dec3()).unwrap().unwrap().attempts, 2);
}

#[test]
fn refused_request_stops_the_run() {
    let not_found =
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![not_found]);
    let mut db = Db::open_in_memory().unwrap();
    whole(&mut db, &url);
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(10)),
        day(30),
    )
    .unwrap();
    assert!(report.aborted.unwrap().contains("HTTP 404"));
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn foreign_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE papers (x);").unwrap();
    drop(conn);
    let err = Db::open(&path).err().unwrap();
    assert!(err.to_string().contains("another program"), "{err}");
}

/// Page 2 generated hours before page 1 can only repeat records: complete.
#[test]
fn later_page_older_than_earlier_page_is_complete() {
    let page1 = fixture(PAGE1).replace("2026-12-07T06:15:21Z", "2026-12-07T22:00:00Z");
    let (url, server) = serve(vec![ok(&page1), ok(&fixture(PAGE2))]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert!(r.complete);
    server.join().unwrap();
}

#[test]
fn token_url_forms() {
    let h = harvester("http://h/oai");
    let urls: Vec<String> = (0..5)
        .map(|a| h.token_url("a%3Db%26c", a).unwrap().to_string())
        .collect();
    assert_eq!(
        urls,
        [
            "http://h/oai?verb=ListRecords&resumptionToken=a%253Db%2526c",
            "http://h/oai?resumptionToken=a%253Db%2526c&verb=ListRecords",
            "http://h/oai?verb=ListRecords&resumptionToken=a%3Db%26c",
            "http://h/oai?resumptionToken=a%3Db%26c&verb=ListRecords",
            "http://h/oai?verb=ListRecords&resumptionToken=a%253Db%2526c",
        ]
    );
}

/// A first page with no responseDate takes no part in the page lag: the day
/// stays unrefreshed instead of incomplete.
#[test]
fn missing_response_date_on_first_of_two_pages_is_not_lag() {
    let page1 = fixture(PAGE1).replace("<responseDate>2026-12-07T06:15:21Z</responseDate>", "");
    assert!(!page1.contains("<responseDate>"));
    let (url, server) = serve(vec![ok(&page1), ok(&fixture(PAGE2))]);
    let mut db = Db::open_in_memory().unwrap();
    let r = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap();
    assert!(r.complete);
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!(
        row.as_of,
        Some(Utc.with_ymd_and_hms(2026, 12, 3, 0, 0, 0).unwrap())
    );
    server.join().unwrap();
}

/// Pages generated 30 minutes apart exceed the page lag limit.
#[test]
fn pages_generated_30_minutes_apart_leave_day_incomplete() {
    let page2 = fixture(PAGE2).replace("2026-12-07T20:47:58Z", "2026-12-07T06:45:21Z");
    let (url, server) = serve(vec![ok(&fixture(PAGE1)), ok(&page2)]);
    let mut db = Db::open_in_memory().unwrap();
    let err = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap_err();
    assert!(err.to_string().contains("1800 s after"), "{err}");
    server.join().unwrap();
}

#[test]
fn first_page_orders_are_distinct() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    let order = |a| -> Vec<&str> {
        first_page_query("cs", day, a)
            .iter()
            .map(|(k, _)| *k)
            .collect()
    };
    assert_eq!(order(0), ["verb", "metadataPrefix", "set", "from", "until"]);
    assert_eq!(
        order(119),
        ["until", "from", "set", "metadataPrefix", "verb"]
    );
    assert_eq!(order(120), order(0));
    let all: std::collections::BTreeSet<Vec<&str>> = (0..120).map(order).collect();
    assert_eq!(all.len(), 120);
}

/// Page 3 is compared with the oldest earlier page (page 2), not page 1.
#[test]
fn three_pages_compare_with_oldest_earlier_page() {
    let page2 = fixture(PAGE1).replace("2026-12-07T06:15:21Z", "2026-12-07T01:00:00Z");
    let page3 = fixture(PAGE2).replace("2026-12-07T20:47:58Z", "2026-12-07T06:16:00Z");
    let (url, server) = serve(vec![ok(&fixture(PAGE1)), ok(&page2), ok(&page3)]);
    let mut db = Db::open_in_memory().unwrap();
    let err = harvester(&url)
        .harvest_day(&mut db, "cs", dec3(), false)
        .unwrap_err();
    assert!(err.to_string().contains("18960 s after"), "{err}");
    server.join().unwrap();
}

#[test]
fn token_url_keeps_base_query_and_encodes_unsafe_tokens() {
    let bare = harvester("http://h/oai?");
    assert_eq!(
        bare.token_url("t", 2).unwrap().as_str(),
        "http://h/oai?verb=ListRecords&resumptionToken=t"
    );
    let h = harvester("http://h/oai?x=1");
    assert_eq!(
        h.token_url("a%3Db", 2).unwrap().as_str(),
        "http://h/oai?x=1&verb=ListRecords&resumptionToken=a%3Db"
    );
    // `=` round-trips through this parser either way; it is excluded from
    // the raw forms because the server's parsing is not checked, so assert
    // the form count instead.
    let distinct = |tok: &str| -> usize {
        (0..4)
            .map(|a| h.token_url(tok, a).unwrap().to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    assert_eq!(distinct("a=b"), 2);
    assert_eq!(distinct("a%3Db"), 4);
    for tok in ["a&b", "a=b", "a+b", "a#b", "a b"] {
        for a in 0..4 {
            let u = h.token_url(tok, a).unwrap();
            let pairs: Vec<(String, String)> =
                u.query_pairs().map(|(k, v)| (k.into(), v.into())).collect();
            assert!(
                pairs.contains(&("resumptionToken".into(), tok.into())),
                "{u}"
            );
            assert!(pairs.contains(&("x".into(), "1".into())), "{u}");
        }
    }
}

#[test]
fn upsert_waits_for_another_writer() {
    // Another process holds the write lock for 300 ms. A deferred
    // transaction that reads first would get "database is locked" at once.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r.db");
    drop(Db::open(&path).unwrap());
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        writer.execute_batch("COMMIT").unwrap();
    });
    let mut db = Db::open(&path).unwrap();
    let page = parse_list_records(&fixture(PAGE1)).unwrap();
    db.upsert_records(&page.records, Utc::now()).unwrap();
    release.join().unwrap();
    assert!(db.paper_count().unwrap() > 0);
}

// Harvesting a set as its subsets.

const PF: &str = "arxivraw_cs-PF_2026-12-03_single-page.txt";

/// The captured cs:cs:PF page (4 records, one page) generated at `at`.
fn pf_page(at: &str) -> String {
    fixture(PF).replace("2026-12-07T20:48:07Z", at)
}

/// A ListSets answer in which `cs` has two category sets.
fn two_subsets() -> Vec<String> {
    ["cs", "cs:cs", "cs:cs:AI", "cs:cs:PF", "math"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn ai() -> Slot<'static> {
    Slot::Subset {
        set: "cs",
        subset: "cs:cs:AI",
    }
}

fn pf() -> Slot<'static> {
    Slot::Subset {
        set: "cs",
        subset: "cs:cs:PF",
    }
}

/// A page with one record whose title is empty, so it is skipped.
fn broken_pf_page() -> String {
    let body = fixture(PF);
    let start = body.find("<title>").unwrap();
    let end = body[start..].find("</title>").unwrap() + start;
    format!("{}<title>{}", &body[..start], &body[end..])
}

#[test]
fn captured_set_list_gives_forty_cs_categories() {
    let page = parse_list_sets(&fixture("listsets_2026-12-12.txt")).unwrap();
    assert_eq!(page.resumption_token, None);
    // 183 setSpec elements; nine physics archives are listed twice.
    assert_eq!(page.sets.len(), 174);
    let cs = leaf_subsets(&page.sets, "cs");
    assert_eq!(cs.len(), 40);
    assert!(cs.iter().all(|s| s.starts_with("cs:cs:")));
    assert!(!cs.contains(&"cs:cs".to_string()));
    assert!(leaf_subsets(&page.sets, "cs:cs:PF").is_empty());
}

/// The set list is fetched once, stored, and not fetched again within a
/// day; each subset is requested by its own setSpec.
#[test]
fn set_list_is_fetched_and_stored() {
    let list = r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/"><responseDate>2026-12-08T09:37:23Z</responseDate>
<ListSets><set><setSpec>cs</setSpec><setName>Computer Science</setName></set>
<set><setSpec>cs:cs</setSpec><setName>Computer Science</setName></set>
<set><setSpec>cs:cs:AI</setSpec><setName>Artificial Intelligence</setName></set>
<set><setSpec>cs:cs:PF</setSpec><setName>Performance</setName></set>
</ListSets></OAI-PMH>"#;
    let (url, server) = serve(vec![
        ok(list),
        ok(&pf_page("2026-11-05T00:00:00Z")),
        ok(&fresh_empty()),
        ok(&fresh_empty()),
    ]);
    let mut db = Db::open_in_memory().unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(30),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests[0], "GET /oai?verb=ListSets HTTP/1.1");
    assert!(requests[1].contains("&set=cs&"), "{}", requests[1]);
    assert!(requests[2].contains("set=cs%3Acs%3AAI"), "{}", requests[2]);
    assert!(requests[3].contains("set=cs%3Acs%3APF"), "{}", requests[3]);
    assert!(
        db.harvest_row("cs", day(1))
            .unwrap()
            .unwrap()
            .as_of
            .is_some()
    );

    // The next day: the whole set's first page and two subsets, no ListSets.
    let (url2, server) = serve(vec![
        ok(&pf_page("2026-11-05T00:00:00Z")),
        ok(&fresh_empty()),
        ok(&fresh_empty()),
    ]);
    let (stored, _) = db.listed_sets(&url).unwrap().unwrap();
    db.store_listed_sets(&url2, &stored, Utc::now()).unwrap();
    run_fetch(
        &mut db,
        &harvester(&url2),
        &plan(&["cs"], Some(day(2)), day(2)),
        day(30),
    )
    .unwrap();
    assert_eq!(server.join().unwrap().len(), 3);
}

/// A set's day harvested as subsets is complete only when every subset is,
/// with the oldest subset responseDate as its as_of.
#[test]
fn set_day_is_complete_only_when_every_subset_is() {
    let mut db = Db::open_in_memory().unwrap();
    let (url, server) = serve(vec![
        ok(&pf_page("2026-12-07T10:00:00Z")),
        ok(&pf_page("2026-12-07T10:00:00Z")),
        ok(&broken_pf_page()),
    ]);
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let dec3_plan = plan(&["cs"], Some(dec3()), dec3());
    let report = run_fetch(&mut db, &harvester(&url), &dec3_plan, dec3()).unwrap();
    server.join().unwrap();
    assert_eq!(report.days_attempted, 1);
    assert_eq!(report.incomplete.len(), 1, "{report:?}");
    assert!(report.incomplete[0].starts_with("cs:cs:PF 2026-12-03"));
    assert!(db.slot_row(ai(), dec3()).unwrap().unwrap().as_of.is_some());
    assert!(db.slot_row(pf(), dec3()).unwrap().unwrap().as_of.is_none());
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!(row.as_of, None);
    assert_eq!((row.records, row.skipped), (4 + 3, 1));
    let error = row.error.unwrap();
    assert!(error.contains("1 of 2 subsets"), "{error}");
    assert!(error.ends_with("cs:cs:PF"), "{error}");
}

/// A re-attempt of the day requests only the incomplete subset, and the
/// set's day is then complete with the older of the two responseDates.
#[test]
fn re_attempt_fetches_only_incomplete_subsets() {
    let mut db = Db::open_in_memory().unwrap();
    let (url, server) = serve(vec![
        ok(&pf_page("2026-12-07T10:00:00Z")),
        ok(&pf_page("2026-12-07T10:00:00Z")),
        ok(&broken_pf_page()),
    ]);
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let dec3_plan = plan(&["cs"], Some(dec3()), dec3());
    run_fetch(&mut db, &harvester(&url), &dec3_plan, dec3()).unwrap();
    server.join().unwrap();

    let (url2, server) = serve(vec![ok(&pf_page("2026-12-07T09:00:00Z"))]);
    db.store_listed_sets(&url2, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(&mut db, &harvester(&url2), &dec3_plan, dec3()).unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("cs%3Acs%3APF"), "{}", requests[0]);
    // The second attempt at PF uses the next parameter order.
    assert!(
        requests[0].contains("&until=2026-12-03&from="),
        "{}",
        requests[0]
    );
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!(
        row.as_of,
        Some(Utc.with_ymd_and_hms(2026, 12, 7, 9, 0, 0).unwrap())
    );
    assert_eq!((row.records, row.skipped, row.error), (8, 0, None));
    assert_eq!(db.slot_row(ai(), dec3()).unwrap().unwrap().attempts, 1);
    assert_eq!(db.slot_row(pf(), dec3()).unwrap().unwrap().attempts, 2);
}

/// Days whose `cs` row was written by harvesting the whole set stay final
/// and are not harvested again; a day of them that was not yet refreshed is
/// harvested as subsets.
#[test]
fn whole_set_rows_from_before_subsets_are_kept() {
    let mut db = Db::open_in_memory().unwrap();
    let final_as_of = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap();
    for d in 1..=29 {
        db.record_harvest("cs", day(d), 1500, 0, final_as_of, Utc::now())
            .unwrap();
    }
    let unrefreshed = Utc.with_ymd_and_hms(2026, 11, 30, 6, 0, 0).unwrap();
    db.record_harvest("cs", day(30), 1500, 0, unrefreshed, Utc::now())
        .unwrap();
    let (url, server) = serve(vec![
        ok(&pf_page("2026-12-04T00:00:00Z")),
        ok(&fresh_empty()),
        ok(&fresh_empty()),
    ]);
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(30)),
        day(30) + chrono::Days::new(4),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert_eq!(report.days_attempted, 1);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r.contains("from=2026-11-30")));
    let rows = db.harvests("cs").unwrap();
    assert_eq!(rows.len(), 30);
    for r in &rows[..29] {
        assert_eq!(
            (r.records, r.as_of, r.attempts),
            (1500, Some(final_as_of), 1)
        );
        assert!(db.subset_rows("cs", r.day).unwrap().is_empty());
    }
    assert!(rows[29].as_of.unwrap() > unrefreshed);

    // A default fetch now finds nothing to do and sends no request.
    let report = run_fetch(
        &mut db,
        &harvester("http://127.0.0.1:9/oai"),
        &plan(&["cs"], None, day(30)),
        day(30) + chrono::Days::new(4),
    )
    .unwrap();
    assert_eq!(report.days_attempted, 0);
    assert!(report.aborted.is_none());
}

/// A category-day that spills onto a second page generated hours after the
/// first is still recorded as incomplete, and so is the set's day.
#[test]
fn subset_day_with_late_second_page_is_incomplete() {
    let mut db = Db::open_in_memory().unwrap();
    let (url, server) = serve(vec![
        ok(&pf_page("2026-12-07T10:00:00Z")),
        ok(&fixture(PAGE1)),
        ok(&fixture(PAGE2)),
        ok(&pf_page("2026-12-07T10:00:00Z")),
    ]);
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(dec3()), dec3()),
        dec3(),
    )
    .unwrap();
    assert_eq!(server.join().unwrap().len(), 4);
    assert_eq!(report.incomplete.len(), 1, "{report:?}");
    assert!(report.incomplete[0].contains("cs:cs:AI 2026-12-03"));
    assert!(report.incomplete[0].contains("52357 s after"));
    let ai_row = db.slot_row(ai(), dec3()).unwrap().unwrap();
    assert_eq!((ai_row.as_of, ai_row.records), (None, 1508));
    assert!(db.slot_row(pf(), dec3()).unwrap().unwrap().as_of.is_some());
    let row = db.harvest_row("cs", dec3()).unwrap().unwrap();
    assert_eq!(row.as_of, None);
    assert!(row.error.unwrap().ends_with("cs:cs:AI"));
}

/// An endpoint that cannot answer ListSets ends the run before any day.
#[test]
fn unreachable_set_list_stops_the_run() {
    let not_found =
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![not_found]);
    let mut db = Db::open_in_memory().unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(3)),
        day(30),
    )
    .unwrap();
    assert!(report.aborted.unwrap().contains("HTTP 404"));
    assert_eq!(report.days_attempted, 0);
    assert_eq!(server.join().unwrap(), ["GET /oai?verb=ListSets HTTP/1.1"]);
    // Every day is left for the next run's default --from.
    for d in 1..=3 {
        let row = db.harvest_row("cs", day(d)).unwrap().unwrap();
        assert_eq!((row.attempts, row.as_of), (0, None), "day {d}");
    }
}

/// A `ListSets` body that does not parse.
fn malformed_list() -> String {
    ok("<html><body>Service temporarily rewritten</body></html>")
}

/// Run `cs` for 2026-11-01 with `two_subsets()` stored `age` ago, against a
/// server giving `responses`; return the requests it received.
fn fetch_with_list_age(age: chrono::Duration, responses: Vec<String>) -> (Db, Vec<String>) {
    let (url, server) = serve(responses);
    let mut db = Db::open_in_memory().unwrap();
    db.store_listed_sets(&url, &two_subsets(), Utc::now() - age)
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(30),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert!(report.aborted.is_none(), "{report:?}");
    (db, server.join().unwrap())
}

/// A day's worth of answers for `two_subsets()`: the whole set's first page
/// with records, then each subset empty.
fn subset_day() -> Vec<String> {
    vec![
        ok(&pf_page("2026-11-05T00:00:00Z")),
        ok(&fresh_empty()),
        ok(&fresh_empty()),
    ]
}

/// A stored set list older than a day is requested again.
#[test]
fn set_list_older_than_a_day_is_requested_again() {
    let list = r#"<?xml version="1.0" encoding="UTF-8"?>
<OAI-PMH xmlns="http://www.openarchives.org/OAI/2.0/"><responseDate>2026-12-08T09:37:23Z</responseDate>
<ListSets><set><setSpec>cs</setSpec><setName>Computer Science</setName></set>
<set><setSpec>cs:cs:AI</setSpec><setName>Artificial Intelligence</setName></set>
<set><setSpec>cs:cs:PF</setSpec><setName>Performance</setName></set>
</ListSets></OAI-PMH>"#;
    let mut responses = vec![ok(list)];
    responses.extend(subset_day());
    let (_, requests) = fetch_with_list_age(chrono::Duration::hours(25), responses);
    assert_eq!(requests[0], "GET /oai?verb=ListSets HTTP/1.1");
    assert_eq!(requests.len(), 4);
}

/// A stored set list less than a day old is used without asking.
#[test]
fn set_list_younger_than_a_day_is_used() {
    let (_, requests) = fetch_with_list_age(chrono::Duration::hours(23), subset_day());
    assert!(!requests[0].contains("verb=ListSets"), "{}", requests[0]);
    assert_eq!(requests.len(), 3);
}

/// When ListSets fails, the stored list is used however old it is, and the
/// days are harvested as its subsets.
#[test]
fn stale_set_list_is_used_when_list_sets_fails() {
    let mut responses = vec![malformed_list()];
    responses.extend(subset_day());
    let (db, requests) = fetch_with_list_age(chrono::Duration::hours(30), responses);
    assert_eq!(requests[0], "GET /oai?verb=ListSets HTTP/1.1");
    assert!(requests[2].contains("set=cs%3Acs%3AAI"), "{}", requests[2]);
    assert!(requests[3].contains("set=cs%3Acs%3APF"), "{}", requests[3]);
    assert!(
        db.harvest_row("cs", day(1))
            .unwrap()
            .unwrap()
            .as_of
            .is_some()
    );
    assert_eq!(db.subset_rows("cs", day(1)).unwrap().len(), 2);
}

/// With no stored list, a ListSets answer that does not parse is an error.
#[test]
fn failed_set_list_with_none_stored_is_an_error() {
    let (url, server) = serve(vec![malformed_list()]);
    let mut db = Db::open_in_memory().unwrap();
    let err = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(30),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("listing the endpoint's sets"),
        "{err:#}"
    );
    assert_eq!(server.join().unwrap().len(), 1);
    assert!(db.harvest_row("cs", day(1)).unwrap().is_none());
}

/// A day on which the whole set has no records (a weekend) takes one
/// request: its subsets are not requested, and the set's day is complete
/// without subset rows. A day with records is then harvested as subsets.
#[test]
fn empty_set_day_skips_its_subsets() {
    // The days are walked newest first: day 2's probe (which has records, so
    // its subsets are requested) comes before day 1's, which is empty.
    let mut responses = vec![ok(&pf_page("2026-11-05T00:00:00Z"))];
    responses.extend(subset_day()[1..].to_vec());
    let (at, generated) = stamp(chrono::Duration::zero());
    responses.push(ok(&empty_day(&at)));
    let (url, server) = serve(responses);
    let mut db = Db::open_in_memory().unwrap();
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(2)),
        day(30),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert_eq!(report.days_attempted, 2);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(requests[..3].iter().all(|r| r.contains("from=2026-11-02")));
    assert!(
        requests[3].contains("&set=cs&from=2026-11-01"),
        "{}",
        requests[3]
    );
    let row = db.harvest_row("cs", day(1)).unwrap().unwrap();
    assert_eq!((row.records, row.as_of), (0, Some(generated)));
    assert!(db.subset_rows("cs", day(1)).unwrap().is_empty());
    assert_eq!(db.subset_rows("cs", day(2)).unwrap().len(), 2);
}

/// The probe of a day with a stored row builds its URL with
/// `first_page_query(set, day, row.attempts)`. A URL that differs from the
/// last attempt's misses a cached `noRecordsMatch` answer. Attempt 1 gives
/// the order `verb, metadataPrefix, set, until, from`; order 0 puts `from`
/// before `until`.
#[test]
fn re_probed_empty_day_uses_the_next_parameter_order() {
    let (at, generated) = stamp(chrono::Duration::zero());
    let (url, server) = serve(vec![ok(&empty_day(&at))]);
    let mut db = Db::open_in_memory().unwrap();
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    // One stored attempt at the day, as of the day itself: the day is
    // unrefreshed, so it is harvested again, and the set row carries the
    // attempt count the probe must use.
    let now = Utc.from_utc_datetime(&day(1).and_hms_opt(0, 0, 0).unwrap());
    db.put_harvest(Slot::Set("cs"), day(1), 0, 0, Some(now), None, now)
        .unwrap();
    assert_eq!(db.harvest_row("cs", day(1)).unwrap().unwrap().attempts, 1);

    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(30),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0],
        "GET /oai?verb=ListRecords&metadataPrefix=arXivRaw&set=cs&until=2026-11-01&from=2026-11-01 HTTP/1.1"
    );
    // The day is complete and the probe's records (none) stored.
    let row = db.harvest_row("cs", day(1)).unwrap().unwrap();
    assert_eq!((row.records, row.attempts), (0, 2));
    // The page's own responseDate dates the day.
    assert_eq!(row.as_of, Some(generated));
    assert!(db.subset_rows("cs", day(1)).unwrap().is_empty());
}

/// A probe whose body does not parse logs a warning, and the subsets are then
/// requested. The day completes from the subset rows.
#[test]
fn malformed_probe_body_falls_back_to_the_subsets() {
    let (_, started) = stamp(chrono::Duration::zero());
    let mut responses = vec![ok(
        "<html><body>Service temporarily rewritten</body></html>",
    )];
    responses.extend(subset_day()[1..].to_vec());
    let (url, server) = serve(responses);
    let mut db = Db::open_in_memory().unwrap();
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(1)),
        day(30),
    )
    .unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert!(report.aborted.is_none(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(requests[0].contains("set=cs&"), "{}", requests[0]);
    assert!(requests[1].contains("set=cs%3Acs%3AAI"), "{}", requests[1]);
    assert!(requests[2].contains("set=cs%3Acs%3APF"), "{}", requests[2]);
    assert_eq!(db.subset_rows("cs", day(1)).unwrap().len(), 2);
    let row = db.harvest_row("cs", day(1)).unwrap().unwrap();
    assert!(row.as_of.unwrap() >= started);
}

/// A probe the endpoint refuses (404) ends the run, and the day it stopped at
/// keeps the probe's error and its attempt count instead of a placeholder row
/// the run never made a request for. The next attempt then uses the next
/// parameter order, not the one the CDN may serve from cache.
#[test]
fn a_refused_probe_leaves_its_error_and_attempt_on_the_stop_day() {
    let not_found =
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![not_found]);
    let mut db = Db::open_in_memory().unwrap();
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(2)),
        day(30),
    )
    .unwrap();
    assert!(
        report.aborted.clone().unwrap().contains("HTTP 404"),
        "{report:?}"
    );
    let refused = server.join().unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0].contains("set=cs&from=2026-11-02&until=2026-11-02"),
        "{refused:?}"
    );
    // The probe was sent for the newest day: its row counts the attempt and
    // carries the error, so the run's placeholder rows do not replace it.
    let stopped = db.harvest_row("cs", day(2)).unwrap().unwrap();
    assert_eq!(stopped.attempts, 1, "{stopped:?}");
    assert_eq!(stopped.as_of, None);
    assert!(
        stopped.error.as_deref().unwrap().contains("HTTP 404"),
        "{stopped:?}"
    );
    // The older day the run never reached is a placeholder.
    let untried = db.harvest_row("cs", day(1)).unwrap().unwrap();
    assert_eq!(untried.attempts, 0);
    assert_eq!(
        untried.error.as_deref(),
        Some("not attempted: run stopped at 2026-11-02")
    );

    // The next run probes that day again, with the second parameter order.
    let (url, server) = serve((1..=2).map(|_| ok(&fresh_empty())).collect());
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(
        &mut db,
        &harvester(&url),
        &plan(&["cs"], Some(day(1)), day(2)),
        day(30),
    )
    .unwrap();
    assert!(report.aborted.is_none(), "{report:?}");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(
        requests[0],
        "GET /oai?verb=ListRecords&metadataPrefix=arXivRaw&set=cs&until=2026-11-02&from=2026-11-02 HTTP/1.1"
    );
    assert_eq!(db.harvest_row("cs", day(2)).unwrap().unwrap().attempts, 2);
}

// A first page served from the CDN's cache as noRecordsMatch.

/// The request line for attempt `n` at `set`'s `day`.
fn first_request(set: &str, day: NaiveDate, n: i64) -> String {
    let query: Vec<String> = first_page_query(set, day, n)
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    format!("GET /oai?{} HTTP/1.1", query.join("&"))
}

/// The day being announced: an answer generated today leaves it unrefreshed,
/// so a later run harvests it again.
fn today() -> NaiveDate {
    Utc::now().date_naive()
}

/// Four cached empty answers, the second of them the oldest, and its time.
/// The first is just over the 15 minute limit.
fn all_cached() -> (Vec<String>, chrono::DateTime<Utc>) {
    let stamps = [16, 300, 60, 180].map(|m| stamp(chrono::Duration::minutes(m)));
    let responses = stamps.iter().map(|(at, _)| ok(&empty_day(at))).collect();
    (responses, stamps[1].1)
}

fn cached_empty() -> String {
    ok(&empty_day(&stamp(chrono::Duration::hours(6)).0))
}

/// Run `cs`, harvested as `two_subsets()`, for `day` against `responses`.
fn probe_run(db: &mut Db, day: NaiveDate, responses: Vec<String>) -> Vec<String> {
    let (url, server) = serve(responses);
    db.store_listed_sets(&url, &two_subsets(), Utc::now())
        .unwrap();
    let report = run_fetch(db, &harvester(&url), &plan(&["cs"], Some(day), day), day).unwrap();
    assert!(report.incomplete.is_empty(), "{report:?}");
    assert!(report.aborted.is_none(), "{report:?}");
    server.join().unwrap()
}

/// Harvest `cs` whole for `day` against `responses`.
fn slot_run(db: &mut Db, day: NaiveDate, responses: Vec<String>) -> Vec<String> {
    let (url, server) = serve(responses);
    let r = harvester(&url).harvest_day(db, "cs", day, false).unwrap();
    assert!(r.complete);
    server.join().unwrap()
}

#[test]
fn probe_retries_a_cached_empty_answer_until_one_has_records() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let requests = probe_run(
        &mut db,
        day,
        vec![
            cached_empty(),
            cached_empty(),
            ok(&pf_page("2026-12-07T10:00:00Z")),
            ok(&pf_page("2026-12-07T10:00:00Z")),
            ok(&fresh_empty()),
        ],
    );
    assert_eq!(requests.len(), 5, "{requests:?}");
    let expected: Vec<String> = (0..3).map(|n| first_request("cs", day, n)).collect();
    assert_eq!(requests[..3], expected[..]);
    assert_eq!(db.paper_count().unwrap(), 4);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts, row.error), (4, 3, None));
}

#[test]
fn probe_records_the_day_empty_when_every_answer_is_cached() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let (responses, oldest) = all_cached();
    let requests = probe_run(&mut db, day, responses);
    let expected: Vec<String> = (0..4).map(|n| first_request("cs", day, n)).collect();
    assert_eq!(requests, expected);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts, row.error), (0, 4, None));
    assert_eq!(row.as_of, Some(oldest));
    assert!(db.subset_rows("cs", day).unwrap().is_empty());

    // The next run starts at the first order not used.
    let requests = probe_run(&mut db, day, vec![ok(&fresh_empty())]);
    assert_eq!(requests, [first_request("cs", day, 4)]);
    assert_eq!(db.harvest_row("cs", day).unwrap().unwrap().attempts, 5);
}

/// 14 minutes is under the limit, so the answer is taken as it is.
#[test]
fn probe_asks_once_for_a_fresh_empty_answer() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let (at, generated) = stamp(chrono::Duration::minutes(14));
    let requests = probe_run(&mut db, day, vec![ok(&empty_day(&at))]);
    assert_eq!(requests, [first_request("cs", day, 0)]);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts), (0, 1));
    assert_eq!(row.as_of, Some(generated));
}

/// The pages after the first use the token URL of the attempt whose first
/// page had records.
#[test]
fn page_1_retries_a_cached_empty_answer_until_one_has_records() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let page2 = fixture(PAGE2).replace("2026-12-07T20:47:58Z", "2026-12-07T06:17:21Z");
    let requests = slot_run(
        &mut db,
        day,
        vec![
            cached_empty(),
            cached_empty(),
            ok(&fixture(PAGE1)),
            ok(&page2),
        ],
    );
    assert_eq!(requests.len(), 4, "{requests:?}");
    let expected: Vec<String> = (0..3).map(|n| first_request("cs", day, n)).collect();
    assert_eq!(requests[..3], expected[..]);
    // The third form of the token URL: `verb` first, the token as received.
    assert!(
        requests[3].starts_with("GET /oai?verb=ListRecords&resumptionToken=verb%3DListRecords%26"),
        "{}",
        requests[3]
    );
    assert_eq!(db.paper_count().unwrap(), 1508);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts, row.error), (1508, 3, None));
}

#[test]
fn page_1_records_the_day_empty_when_every_answer_is_cached() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let (responses, oldest) = all_cached();
    let requests = slot_run(&mut db, day, responses);
    let expected: Vec<String> = (0..4).map(|n| first_request("cs", day, n)).collect();
    assert_eq!(requests, expected);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts, row.error), (0, 4, None));
    assert_eq!(row.as_of, Some(oldest));

    // The next run starts at the first order not used.
    let requests = slot_run(&mut db, day, vec![ok(&fresh_empty())]);
    assert_eq!(requests, [first_request("cs", day, 4)]);
    assert_eq!(db.harvest_row("cs", day).unwrap().unwrap().attempts, 5);
}

#[test]
fn page_1_asks_once_for_a_fresh_empty_answer() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let (at, generated) = stamp(chrono::Duration::minutes(14));
    let requests = slot_run(&mut db, day, vec![ok(&empty_day(&at))]);
    assert_eq!(requests, [first_request("cs", day, 0)]);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.records, row.attempts), (0, 1));
    assert_eq!(row.as_of, Some(generated));
}

/// A fresh empty answer to a retry dates the day, not the cached one before it.
#[test]
fn a_fresh_empty_retry_dates_the_day() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let (at, generated) = stamp(chrono::Duration::zero());
    let requests = slot_run(&mut db, day, vec![cached_empty(), ok(&empty_day(&at))]);
    assert_eq!(requests.len(), 2, "{requests:?}");
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.attempts, row.as_of), (2, Some(generated)));
}

/// A retry that fails leaves both orders counted, so neither is used again.
#[test]
fn a_failed_retry_counts_both_requests() {
    let mut db = Db::open_in_memory().unwrap();
    let day = today();
    let not_found =
        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
    let (url, server) = serve(vec![cached_empty(), not_found]);
    let err = harvester(&url)
        .harvest_day(&mut db, "cs", day, false)
        .unwrap_err();
    assert!(err.to_string().contains("HTTP 404"), "{err}");
    assert_eq!(server.join().unwrap().len(), 2);
    let row = db.harvest_row("cs", day).unwrap().unwrap();
    assert_eq!((row.attempts, row.as_of), (2, None));
}
