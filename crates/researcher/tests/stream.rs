//! The metadata stream end to end: a producer database, `serve` in
//! process on a free port, and a consumer database pulling from it.

use chrono::{NaiveDate, TimeZone, Utc};
use researcher::db::Db;
use researcher::oai::{Metadata, Record, Version};
use researcher::stream::{self, PullPlan, Server};
use researcher::write::Target;
use rusqlite::Connection;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;

fn record(id: &str, day: u32, title: &str, cats: &[&str]) -> Record {
    Record {
        id: id.to_string(),
        datestamp: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
        sets: vec![],
        metadata: Some(Metadata {
            title: title.to_string(),
            authors: format!("Author of {id}"),
            abstract_text: format!("Abstract of {id}: \"quoted\", unicode é, newline\nhere."),
            categories: cats.iter().map(|c| c.to_string()).collect(),
            comments: day.is_multiple_of(2).then(|| "12 pages".to_string()),
            license: None,
            versions: vec![
                Version {
                    label: "v1".into(),
                    date: Utc.with_ymd_and_hms(2026, 11, day, 10, 0, 0).unwrap(),
                },
                Version {
                    label: "v2".into(),
                    date: Utc.with_ymd_and_hms(2026, 12, day, 10, 0, 0).unwrap(),
                },
            ],
        }),
    }
}

fn deleted(id: &str, day: u32) -> Record {
    Record {
        id: id.to_string(),
        datestamp: NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
        sets: vec![],
        metadata: None,
    }
}

/// A producer with `n` papers, some cross-listed into an aliased category
/// (which stores a second category row) and one deleted.
fn producer(path: &Path, n: usize) {
    let mut db = Db::open(path).unwrap();
    let records: Vec<Record> = (0..n)
        .map(|i| {
            let cats: &[&str] = if i.is_multiple_of(3) {
                &["cs.DC", "cs.SY"]
            } else {
                &["cs.OS"]
            };
            record(&format!("2612.{i:05}"), 1 + (i % 9) as u32, "Title", cats)
        })
        .collect();
    db.upsert_records(&records, Utc::now()).unwrap();
    db.upsert_records(&[deleted("2612.00001", 20)], Utc::now())
        .unwrap();
}

type Row = Vec<rusqlite::types::Value>;

/// Every row of `table`, every column but those in `skip`, in a fixed order.
fn rows(path: &Path, table: &str, order: &str, skip: &[&str]) -> Vec<Row> {
    let conn = Connection::open(path).unwrap();
    let cols: Vec<String> = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<String>>>()
        .unwrap()
        .into_iter()
        .filter(|c| !skip.contains(&c.as_str()))
        .collect();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM {table} ORDER BY {order}",
            cols.join(", ")
        ))
        .unwrap();
    let width = cols.len();
    stmt.query_map([], |r| (0..width).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<Vec<Row>>>()
        .unwrap()
}

fn assert_same_papers(producer: &Path, consumer: &Path) {
    let p = rows(producer, "papers", "id", &["seq"]);
    let c = rows(consumer, "papers", "id", &["seq"]);
    assert!(!p.is_empty());
    assert_eq!(p, c, "papers rows differ");
    let p = rows(producer, "paper_categories", "paper_id, category", &[]);
    let c = rows(consumer, "paper_categories", "paper_id, category", &[]);
    assert_eq!(p, c, "paper_categories rows differ");
}

/// Everything a pull can write in the consumer, seq and cursor included.
fn consumer_state(path: &Path) -> Vec<Vec<Row>> {
    vec![
        rows(path, "papers", "id", &[]),
        rows(path, "paper_categories", "paper_id, category", &[]),
        rows(path, "stream_cursors", "source", &[]),
        rows(path, "papers_seq", "value", &[]),
    ]
}

fn plan(server: &Server, limit: u64) -> PullPlan {
    PullPlan {
        source: format!("http://{}", server.addr()),
        limit,
        max_pages: None,
        writes: Target::Direct,
    }
}

#[test]
fn round_trip_then_changes_then_nothing_new() {
    let dir = tempfile::tempdir().unwrap();
    let (pp, cp) = (
        dir.path().join("producer.db"),
        dir.path().join("consumer.db"),
    );
    producer(&pp, 25);
    let server = Server::start(&pp, "127.0.0.1:0").unwrap();
    let mut consumer = Db::open(&cp).unwrap();

    // Pages of 7 rows: four pages, the last one short.
    let r = stream::pull(&mut consumer, &plan(&server, 7)).unwrap();
    assert_eq!(r.papers, 25);
    assert_eq!(r.pages, 4);
    assert_same_papers(&pp, &cp);

    // A second pull with nothing new changes nothing.
    let before = consumer_state(&cp);
    let r = stream::pull(&mut consumer, &plan(&server, 7)).unwrap();
    assert_eq!(r.papers, 0);
    assert_eq!(consumer_state(&cp), before, "a pull with nothing new wrote");

    // A revision with new categories and a deletion on the producer reach
    // the consumer.
    {
        let mut db = Db::open(&pp).unwrap();
        db.upsert_records(
            &[record("2612.00003", 25, "Revised title", &["cs.NI"])],
            Utc::now(),
        )
        .unwrap();
        db.upsert_records(&[deleted("2612.00004", 25)], Utc::now())
            .unwrap();
    }
    let r = stream::pull(&mut consumer, &plan(&server, 7)).unwrap();
    assert_eq!(r.papers, 2, "only the two changed rows are sent");
    assert_same_papers(&pp, &cp);
    let conn = Connection::open(&cp).unwrap();
    let (title, deleted): (String, i64) = conn
        .query_row(
            "SELECT title, (SELECT deleted FROM papers WHERE id = '2612.00004')
             FROM papers WHERE id = '2612.00003'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((title.as_str(), deleted), ("Revised title", 1));
    server.stop();
}

#[test]
fn an_interrupted_pull_resumes_from_its_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (pp, cp) = (
        dir.path().join("producer.db"),
        dir.path().join("consumer.db"),
    );
    producer(&pp, 20);
    let server = Server::start(&pp, "127.0.0.1:0").unwrap();
    let mut consumer = Db::open(&cp).unwrap();

    let mut first = plan(&server, 3);
    first.max_pages = Some(2);
    let r = stream::pull(&mut consumer, &first).unwrap();
    // The producer's seqs are 1, 3, 4, ... 21: the deletion moved paper 1
    // from seq 2 to 21.
    assert_eq!((r.papers, r.to), (6, 7));
    assert_eq!(stream::cursor(&consumer, &first.source).unwrap(), 7);

    let r = stream::pull(&mut consumer, &plan(&server, 3)).unwrap();
    assert_eq!(r.from, 7, "resumed from the stored cursor");
    // 20 rows in the producer (the deletion rewrote one): 14 remain.
    assert_eq!(r.papers, 14, "no gaps and no repeats");
    assert_same_papers(&pp, &cp);
    // Each paper was written once, so the consumer's counter is the count.
    let max: i64 = Connection::open(&cp)
        .unwrap()
        .query_row("SELECT max(seq) FROM papers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(max, 20);
    server.stop();
}

/// Serve `bodies` in turn, one per connection, as HTTP 200 responses.
fn fake_server(bodies: Vec<Vec<u8>>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for body in bodies {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            reader.read_line(&mut line).unwrap();
            requests.push(line.trim().to_string());
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
            }
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            s.write_all(&body).unwrap();
        }
        requests
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn a_page_cut_off_before_its_end_line_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let (pp, cp) = (
        dir.path().join("producer.db"),
        dir.path().join("consumer.db"),
    );
    producer(&pp, 10);
    let conn = stream::open_read_only(&pp).unwrap();
    let (papers, end) = stream::read_page(&conn, 0, 4).unwrap();
    let last = end.last;
    let page1 = stream::encode_page(papers, end).unwrap();
    let (papers, end) = stream::read_page(&conn, last, 4).unwrap();
    let mut page2 = stream::encode_page(papers, end).unwrap();
    // Drop the end line: the connection closed early.
    let cut = page2[..page2.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap();
    page2.truncate(cut + 1);
    let (url, handle) = fake_server(vec![page1, page2]);
    let mut consumer = Db::open(&cp).unwrap();
    let p = PullPlan {
        source: url.clone(),
        limit: 4,
        max_pages: None,
        writes: Target::Direct,
    };
    let e = stream::pull(&mut consumer, &p).unwrap_err();
    assert!(format!("{e:#}").contains("no end line"), "{e:#}");
    let requests = handle.join().unwrap();
    assert_eq!(
        requests,
        vec![
            "GET /stream?after=0&limit=4 HTTP/1.1",
            "GET /stream?after=5&limit=4 HTTP/1.1"
        ]
    );
    // Seq 2 is a gap (the deletion moved paper 1 to seq 11).
    assert_eq!(stream::cursor(&consumer, &url).unwrap(), 5);
    assert_eq!(
        consumer.paper_count().unwrap(),
        4,
        "the cut page added rows"
    );
}

#[test]
fn serve_answers_bad_requests_with_errors() {
    let dir = tempfile::tempdir().unwrap();
    let pp = dir.path().join("producer.db");
    producer(&pp, 3);
    let server = Server::start(&pp, "127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.addr());
    let client = reqwest::blocking::Client::new();
    let status = |path: &str| client.get(format!("{base}{path}")).send().unwrap().status();
    assert_eq!(status("/stream?after=x").as_u16(), 400);
    assert_eq!(status("/other").as_u16(), 404);
    let body = client
        .get(format!("{base}/stream?after=1&limit=1"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    let (papers, end) = stream::decode_page(&body).unwrap();
    assert_eq!(papers.len(), 1);
    // Seq 2 is a gap (the deletion moved paper 1 to seq 4).
    assert_eq!(papers[0].seq, 3);
    assert_eq!((end.last, end.more), (3, true));
    server.stop();
}

fn page_body(path: &Path, after: i64, limit: u64) -> Vec<u8> {
    let conn = stream::open_read_only(path).unwrap();
    let (papers, end) = stream::read_page(&conn, after, limit).unwrap();
    stream::encode_page(papers, end).unwrap()
}

/// The producer's database goes back to an earlier copy: same producer id,
/// counter behind the consumer's cursor. The pull fails, names both
/// numbers, and writes nothing; `forget_cursor` (fetch --restart) then
/// pulls from 0.
#[test]
fn a_producer_counter_behind_the_cursor_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (pp, backup, cp) = (
        dir.path().join("producer.db"),
        dir.path().join("backup.db"),
        dir.path().join("consumer.db"),
    );
    producer(&pp, 10);
    std::fs::copy(&pp, &backup).unwrap();
    {
        let mut db = Db::open(&pp).unwrap();
        db.upsert_records(
            &[
                record("2612.00002", 25, "Revised", &["cs.OS"]),
                record("2612.00003", 25, "Revised", &["cs.OS"]),
            ],
            Utc::now(),
        )
        .unwrap();
    }
    // Producer seqs: 10 inserts, a deletion (11), two revisions (12, 13).
    let (url, handle) = fake_server(vec![
        page_body(&pp, 0, 100),
        page_body(&backup, 13, 100),
        page_body(&backup, 0, 100),
    ]);
    let mut consumer = Db::open(&cp).unwrap();
    let p = PullPlan {
        source: url.clone(),
        limit: 100,
        max_pages: None,
        writes: Target::Direct,
    };
    assert_eq!(stream::pull(&mut consumer, &p).unwrap().to, 13);
    let before = consumer_state(&cp);
    let e = format!("{:#}", stream::pull(&mut consumer, &p).unwrap_err());
    assert!(
        e.contains("counter is 11") && e.contains("cursor 13"),
        "{e}"
    );
    assert_eq!(consumer_state(&cp), before, "the failed pull wrote");

    // After a restart the consumer pulls the copy from 0.
    assert!(stream::forget_cursor(&consumer, &url).unwrap());
    let r = stream::pull(&mut consumer, &p).unwrap();
    assert_eq!((r.from, r.to, r.papers), (0, 11, 10));
    let requests = handle.join().unwrap();
    assert_eq!(
        requests[2], "GET /stream?after=0&limit=100 HTTP/1.1",
        "the restart did not pull from 0"
    );
}

/// The producer's database is created again and passes the consumer's
/// cursor before the next pull. Its counter alone cannot show this; its
/// new id does.
#[test]
fn a_new_producer_id_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new, cp) = (
        dir.path().join("old.db"),
        dir.path().join("new.db"),
        dir.path().join("consumer.db"),
    );
    producer(&old, 5);
    producer(&new, 20);
    let (url, handle) = fake_server(vec![page_body(&old, 0, 100), page_body(&new, 6, 100)]);
    let mut consumer = Db::open(&cp).unwrap();
    let p = PullPlan {
        source: url,
        limit: 100,
        max_pages: None,
        writes: Target::Direct,
    };
    assert_eq!(stream::pull(&mut consumer, &p).unwrap().to, 6);
    let before = consumer_state(&cp);
    let e = format!("{:#}", stream::pull(&mut consumer, &p).unwrap_err());
    assert!(e.contains("was created again"), "{e}");
    assert_eq!(consumer_state(&cp), before, "the failed pull wrote");
    handle.join().unwrap();
}

/// An end line whose `last` is past the page's `head`: the producer's
/// counter is the largest `seq` it has assigned, so a page cannot name a
/// last beyond it. The consumer rejects the page and applies none of it.
#[test]
fn an_end_line_naming_last_past_head_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let (pp, cp) = (
        dir.path().join("producer.db"),
        dir.path().join("consumer.db"),
    );
    producer(&pp, 10);
    let conn = stream::open_read_only(&pp).unwrap();
    let (papers, end) = stream::read_page(&conn, 0, 4).unwrap();
    let head = end.head;
    // One more row than the producer's counter allows.
    let lying = stream::End {
        last: head + 1,
        more: false,
        head,
        producer: end.producer.clone(),
    };
    let body = stream::encode_page(papers, lying).unwrap();
    let (url, handle) = fake_server(vec![body]);
    let mut consumer = Db::open(&cp).unwrap();
    let p = PullPlan {
        source: url.clone(),
        limit: 4,
        max_pages: None,
        writes: Target::Direct,
    };
    let e = format!("{:#}", stream::pull(&mut consumer, &p).unwrap_err());
    assert!(
        e.contains(&format!("outside after 0 to head {head}")),
        "{e}"
    );
    assert_eq!(
        rows(&cp, "papers", "id", &[]).len(),
        0,
        "the rejected page added rows"
    );
    assert_eq!(
        rows(&cp, "stream_cursors", "source", &[]).len(),
        0,
        "the rejected page moved the cursor"
    );
    assert_eq!(
        handle.join().unwrap(),
        vec!["GET /stream?after=0&limit=4 HTTP/1.1"]
    );
}

/// A producer id that changes between the pages of one pull: the second
/// page comes from a database created again. The pull stops at it, so only
/// the first page reaches the consumer.
#[test]
fn a_producer_id_that_changes_mid_pull_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new, cp) = (
        dir.path().join("old.db"),
        dir.path().join("new.db"),
        dir.path().join("consumer.db"),
    );
    producer(&old, 5);
    producer(&new, 20);
    // Pages of 2 rows: the old database has 5 papers, the new one 20.
    let page1 = page_body(&old, 0, 2);
    let end1 = stream::decode_page(&String::from_utf8(page1.clone()).unwrap())
        .unwrap()
        .1;
    let after1 = end1.last;
    let (url, handle) = fake_server(vec![page1, page_body(&new, after1, 2)]);
    let mut consumer = Db::open(&cp).unwrap();
    let p = PullPlan {
        source: url,
        limit: 2,
        max_pages: None,
        writes: Target::Direct,
    };
    let e = format!("{:#}", stream::pull(&mut consumer, &p).unwrap_err());
    assert!(e.contains("was created again"), "{e}");
    // The first page is applied and its cursor kept; the second is not.
    assert_eq!(consumer.paper_count().unwrap(), 2);
    // The first two rows of the old producer, in seq order.
    let expected: Vec<String> = rows(&old, "papers", "seq", &[])
        .into_iter()
        .take(2)
        .map(|r| match &r[0] {
            rusqlite::types::Value::Text(s) => s.clone(),
            other => panic!("unexpected id {other:?}"),
        })
        .collect();
    let c = rows(&cp, "papers", "id", &[]);
    assert_eq!(c.len(), 2, "{c:?}");
    let ids: Vec<String> = c
        .iter()
        .map(|r| match &r[0] {
            rusqlite::types::Value::Text(s) => s.clone(),
            other => panic!("unexpected id {other:?}"),
        })
        .collect();
    assert_eq!(ids, expected, "the second page reached the consumer");
    let cursor: (i64, String) = Connection::open(&cp)
        .unwrap()
        .query_row("SELECT after, producer FROM stream_cursors", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(cursor, (after1, end1.producer), "the cursor moved");
    assert_eq!(
        handle.join().unwrap(),
        vec![
            "GET /stream?after=0&limit=2 HTTP/1.1".to_string(),
            format!("GET /stream?after={after1}&limit=2 HTTP/1.1"),
        ]
    );
}
