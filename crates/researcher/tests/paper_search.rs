//! `GET /api/v1/papers/search` of `serve` on a small fixture corpus.

use researcher::db::Db;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use serde_json::Value;

struct Fixture {
    server: Server,
    db_path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn paper(
    c: &Connection,
    id: &str,
    submitted: &str,
    title: &str,
    abstract_text: &str,
    cats: &[&str],
) {
    c.execute(
        "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                             abstract, harvested_at)
         VALUES (?1, '2026-12-05', ?2, ?3, ?4, 'A. Author', ?5, '2026-12-05T00:00:00Z')",
        params![id, submitted, cats[0], title, abstract_text],
    )
    .unwrap();
    for (i, cat) in cats.iter().enumerate() {
        c.execute(
            "INSERT INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
            params![id, cat, i == 0],
        )
        .unwrap();
    }
}

fn setup() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("r.db");
    drop(Db::open(&db_path).unwrap());
    let c = Connection::open(&db_path).unwrap();
    paper(
        &c,
        "2612.00001",
        "2026-12-01T09:00:00Z",
        "Learned cache eviction for CDNs",
        "We study cache eviction policies. Our learned eviction policy beats LRU \
         on production CDN traces.",
        &["cs.NI", "cs.LG"],
    );
    paper(
        &c,
        "2612.00002",
        "2026-12-03T10:00:00Z",
        "Raft under partial partitions",
        "Consensus protocols such as Raft lose liveness under partial network \
         partitions; we show a cache of leader leases helps.",
        &["cs.DC"],
    );
    paper(
        &c,
        "2612.00003",
        "2026-12-04T23:59:59Z",
        "Eviction in key-value stores",
        "Key-value stores evict items when memory is full.",
        &["cs.DB", "cs.OS"],
    );
    paper(
        &c,
        "cs/0701001",
        "2007-01-01T00:00:00Z",
        "An old paper on caching",
        "Caching web pages in 2007.",
        &["cs.OS"],
    );
    paper(
        &c,
        "2612.00009",
        "2026-12-04T00:00:00Z",
        "Withdrawn eviction study",
        "Cache eviction, withdrawn.",
        &["cs.OS"],
    );
    c.execute("UPDATE papers SET deleted = 1 WHERE id = '2612.00009'", [])
        .unwrap();
    let portal = Portal {
        profiles: dir.path().join("profiles"),
        model: None,
        post_from: None,
        autobahn_url: None,
    };
    let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
    Fixture {
        server,
        db_path,
        _dir: dir,
    }
}

fn get(f: &Fixture, path_and_query: &str) -> (u16, Value) {
    let r = reqwest::blocking::get(format!("http://{}{path_and_query}", f.server.addr())).unwrap();
    let status = r.status().as_u16();
    let body: Value = r.json().unwrap();
    assert_eq!(body["api_version"], 1, "{body}");
    (status, body)
}

fn ids(body: &Value) -> Vec<String> {
    body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn search_returns_ranked_hits_with_snippets_and_metadata() {
    let f = setup();
    let (status, body) = get(&f, "/api/v1/papers/search?q=cache+eviction");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["matched"], "all");
    assert_eq!(body["fts_query"], "\"cache\" \"eviction\"");
    // Both terms in the title and abstract rank first; the deleted paper
    // is left out; 2612.00002 has `cache` but not `eviction`.
    assert_eq!(ids(&body), ["2612.00001"]);
    let hit = &body["hits"][0];
    assert_eq!(hit["title"], "Learned cache eviction for CDNs");
    assert_eq!(hit["categories"], serde_json::json!(["cs.NI", "cs.LG"]));
    assert_eq!(hit["submitted"], "2026-12-01T09:00:00Z");
    assert_eq!(hit["link"], "https://arxiv.org/abs/2612.00001");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(snippet.contains("**cache** **eviction**"), "{snippet}");
    assert!(hit["score"].as_f64().unwrap() < 0.0);
    assert_eq!(body["highlight"], serde_json::json!(["**", "**"]));

    // Stemming: `evicting` finds `evict` and `eviction`.
    let (_, body) = get(&f, "/api/v1/papers/search?q=evicting");
    let mut got = ids(&body);
    got.sort();
    assert_eq!(got, ["2612.00001", "2612.00003"]);
}

#[test]
fn k_category_since_and_until_filter() {
    let f = setup();
    let (_, body) = get(&f, "/api/v1/papers/search?q=cache&k=1");
    assert_eq!(ids(&body).len(), 1);
    // `cache` and `caching` share a stem: three papers, the deleted one
    // left out.
    let (_, body) = get(&f, "/api/v1/papers/search?q=cache&k=10");
    assert_eq!(ids(&body).len(), 3, "{body}");
    // A cross-listed category, case ignored.
    let (_, body) = get(&f, "/api/v1/papers/search?q=eviction&category=cs.os");
    assert_eq!(ids(&body), ["2612.00003"]);
    let (_, body) = get(&f, "/api/v1/papers/search?q=eviction&category=cs.LG");
    assert_eq!(ids(&body), ["2612.00001"]);
    let (status, body) = get(&f, "/api/v1/papers/search?q=eviction&category=nope.XX");
    assert_eq!(status, 200);
    assert!(ids(&body).is_empty());
    let (_, body) = get(&f, "/api/v1/papers/search?q=caching&since=2026-12-01");
    let mut got = ids(&body);
    got.sort();
    assert_eq!(got, ["2612.00001", "2612.00002"]);
    let (_, body) = get(&f, "/api/v1/papers/search?q=caching&until=2007-01-01");
    assert_eq!(ids(&body), ["cs/0701001"]);
    // `until` is inclusive of its day.
    let (_, body) = get(
        &f,
        "/api/v1/papers/search?q=eviction&since=2026-12-04&until=2026-12-04",
    );
    assert_eq!(ids(&body), ["2612.00003"]);
}

#[test]
fn no_paper_with_every_term_falls_back_to_any() {
    let f = setup();
    let (status, body) = get(&f, "/api/v1/papers/search?q=raft+eviction");
    assert_eq!(status, 200);
    assert_eq!(body["matched"], "any");
    assert_eq!(body["fts_query"], "\"raft\" OR \"eviction\"");
    let got = ids(&body);
    assert!(got.contains(&"2612.00002".to_string()), "{got:?}");
    assert!(got.contains(&"2612.00001".to_string()), "{got:?}");
}

#[test]
fn fts5_syntax_and_punctuation_in_queries_do_not_error() {
    let f = setup();
    for q in [
        "%22cache%22*",
        "NEAR(cache+eviction)",
        "cache+AND+OR+NOT",
        "title%3Araft",
        "%5Ecache",
        "cache-eviction",
        "%7Bcache%7D+%28",
        "key-value+store%27s",
        "a%22b",
    ] {
        let (status, body) = get(&f, &format!("/api/v1/papers/search?q={q}"));
        assert_eq!(status, 200, "q={q}: {body}");
        assert!(body["hits"].is_array(), "q={q}: {body}");
    }
    let (_, body) = get(&f, "/api/v1/papers/search?q=title%3Araft");
    assert_eq!(ids(&body), ["2612.00002"]);
}

#[test]
fn bad_requests_are_400() {
    let f = setup();
    for q in [
        "",
        "?q=",
        "?q=***+%28%29",
        "?q=cache&k=0",
        "?q=cache&k=101",
        "?q=cache&since=yesterday",
        "?q=cache&sort=new",
    ] {
        let (status, body) = get(&f, &format!("/api/v1/papers/search{q}"));
        assert_eq!(status, 400, "{q}: {body}");
        assert_eq!(body["error"]["code"], "bad_request");
    }
}

#[test]
fn a_harvested_update_is_searchable_at_once() {
    let f = setup();
    let mut db = Db::open(&f.db_path).unwrap();
    db.upsert_record_rows(
        &[researcher::write::RecordRow {
            id: "2612.00002".into(),
            datestamp: "2026-12-06".into(),
            deleted: false,
            submitted: Some("2026-12-03T10:00:00Z".into()),
            latest_version: Some("v2".into()),
            latest_posted: None,
            title: Some("Raft with flexible quorums".into()),
            authors: Some("A. Author".into()),
            abstract_text: Some("Flexible quorums for Raft.".into()),
            comments: None,
            license: None,
            categories: vec!["cs.DC".into()],
        }],
        chrono::Utc::now(),
    )
    .unwrap();
    let (_, body) = get(&f, "/api/v1/papers/search?q=quorums");
    assert_eq!(ids(&body), ["2612.00002"]);
    let (_, body) = get(&f, "/api/v1/papers/search?q=leases");
    assert!(ids(&body).is_empty(), "{body}");
}
