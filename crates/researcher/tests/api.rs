//! End-to-end HTTP tests for `researcher serve`'s read-only JSON API v1
//! (`/api/v1/health`, `/api/v1/overview`, `/api/v1/day/{date}`,
//! `/api/v1/papers`, `/api/v1/papers/{*id}`, `/api/v1/digest`,
//! `/api/v1/feedback`) and non-regression of `/`, `/day/<date>`, `/papers`,
//! and `/stream`.

use chrono::{Duration, NaiveDate, SecondsFormat, Utc};
use researcher::db::{Db, SCHEMA_VERSION};
use researcher::judge;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

const MODEL: &str = "test/model";
const POST_FROM: &str = "2026-12-01";
/// Cap concurrent `Server` fixtures in this integration test binary so 8-thread
/// WAL servers stay well under macOS's default `ulimit -n 256`.
const MAX_CONCURRENT_FIXTURES: usize = 4;

static ACTIVE_FIXTURES: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct FixtureSlot;

impl FixtureSlot {
    fn acquire() -> Self {
        let (lock, cvar) = &ACTIVE_FIXTURES;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_CONCURRENT_FIXTURES {
            active = cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        Self
    }
}

impl Drop for FixtureSlot {
    fn drop(&mut self) {
        let (lock, cvar) = &ACTIVE_FIXTURES;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active -= 1;
        cvar.notify_one();
    }
}

struct Fixture {
    server: Option<Server>,
    client: reqwest::blocking::Client,
    db_path: PathBuf,
    profiles_dir: PathBuf,
    _dir: tempfile::TempDir,
    _slot: FixtureSlot,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.stop();
        }
    }
}

impl Fixture {
    fn addr(&self) -> std::net::SocketAddr {
        self.server.as_ref().expect("server active").addr()
    }

    fn get_raw(&self, path: &str) -> reqwest::blocking::Response {
        self.client
            .get(format!("http://{}{path}", self.addr()))
            .send()
            .unwrap_or_else(|e| panic!("GET {path}: {e}"))
    }

    fn get_json(&self, path: &str) -> (u16, Value) {
        let r = self.get_raw(path);
        let status = r.status().as_u16();
        assert_eq!(
            r.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8"),
            "{path} must return JSON content type"
        );
        let body = r.text().unwrap();
        let json: Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("GET {path} invalid JSON ({e}): {body}"));
        assert_eq!(json["api_version"], 1, "{path}: {json}");
        (status, json)
    }

    fn ok_json(&self, path: &str) -> Value {
        let (status, json) = self.get_json(path);
        assert_eq!(status, 200, "GET {path}: {json}");
        json
    }
}

/// Three invented profiles:
/// - `netstack`: autobahn = "NET"
/// - `valuecache`: autobahn = None (tests nullable `"project": null`)
/// - `secretproj`: autobahn = "SECRET" (tests `exclude_projects`)
fn write_profiles(dir: &Path) -> PathBuf {
    let out = dir.join("profiles");
    std::fs::create_dir_all(&out).unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples");
    for name in ["netstack", "valuecache"] {
        std::fs::copy(
            examples.join(format!("{name}.toml")),
            out.join(format!("{name}.toml")),
        )
        .unwrap();
    }
    let secret = std::fs::read_to_string(examples.join("netstack.toml"))
        .unwrap()
        .replace("name = \"netstack\"", "name = \"secretproj\"")
        .replace("autobahn = \"NET\"", "autobahn = \"SECRET\"")
        .replace(
            "title = \"Netstack: a user-space TCP stack for a request-response server\"",
            "title = \"Secretproj: an internal scheduler prototype\"",
        );
    std::fs::write(out.join("secretproj.toml"), secret).unwrap();
    out
}

fn insert_paper(
    c: &Connection,
    id: &str,
    submitted: &str,
    title: &str,
    authors: &str,
    cats: &[&str],
    deleted: bool,
) {
    c.execute(
        "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                             abstract, deleted, harvested_at)
         VALUES (?1, '2026-12-05', ?2, ?3, ?4, ?5, 'Abstract text.', ?6, '2026-12-05T00:00:00Z')",
        params![id, submitted, cats[0], title, authors, deleted as i64],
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

#[allow(clippy::too_many_arguments)]
fn insert_judgement(
    c: &Connection,
    paper_id: &str,
    profile: &str,
    model: &str,
    prompt: &str,
    verdict: &str,
    matches: &[&str],
    summary: &str,
    judged_at: &str,
) {
    c.execute(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                 secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'fallback reason', 1.0, ?7, ?8)",
        params![
            paper_id,
            profile,
            model,
            prompt,
            verdict,
            serde_json::to_string(matches).unwrap(),
            judged_at,
            summary,
        ],
    )
    .unwrap();
}

fn setup() -> Fixture {
    let slot = FixtureSlot::acquire();
    let dir = tempfile::tempdir().unwrap();
    let profiles_dir = write_profiles(dir.path());
    let prompts = judge::load_prompts(&profiles_dir, &[]).unwrap();
    let hash = |name: &str| {
        prompts
            .iter()
            .find(|p| p.profile == name)
            .unwrap()
            .hash
            .clone()
    };
    let h_net = hash("netstack");
    let h_vc = hash("valuecache");
    let h_sec = hash("secretproj");

    let db_path = dir.path().join("r.db");
    drop(Db::open(&db_path).unwrap());
    let c = Connection::open(&db_path).unwrap();

    // 4 visible papers across 3 dates + 1 deleted paper (still counted in all_time.papers_stored).
    insert_paper(
        &c,
        "2612.00001",
        "2026-12-01T12:00:00Z",
        "Alpha Kernel Bypass Networking",
        "Ada Jones",
        &["cs.NI", "cs.OS"],
        false,
    );
    insert_paper(
        &c,
        "2612.00002",
        "2026-12-01T14:00:00Z",
        "Beta Flash Cache Eviction",
        "Wei Chen",
        &["cs.DB", "cs.PF"],
        false,
    );
    insert_paper(
        &c,
        "2612.00003",
        "2026-12-02T09:00:00Z",
        "Gamma Packet Scheduling",
        "Ada Byron",
        &["cs.NI", "cs.LG"],
        false,
    );
    insert_paper(
        &c,
        "2612.00004",
        "2026-11-15T10:00:00Z",
        "Delta Old Paper",
        "Sam Lee",
        &["cs.OS"],
        false,
    );
    insert_paper(
        &c,
        "2612.00009",
        "2026-12-01T16:00:00Z",
        "Deleted Paper",
        "Ghost",
        &["cs.NI"],
        true,
    );

    let now = Utc::now();
    let recent_net = (now - Duration::minutes(4)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let recent_sec = (now - Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let old_ts = "2026-12-01T18:00:00Z";
    let older_ts = "2026-11-16T00:00:00Z";

    // Day 2026-12-01:
    // - 2612.00001: netstack=strong (posted NET-10, feedback relevant then none),
    //               valuecache=none, secretproj=strong (posted SECRET-1, newest recent judgement!)
    insert_judgement(
        &c,
        "2612.00001",
        "netstack",
        MODEL,
        &h_net,
        "strong",
        &["Tail loss on short responses", "Polling cost at light load"],
        "netstack summary 1",
        &recent_net,
    );
    insert_judgement(
        &c,
        "2612.00001",
        "valuecache",
        MODEL,
        &h_vc,
        "none",
        &[],
        "no match",
        old_ts,
    );
    insert_judgement(
        &c,
        "2612.00001",
        "secretproj",
        MODEL,
        &h_sec,
        "strong",
        &["Tail loss on short responses"],
        "secret summary 1",
        &recent_sec,
    );

    // - 2612.00002: netstack=weak (awaiting task), valuecache=strong (no autobahn key -> task_status=none, feedback none-only),
    //               secretproj=none
    insert_judgement(
        &c,
        "2612.00002",
        "netstack",
        MODEL,
        &h_net,
        "weak",
        &["Polling cost at light load"],
        "netstack summary 2",
        old_ts,
    );
    insert_judgement(
        &c,
        "2612.00002",
        "valuecache",
        MODEL,
        &h_vc,
        "strong",
        &["Admission of one-hit items"],
        "valuecache summary 2",
        old_ts,
    );
    insert_judgement(
        &c,
        "2612.00002",
        "secretproj",
        MODEL,
        &h_sec,
        "none",
        &[],
        "secret none 2",
        old_ts,
    );

    // Day 2026-12-02:
    // - 2612.00003: netstack=strong (posted NET-2, feedback relevant then not-relevant),
    //               valuecache=unjudged, secretproj=weak (awaiting task)
    insert_judgement(
        &c,
        "2612.00003",
        "netstack",
        MODEL,
        &h_net,
        "strong",
        &["Tail loss on short responses"],
        "netstack summary 3",
        old_ts,
    );
    insert_judgement(
        &c,
        "2612.00003",
        "secretproj",
        MODEL,
        &h_sec,
        "weak",
        &["Polling cost at light load"],
        "secret summary 3",
        old_ts,
    );

    // Day 2026-11-15 (inside 30d window, outside 7d window ending 2026-12-02):
    // - 2612.00004: valuecache=weak (no task, no feedback), netstack=old prompt (ignored)
    insert_judgement(
        &c,
        "2612.00004",
        "valuecache",
        MODEL,
        &h_vc,
        "weak",
        &["Memory held by expired items"],
        "valuecache summary 4",
        older_ts,
    );
    insert_judgement(
        &c,
        "2612.00004",
        "netstack",
        MODEL,
        "stale_prompt_hash",
        "strong",
        &["Tail loss on short responses"],
        "stale summary",
        older_ts,
    );

    // Also insert a recent judgement for a removed profile (not on disk) to verify
    // exclude_projects activity scoping drops non-visible profiles too.
    insert_judgement(
        &c,
        "2612.00004",
        "removed_secret",
        MODEL,
        "old",
        "none",
        &[],
        "removed",
        &recent_sec,
    );

    // Posted rows:
    // - (2612.00001, netstack) -> NET-10
    // - (2612.00003, netstack) -> NET-2 (for numeric task sort: NET-2 before NET-10)
    // - (2612.00001, secretproj) -> SECRET-1
    for (pid, prof, tref, verdict, prompt) in [
        ("2612.00001", "netstack", "NET-10", "strong", h_net.as_str()),
        ("2612.00003", "netstack", "NET-2", "strong", h_net.as_str()),
        (
            "2612.00001",
            "secretproj",
            "SECRET-1",
            "strong",
            h_sec.as_str(),
        ),
    ] {
        c.execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES (?1, ?2, ?3, 'flag', ?4, ?5, '2026-12-02T10:00:00Z')",
            params![pid, prof, tref, verdict, prompt],
        )
        .unwrap();
    }

    // Feedback rows:
    // - (2612.00001, netstack): earlier relevant + later none -> relevant must win.
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00001', 'netstack', 'alice/lead', 'relevant', 'fits stack', 'NET-10', '2026-12-03T10:00:00Z')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00001', 'netstack', 'bob/lead', 'none', NULL, NULL, '2026-12-04T10:00:00Z')",
        [],
    )
    .unwrap();
    // - (2612.00003, netstack): earlier relevant + later not-relevant -> not-relevant must win.
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00003', 'netstack', 'alice/lead', 'relevant', 'maybe', NULL, '2026-12-03T10:00:00Z')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00003', 'netstack', 'bob/lead', 'not-relevant', 'wrong layer', 'NET-2', '2026-12-04T12:00:00Z')",
        [],
    )
    .unwrap();
    // - (2612.00002, valuecache): only `none` rows -> latest `none` wins.
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00002', 'valuecache', 'early', 'none', NULL, NULL, '2026-12-03T09:00:00Z')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
         VALUES ('2612.00002', 'valuecache', 'later', 'none', 'canceled', NULL, '2026-12-04T09:00:00Z')",
        [],
    )
    .unwrap();

    // Harvest logs: 2026-12-01 is final (D+1..D+4 = Dec 2..5 all refreshed),
    // 2026-12-02 is pending (3 of 4 days final: Dec 3..5).
    for day in ["2026-12-02", "2026-12-03", "2026-12-04", "2026-12-05"] {
        c.execute(
            "INSERT INTO harvests (set_spec, day, records, as_of, attempts, attempted_at)
             VALUES ('cs', ?1, 10, '2026-12-10T00:00:00Z', 1, '2026-12-10T00:00:00Z')",
            params![day],
        )
        .unwrap();
    }
    drop(c);

    let portal = Portal {
        profiles: profiles_dir.clone(),
        model: Some(MODEL.into()),
        post_from: Some(NaiveDate::parse_from_str(POST_FROM, "%Y-%m-%d").unwrap()),
        autobahn_url: Some("https://autobahn.example".into()),
    };
    let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    Fixture {
        server: Some(server),
        client,
        db_path,
        profiles_dir,
        _dir: dir,
        _slot: slot,
    }
}

#[test]
fn health_reports_status_without_model_and_with_profiles_error() {
    let f = setup();
    let h = f.ok_json("/api/v1/health");
    assert_eq!(h["service"], "researcher");
    assert_eq!(h["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(h["schema_version"], SCHEMA_VERSION);
    assert_eq!(h["model"], MODEL);
    assert_eq!(h["profiles_count"], 3);
    assert!(h["profiles_error"].is_null());
    assert_eq!(h["posting_enabled"], true);
    assert_eq!(h["post_from"], POST_FROM);
    assert_eq!(
        h["capabilities"],
        serde_json::json!([
            "overview",
            "day",
            "papers",
            "runs",
            "paper_detail",
            "digest",
            "feedback",
            "paper_search",
            "paper_text"
        ])
    );

    // Unknown param on health returns 400 bad_request.
    let (status, err) = f.get_json("/api/v1/health?foo=1");
    assert_eq!(status, 400);
    assert_eq!(err["error"]["code"], "bad_request");

    // Server with no model: /api/v1/health still 200; other endpoints return 503 no_model.
    let no_model_server = Server::start_with(
        &f.db_path,
        "127.0.0.1:0",
        Some(Portal {
            profiles: f.profiles_dir.clone(),
            model: None,
            post_from: None,
            autobahn_url: None,
        }),
    )
    .unwrap();
    let r = f
        .client
        .get(format!("http://{}/api/v1/health", no_model_server.addr()))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let body: Value = serde_json::from_str(&r.text().unwrap()).unwrap();
    assert!(body["model"].is_null());
    assert_eq!(body["profiles_count"], 3);
    assert!(body["profiles_error"].is_null());
    assert_eq!(body["posting_enabled"], false);
    assert!(body["post_from"].is_null());

    for path in [
        "/api/v1/overview",
        "/api/v1/day/2026-12-01",
        "/api/v1/papers",
        "/api/v1/papers/2612.00001",
        "/api/v1/digest",
    ] {
        let r = f
            .client
            .get(format!("http://{}{path}", no_model_server.addr()))
            .send()
            .unwrap();
        assert_eq!(r.status().as_u16(), 503, "{path}");
        assert!(
            r.headers().get(reqwest::header::RETRY_AFTER).is_none(),
            "{path} no_model must not set Retry-After"
        );
        let body: Value = serde_json::from_str(&r.text().unwrap()).unwrap();
        assert_eq!(body["api_version"], 1);
        assert_eq!(body["error"]["code"], "no_model", "{path}: {body}");
    }
    // /api/v1/feedback and /api/v1/runs do not depend on a judge model and still return 200.
    let fb_no_model = f
        .client
        .get(format!("http://{}/api/v1/feedback", no_model_server.addr()))
        .send()
        .unwrap();
    assert_eq!(fb_no_model.status().as_u16(), 200);
    let fb_body: Value = serde_json::from_str(&fb_no_model.text().unwrap()).unwrap();
    assert_eq!(fb_body["api_version"], 1);
    assert!(fb_body["model"].is_null());

    let runs_no_model = f
        .client
        .get(format!("http://{}/api/v1/runs", no_model_server.addr()))
        .send()
        .unwrap();
    assert_eq!(runs_no_model.status().as_u16(), 200);
    let runs_body: Value = serde_json::from_str(&runs_no_model.text().unwrap()).unwrap();
    assert_eq!(runs_body["api_version"], 1);
    no_model_server.stop();

    // Server with missing profiles directory: /api/v1/health still 200 with profiles_error.
    let bad_dir = f._dir.path().join("no-such-profiles");
    let bad_profiles_server = Server::start_with(
        &f.db_path,
        "127.0.0.1:0",
        Some(Portal {
            profiles: bad_dir,
            model: Some(MODEL.into()),
            post_from: None,
            autobahn_url: None,
        }),
    )
    .unwrap();
    let r = f
        .client
        .get(format!(
            "http://{}/api/v1/health",
            bad_profiles_server.addr()
        ))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let body: Value = serde_json::from_str(&r.text().unwrap()).unwrap();
    assert_eq!(body["profiles_count"], 0);
    assert!(
        body["profiles_error"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{body}"
    );
    bad_profiles_server.stop();
}

#[test]
fn overview_returns_full_contract_every_query_param_and_feedback_priority() {
    let f = setup();
    let ov = f.ok_json("/api/v1/overview?weeks=4&until=2026-12-02");

    assert_eq!(ov["model"], MODEL);
    assert!(ov["generated_at"].as_str().unwrap().ends_with('Z'));

    // Profiles list: nullable project (valuecache has project = null, never "valuecache").
    let profiles = ov["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 3);
    assert_eq!(profiles[0]["name"], "netstack");
    assert_eq!(profiles[0]["project"], "NET");
    assert_eq!(profiles[1]["name"], "secretproj");
    assert_eq!(profiles[1]["project"], "SECRET");
    assert_eq!(profiles[2]["name"], "valuecache");
    assert!(
        profiles[2]["project"].is_null(),
        "unmapped profile must serialize project: null: {}",
        profiles[2]
    );
    assert!(
        profiles[2]["title"]
            .as_str()
            .unwrap()
            .contains("Valuecache")
    );

    // Posting info.
    assert_eq!(ov["posting"]["enabled"], true);
    assert_eq!(ov["posting"]["post_from"], POST_FROM);
    assert!(
        ov["posting"]["rule"]
            .as_str()
            .unwrap()
            .contains("2026-12-01")
    );

    // Activity: 3 recent judgements (netstack + secretproj + removed_secret), rate 0.3/min.
    assert_eq!(ov["activity"]["recent_minutes"], 10);
    assert_eq!(ov["activity"]["recent_judged"], 3);
    assert!((ov["activity"]["rate_per_min"].as_f64().unwrap() - 0.3).abs() < 1e-9);
    assert!(ov["activity"]["latest_judged_at"].is_string());
    // 4 non-deleted papers in window * 3 profiles = 12 expected; 9 judged under current prompts
    // (2612.00001: 3, 2612.00002: 3, 2612.00003: 2, 2612.00004: 1) => 3 remaining.
    assert_eq!(ov["activity"]["remaining_pairs_in_window"], 3);
    assert_eq!(ov["activity"]["eta_seconds"], 600);

    // Totals:
    // 7d (Nov 26..Dec 2): 3 papers (001, 002, 003), 4 strong (net 001, sec 001, vc 002, net 003),
    //                     2 weak (net 002, sec 003), 3 tasks (NET-10, SECRET-1, NET-2).
    assert_eq!(ov["totals"]["days_7"]["papers"], 3);
    assert_eq!(ov["totals"]["days_7"]["strong"], 4);
    assert_eq!(ov["totals"]["days_7"]["weak"], 2);
    assert_eq!(ov["totals"]["days_7"]["tasks"], 3);
    // 30d (Nov 3..Dec 2): 4 papers, +1 weak (vc 004).
    assert_eq!(ov["totals"]["days_30"]["papers"], 4);
    assert_eq!(ov["totals"]["days_30"]["strong"], 4);
    assert_eq!(ov["totals"]["days_30"]["weak"], 3);
    assert_eq!(ov["totals"]["days_30"]["tasks"], 3);
    // all_time: 5 rows stored in papers (including deleted 2612.00009).
    assert_eq!(ov["totals"]["all_time"]["papers_stored"], 5);
    assert_eq!(ov["totals"]["all_time"]["strong"], 4);
    assert_eq!(ov["totals"]["all_time"]["weak"], 3);
    assert_eq!(ov["totals"]["all_time"]["tasks"], 3);

    // Window & days.
    assert_eq!(ov["window"]["from"], "2026-11-05");
    assert_eq!(ov["window"]["until"], "2026-12-02");
    assert_eq!(ov["window"]["weeks"], 4);
    let days = ov["days"].as_array().unwrap();
    assert_eq!(days.len(), 28);
    let dec1 = days.iter().find(|d| d["day"] == "2026-12-01").unwrap();
    assert_eq!(dec1["papers"], 2);
    assert_eq!(dec1["judged_pairs"], 6);
    assert_eq!(dec1["expected_pairs"], 6);
    assert_eq!(dec1["strong"], 3);
    assert_eq!(dec1["weak"], 1);
    assert_eq!(dec1["harvest_state"], "final");
    assert_eq!(dec1["harvest_final_days"], 4);
    assert_eq!(dec1["harvest_required_days"], 4);
    let dec2 = days.iter().find(|d| d["day"] == "2026-12-02").unwrap();
    assert_eq!(dec2["papers"], 1);
    assert_eq!(dec2["judged_pairs"], 2);
    assert_eq!(dec2["expected_pairs"], 3);
    assert_eq!(dec2["harvest_state"], "pending");
    assert_eq!(dec2["harvest_final_days"], 3);
    assert_eq!(dec2["harvest_required_days"], 4);

    // Flags & feedback priority.
    assert_eq!(ov["flags"]["total_matching"], 7);
    assert_eq!(ov["flags"]["page"], 1);
    assert_eq!(ov["flags"]["page_size"], 200);
    assert_eq!(ov["flags"]["total_pages"], 1);
    assert_eq!(ov["flags"]["sort"], "submitted");
    assert_eq!(ov["flags"]["order"], "desc");
    let items = ov["flags"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 7);

    let find_flag = |pid: &str, prof: &str| {
        items
            .iter()
            .find(|x| x["paper_id"] == pid && x["profile"] == prof)
            .unwrap()
    };
    let f1_net = find_flag("2612.00001", "netstack");
    assert_eq!(f1_net["project"], "NET");
    assert_eq!(f1_net["task_ref"], "NET-10");
    assert_eq!(f1_net["task_status"], "posted");
    assert_eq!(f1_net["feedback"]["answer"], "relevant");
    assert_eq!(f1_net["feedback"]["source"], "alice/lead");
    assert_eq!(f1_net["feedback"]["reason"], "fits stack");

    let f3_net = find_flag("2612.00003", "netstack");
    assert_eq!(f3_net["feedback"]["answer"], "not-relevant");
    assert_eq!(f3_net["feedback"]["source"], "bob/lead");
    assert_eq!(f3_net["feedback"]["reason"], "wrong layer");

    let f2_vc = find_flag("2612.00002", "valuecache");
    assert!(f2_vc["project"].is_null());
    assert!(f2_vc["task_ref"].is_null());
    assert_eq!(f2_vc["task_status"], "none");
    assert_eq!(f2_vc["feedback"]["answer"], "none");
    assert_eq!(f2_vc["feedback"]["source"], "later");

    let f2_net = find_flag("2612.00002", "netstack");
    assert_eq!(f2_net["task_status"], "awaiting");
    assert!(f2_net["feedback"].is_null());

    // Query parameter tests:
    // weeks clamp at 156.
    let clamped = f.ok_json("/api/v1/overview?weeks=999&until=2026-12-02");
    assert_eq!(clamped["window"]["weeks"], 156);
    assert_eq!(clamped["days"].as_array().unwrap().len(), 156 * 7);

    // project filter (by key, by profile name, by unmapped profile name).
    let by_key = f.ok_json("/api/v1/overview?project=NET&until=2026-12-02");
    assert_eq!(by_key["flags"]["total_matching"], 3);
    let by_profile = f.ok_json("/api/v1/overview?project=netstack&until=2026-12-02");
    assert_eq!(by_profile["flags"]["total_matching"], 3);
    let by_unmapped = f.ok_json("/api/v1/overview?project=valuecache&until=2026-12-02");
    assert_eq!(by_unmapped["flags"]["total_matching"], 2);
    for item in by_unmapped["flags"]["items"].as_array().unwrap() {
        assert!(item["project"].is_null());
    }

    // verdict, task, q filters.
    assert_eq!(
        f.ok_json("/api/v1/overview?verdict=strong&until=2026-12-02")["flags"]["total_matching"],
        4
    );
    assert_eq!(
        f.ok_json("/api/v1/overview?task=posted&until=2026-12-02")["flags"]["total_matching"],
        3
    );
    assert_eq!(
        f.ok_json("/api/v1/overview?task=awaiting&until=2026-12-02")["flags"]["total_matching"],
        2
    );
    assert_eq!(
        f.ok_json("/api/v1/overview?task=none&until=2026-12-02")["flags"]["total_matching"],
        2
    );
    assert_eq!(
        f.ok_json("/api/v1/overview?q=FLASH+CACHE&until=2026-12-02")["flags"]["total_matching"],
        2
    );

    // Sort by task (NET-2 before NET-10 before SECRET-1 before awaiting before none).
    let by_task = f.ok_json("/api/v1/overview?sort=task&order=asc&until=2026-12-02");
    assert_eq!(by_task["flags"]["sort"], "task");
    assert_eq!(by_task["flags"]["order"], "asc");
    let refs: Vec<Option<&str>> = by_task["flags"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["task_ref"].as_str())
        .collect();
    assert_eq!(
        refs,
        vec![
            Some("NET-2"),
            Some("NET-10"),
            Some("SECRET-1"),
            None,
            None,
            None,
            None
        ]
    );

    // Sort by title ascending and descending.
    let by_title_asc = f.ok_json("/api/v1/overview?sort=title&until=2026-12-02");
    assert_eq!(by_title_asc["flags"]["order"], "asc");
    assert_eq!(
        by_title_asc["flags"]["items"][0]["title"],
        "Alpha Kernel Bypass Networking"
    );
    let by_title_desc = f.ok_json("/api/v1/overview?sort=title&order=desc&until=2026-12-02");
    assert_eq!(
        by_title_desc["flags"]["items"][0]["title"],
        "Gamma Packet Scheduling"
    );

    // Pagination via page_size and page.
    let p1 = f.ok_json("/api/v1/overview?page_size=2&page=1&until=2026-12-02");
    assert_eq!(p1["flags"]["total_matching"], 7);
    assert_eq!(p1["flags"]["page"], 1);
    assert_eq!(p1["flags"]["page_size"], 2);
    assert_eq!(p1["flags"]["total_pages"], 4);
    assert_eq!(p1["flags"]["items"].as_array().unwrap().len(), 2);

    let p4 = f.ok_json("/api/v1/overview?page_size=2&page=4&until=2026-12-02");
    assert_eq!(p4["flags"]["items"].as_array().unwrap().len(), 1);
    let p5 = f.ok_json("/api/v1/overview?page_size=2&page=5&until=2026-12-02");
    assert!(p5["flags"]["items"].as_array().unwrap().is_empty());
}

#[test]
fn overview_exclude_projects_scopes_profiles_totals_days_activity_flags_and_project_filter() {
    let f = setup();
    let baseline = f.ok_json("/api/v1/overview?weeks=4&until=2026-12-02");
    let filtered =
        f.ok_json("/api/v1/overview?weeks=4&until=2026-12-02&exclude_projects=%20secret%20");

    // Profiles drop secretproj, keep netstack and valuecache (project: null).
    let names: Vec<&str> = filtered["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["netstack", "valuecache"]);

    // Activity drops secretproj AND removed_secret: recent_judged goes from 3 to 1,
    // and latest_judged_at moves back from secretproj's timestamp to netstack's timestamp.
    assert_eq!(baseline["activity"]["recent_judged"], 3);
    assert_eq!(filtered["activity"]["recent_judged"], 1);
    assert_ne!(
        baseline["activity"]["latest_judged_at"],
        filtered["activity"]["latest_judged_at"]
    );
    // 4 papers * 2 visible profiles = 8 expected; 6 judged (001:2, 002:2, 003:1, 004:1) => 2 remaining.
    assert_eq!(filtered["activity"]["remaining_pairs_in_window"], 2);

    // Totals: papers unchanged, flags and tasks drop secretproj (1 strong posted + 1 weak awaiting).
    assert_eq!(filtered["totals"]["days_7"]["papers"], 3);
    assert_eq!(filtered["totals"]["days_7"]["strong"], 3);
    assert_eq!(filtered["totals"]["days_7"]["weak"], 1);
    assert_eq!(filtered["totals"]["days_7"]["tasks"], 2);
    assert_eq!(filtered["totals"]["all_time"]["papers_stored"], 5);
    assert_eq!(filtered["totals"]["all_time"]["strong"], 3);
    assert_eq!(filtered["totals"]["all_time"]["weak"], 2);
    assert_eq!(filtered["totals"]["all_time"]["tasks"], 2);

    // Days: expected_pairs uses 2 profiles, judged_pairs/strong/weak omit secretproj, papers unchanged.
    let dec1 = filtered["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["day"] == "2026-12-01")
        .unwrap();
    assert_eq!(dec1["papers"], 2);
    assert_eq!(dec1["expected_pairs"], 4);
    assert_eq!(dec1["judged_pairs"], 4);
    assert_eq!(dec1["strong"], 2);
    assert_eq!(dec1["weak"], 1);

    // Flags drop secretproj before pagination.
    assert_eq!(filtered["flags"]["total_matching"], 5);
    for item in filtered["flags"]["items"].as_array().unwrap() {
        assert_ne!(item["profile"], "secretproj");
        assert_ne!(item["project"], "SECRET");
    }

    // Passing ?project=SECRET (or ?project=secretproj) when SECRET is excluded returns the same
    // 400 bad_request error shape as a nonexistent project key.
    let (s1, e1) = f.get_json("/api/v1/overview?exclude_projects=SECRET&project=SECRET");
    let (s2, e2) = f.get_json("/api/v1/overview?exclude_projects=SECRET&project=secretproj");
    let (s3, e3) = f.get_json("/api/v1/overview?project=NO_SUCH_KEY");
    assert_eq!((s1, s2, s3), (400, 400, 400));
    assert_eq!(e1["error"]["code"], "bad_request");
    assert_eq!(e2["error"]["code"], "bad_request");
    assert_eq!(e3["error"]["code"], "bad_request");
    assert!(
        e1["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is not the autobahn key or the name of any profile")
    );

    // Excluding both NET and SECRET still keeps unmapped valuecache visible.
    let unmapped_only =
        f.ok_json("/api/v1/overview?weeks=4&until=2026-12-02&exclude_projects=net,SECRET");
    let names: Vec<&str> = unmapped_only["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["valuecache"]);
    assert_eq!(unmapped_only["flags"]["total_matching"], 2);
}

#[test]
fn day_endpoint_groups_by_profile_includes_summary_feedback_and_exclude_projects() {
    let f = setup();
    let d = f.ok_json("/api/v1/day/2026-12-01");
    assert_eq!(d["day"], "2026-12-01");
    assert_eq!(d["model"], MODEL);
    assert_eq!(d["profiles_count"], 3);
    assert_eq!(d["activity"]["recent_judged"], 3);
    assert_eq!(d["activity"]["remaining_pairs_in_window"], 0);
    assert!(d["activity"]["eta_seconds"].is_null());

    assert_eq!(d["day_summary"]["papers"], 2);
    assert_eq!(d["day_summary"]["judged_pairs"], 6);
    assert_eq!(d["day_summary"]["expected_pairs"], 6);
    assert_eq!(d["day_summary"]["strong"], 3);
    assert_eq!(d["day_summary"]["weak"], 1);
    assert_eq!(d["day_summary"]["harvest_state"], "final");
    assert_eq!(d["day_summary"]["harvest_final_days"], 4);
    assert_eq!(d["day_summary"]["harvest_required_days"], 4);

    let groups = d["groups"].as_array().unwrap();
    let g_names: Vec<&str> = groups
        .iter()
        .map(|g| g["profile"].as_str().unwrap())
        .collect();
    assert_eq!(g_names, vec!["netstack", "secretproj", "valuecache"]);
    assert_eq!(groups[0]["project"], "NET");
    assert_eq!(groups[1]["project"], "SECRET");
    assert!(groups[2]["project"].is_null());

    // netstack group: strong (001) before weak (002), with task_status and feedback.
    let net_flags = groups[0]["flags"].as_array().unwrap();
    assert_eq!(net_flags.len(), 2);
    assert_eq!(net_flags[0]["paper_id"], "2612.00001");
    assert_eq!(net_flags[0]["verdict"], "strong");
    assert_eq!(net_flags[0]["task_ref"], "NET-10");
    assert_eq!(net_flags[0]["task_status"], "posted");
    assert_eq!(net_flags[0]["feedback"]["answer"], "relevant");
    assert_eq!(net_flags[1]["paper_id"], "2612.00002");
    assert_eq!(net_flags[1]["verdict"], "weak");
    assert_eq!(net_flags[1]["task_status"], "awaiting");
    assert!(net_flags[1]["feedback"].is_null());

    // exclude_projects on /api/v1/day/{date}
    let filtered = f.ok_json("/api/v1/day/2026-12-01?exclude_projects=SECRET");
    assert_eq!(filtered["profiles_count"], 2);
    assert_eq!(filtered["activity"]["recent_judged"], 1);
    assert_eq!(filtered["day_summary"]["expected_pairs"], 4);
    assert_eq!(filtered["day_summary"]["judged_pairs"], 4);
    assert_eq!(filtered["day_summary"]["strong"], 2);
    assert_eq!(filtered["day_summary"]["weak"], 1);
    let g_names: Vec<&str> = filtered["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["profile"].as_str().unwrap())
        .collect();
    assert_eq!(g_names, vec!["netstack", "valuecache"]);

    // Day with unjudged pair reports remaining_pairs_in_window > 0.
    let d2 = f.ok_json("/api/v1/day/2026-12-02");
    assert_eq!(d2["day_summary"]["expected_pairs"], 3);
    assert_eq!(d2["day_summary"]["judged_pairs"], 2);
    assert_eq!(d2["activity"]["remaining_pairs_in_window"], 1);
    assert_eq!(d2["day_summary"]["harvest_state"], "pending");
    assert_eq!(d2["day_summary"]["harvest_final_days"], 3);

    // Empty day returns 200 with empty groups.
    let empty = f.ok_json("/api/v1/day/2026-11-01");
    assert_eq!(empty["day_summary"]["papers"], 0);
    assert!(empty["groups"].as_array().unwrap().is_empty());
}

#[test]
fn papers_endpoint_supports_every_filter_task_ref_batch_and_exclude_projects() {
    let f = setup();
    let res = f.ok_json("/api/v1/papers");
    assert_eq!(res["model"], MODEL);
    assert_eq!(res["page"], 1);
    assert_eq!(res["page_size"], 50);
    assert_eq!(res["has_more"], false);
    assert_eq!(res["category_matched"], true);
    assert_eq!(
        res["categories"],
        serde_json::json!(["cs.DB", "cs.LG", "cs.NI", "cs.OS", "cs.PF"])
    );

    // Deleted paper 2612.00009 is omitted; newest submission first.
    let ids: Vec<&str> = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["2612.00003", "2612.00002", "2612.00001", "2612.00004"]
    );

    // Check 2612.00001: primary_category, other_categories, flagged verdicts with task_ref, none_profiles.
    let p1 = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "2612.00001")
        .unwrap();
    assert_eq!(p1["submitted_day"], "2026-12-01");
    assert_eq!(p1["primary_category"], "cs.NI");
    assert_eq!(p1["other_categories"], serde_json::json!(["cs.OS"]));
    assert_eq!(p1["verdicts"].as_array().unwrap().len(), 2);
    assert_eq!(p1["verdicts"][0]["profile"], "netstack");
    assert_eq!(p1["verdicts"][0]["project"], "NET");
    assert_eq!(p1["verdicts"][0]["verdict"], "strong");
    assert_eq!(p1["verdicts"][0]["task_ref"], "NET-10");
    assert_eq!(p1["verdicts"][1]["profile"], "secretproj");
    assert_eq!(p1["verdicts"][1]["project"], "SECRET");
    assert_eq!(p1["verdicts"][1]["task_ref"], "SECRET-1");
    assert_eq!(p1["none_profiles"], serde_json::json!(["valuecache"]));
    assert_eq!(p1["unjudged_profiles"], serde_json::json!([]));

    // Check 2612.00002: valuecache verdict has project=null and task_ref=null; strong before weak;
    // secretproj is in none_profiles.
    let p2 = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "2612.00002")
        .unwrap();
    assert_eq!(p2["verdicts"][0]["profile"], "valuecache");
    assert!(p2["verdicts"][0]["project"].is_null());
    assert_eq!(p2["verdicts"][0]["verdict"], "strong");
    assert!(p2["verdicts"][0]["task_ref"].is_null());
    assert_eq!(p2["verdicts"][1]["profile"], "netstack");
    assert_eq!(p2["verdicts"][1]["verdict"], "weak");
    assert_eq!(p2["none_profiles"], serde_json::json!(["secretproj"]));

    // Check 2612.00003: valuecache is in unjudged_profiles.
    let p3 = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "2612.00003")
        .unwrap();
    assert_eq!(p3["unjudged_profiles"], serde_json::json!(["valuecache"]));

    // exclude_projects=secret omits secretproj from profiles, verdicts, none_profiles, and unjudged_profiles,
    // while keeping all public papers.
    let ex = f.ok_json("/api/v1/papers?exclude_projects=secret");
    let ex_profiles: Vec<&str> = ex["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(ex_profiles, vec!["netstack", "valuecache"]);
    assert_eq!(ex["items"].as_array().unwrap().len(), 4);
    for item in ex["items"].as_array().unwrap() {
        for v in item["verdicts"].as_array().unwrap() {
            assert_ne!(v["profile"], "secretproj");
        }
        assert!(
            !item["none_profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x == "secretproj")
        );
        assert!(
            !item["unjudged_profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x == "secretproj")
        );
    }
    // On 2612.00002, secretproj was the only entry in none_profiles, so none_profiles is now empty.
    let ex_p2 = ex["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "2612.00002")
        .unwrap();
    assert_eq!(ex_p2["none_profiles"], serde_json::json!([]));

    // Filters: title, author, category (case-insensitive cross-list + unknown), since/until, page_size/page, include_categories=false.
    let by_title = f.ok_json("/api/v1/papers?title=eviction+flash");
    assert_eq!(by_title["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_title["items"][0]["id"], "2612.00002");

    let by_author = f.ok_json("/api/v1/papers?author=ada");
    assert_eq!(by_author["items"].as_array().unwrap().len(), 2);

    let by_cat = f.ok_json("/api/v1/papers?category=CS.lg&include_categories=false");
    assert_eq!(by_cat["category_matched"], true);
    assert_eq!(by_cat["categories"], serde_json::json!([]));
    assert_eq!(by_cat["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_cat["items"][0]["id"], "2612.00003");

    let bad_cat = f.ok_json("/api/v1/papers?category=cs.ZZ&include_categories=false");
    assert_eq!(bad_cat["category_matched"], false);
    assert_eq!(bad_cat["categories"], serde_json::json!([]));
    assert!(bad_cat["items"].as_array().unwrap().is_empty());
    assert_eq!(bad_cat["has_more"], false);

    let by_dates = f.ok_json("/api/v1/papers?since=2026-12-01&until=2026-12-01");
    assert_eq!(by_dates["items"].as_array().unwrap().len(), 2);

    let paged1 = f.ok_json("/api/v1/papers?page_size=2&page=1&include_categories=false");
    assert_eq!(paged1["page"], 1);
    assert_eq!(paged1["page_size"], 2);
    assert_eq!(paged1["has_more"], true);
    assert_eq!(paged1["categories"], serde_json::json!([]));
    assert_eq!(paged1["items"].as_array().unwrap().len(), 2);

    let paged2 = f.ok_json("/api/v1/papers?page_size=2&page=2");
    assert_eq!(paged2["has_more"], false);
    assert_eq!(paged2["items"].as_array().unwrap().len(), 2);
}

#[test]
fn error_responses_and_standalone_non_regression() {
    let f = setup();

    // 400 bad_request across endpoints.
    let long_q = format!("/api/v1/overview?q={}", "a".repeat(201));
    let long_title = format!("/api/v1/papers?title={}", "a".repeat(201));
    for path in [
        "/api/v1/overview?unknown=1",
        "/api/v1/overview?weeks=0",
        "/api/v1/overview?until=0999-12-31",
        "/api/v1/overview?page=0",
        "/api/v1/overview?page_size=0",
        "/api/v1/overview?page_size=201",
        "/api/v1/overview?project=NOPE",
        &long_q,
        "/api/v1/day/not-a-date",
        "/api/v1/day/0999-12-31",
        "/api/v1/day/2026-12-01?bad=1",
        "/api/v1/papers?page_size=0",
        "/api/v1/papers?page_size=101",
        "/api/v1/papers?include_categories=maybe",
        "/api/v1/papers?extra=1",
        &long_title,
    ] {
        let (status, body) = f.get_json(path);
        assert_eq!(status, 400, "{path}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{path}: {body}");
    }

    // 404 unknown_route for unrecognized /api/v1/* paths (distinct from not_found).
    for path in [
        "/api/v1",
        "/api/v1/",
        "/api/v1/nope",
        "/api/v1/runs/extra",
        "/api/v1/papers/",
        "/api/v1/day/",
        "/api/v1/day/2026-12-01/extra",
    ] {
        let (status, body) = f.get_json(path);
        assert_eq!(status, 404, "{path}: {body}");
        assert_eq!(body["error"]["code"], "unknown_route", "{path}: {body}");
    }

    // 405 method_not_allowed on /api/v1/* returns JSON envelope.
    for path in [
        "/api/v1/health",
        "/api/v1/overview",
        "/api/v1/day/2026-12-01",
        "/api/v1/papers",
        "/api/v1/papers/2612.00001",
        "/api/v1/runs",
        "/api/v1/digest",
        "/api/v1/feedback",
    ] {
        let r = f
            .client
            .post(format!("http://{}{path}", f.addr()))
            .send()
            .unwrap();
        assert_eq!(r.status().as_u16(), 405, "{path}");
        assert_eq!(
            r.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        let body: Value = serde_json::from_str(&r.text().unwrap()).unwrap();
        assert_eq!(body["api_version"], 1);
        assert_eq!(body["error"]["code"], "method_not_allowed");
    }

    // Standalone HTML and /stream non-regression.
    for path in ["/", "/days", "/day/2026-12-01", "/papers"] {
        let r = f.get_raw(path);
        assert_eq!(r.status().as_u16(), 200, "{path}");
        assert_eq!(
            r.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        let html = r.text().unwrap();
        assert!(html.contains("<!doctype html>"), "{path}");
    }
    let stream_r = f.get_raw("/stream");
    assert_eq!(stream_r.status().as_u16(), 200);
    assert_eq!(
        stream_r
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/x-ndjson")
    );
    let stream_body = stream_r.text().unwrap();
    let (stream_papers, end) = researcher::stream::decode_page(&stream_body).unwrap();
    assert_eq!(stream_papers.len(), 5);
    assert!(!end.more);

    // Non-API POST still returns plain-text 405.
    let post_root = f
        .client
        .post(format!("http://{}/", f.addr()))
        .send()
        .unwrap();
    assert_eq!(post_root.status().as_u16(), 405);
    assert_eq!(post_root.text().unwrap().trim(), "only GET is supported");
}

#[test]
fn paper_detail_returns_metadata_mirror_verdicts_posted_feedback_old_style_ids_and_scoping() {
    let f = setup();
    let prompts = judge::load_prompts(&f.profiles_dir, &[]).unwrap();
    let h_net = prompts
        .iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash
        .clone();
    let h_vc = prompts
        .iter()
        .find(|p| p.profile == "valuecache")
        .unwrap()
        .hash
        .clone();
    let h_sec = prompts
        .iter()
        .find(|p| p.profile == "secretproj")
        .unwrap()
        .hash
        .clone();

    {
        let c = Connection::open(&f.db_path).unwrap();
        // Enrich 2612.00001 with latest_version, latest_posted, comments, license, mirror PDFs & texts,
        // historical verdicts (older prompt + other model), orphaned profile rows, and feedback.client IP.
        c.execute(
            "UPDATE papers
             SET latest_version = 'v2', latest_posted = '2026-12-03T00:00:00Z',
                 comments = '14 pages, 6 figures',
                 license = 'http://creativecommons.org/licenses/by/4.0/'
             WHERE id = '2612.00001'",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO pdfs (paper_id, version, path, size, generation, fetched_at)
             VALUES ('2612.00001', 2, 'arxiv/pdf/2612/2612.00001v2.pdf', 2200000, 20, '2026-12-03T02:00:00Z'),
                    ('2612.00001', 1, 'arxiv/pdf/2612/2612.00001v1.pdf', 1100000, 10, '2026-12-02T02:00:00Z')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages, extractor, extracted_at)
             VALUES ('2612.00001', 1, 10, 'failed', NULL, NULL, NULL, 'pdftotext 1', '2026-12-02T03:00:00Z'),
                    ('2612.00001', 2, 20, 'ok', 'text/v2.txt', 45000, 14, 'pdftotext 1', '2026-12-03T03:00:00Z')",
            [],
        )
        .unwrap();
        // Historical judgement (older prompt, same model) and other-model judgement (same prompt hash).
        c.execute(
            "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                     secs, judged_at, mechanism)
             VALUES ('2612.00001', 'netstack', ?1, 'old_prompt_hash', 'weak', '[\"Polling cost at light load\"]',
                     'earlier weak reason', 2.5, '2026-12-01T15:00:00Z', NULL),
                    ('2612.00001', 'netstack', 'other/model', ?2, 'strong', '[\"Tail loss on short responses\"]',
                     'other model reason', 3.25, '2026-12-01T20:00:00Z', 'other model mech')",
            params![MODEL, h_net],
        )
        .unwrap();
        // Orphaned/removed profile rows across all three historical tables.
        insert_judgement(
            &c,
            "2612.00001",
            "removed_secret",
            MODEL,
            "removed_prompt",
            "strong",
            &["Leaked"],
            "removed summary",
            "2026-12-02T00:00:00Z",
        );
        c.execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES ('2612.00001', 'removed_secret', 'OLDSEC-9', 'flag', 'strong', 'removed_prompt', '2026-12-02T11:00:00Z')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
             VALUES ('2612.00001', 'removed_secret', 'eve/lead', 'relevant', 'orphan note', 'OLDSEC-9', '192.0.2.99', '2026-12-05T10:00:00Z'),
                    ('2612.00001', 'secretproj', 'carol/lead', 'relevant', 'secret note', 'SECRET-1', '192.0.2.88', '2026-12-05T08:00:00Z'),
                    ('2612.00001', 'valuecache', 'web', 'not-relevant', 'not a cache paper', NULL, '192.0.2.55', '2026-12-05T09:00:00Z')",
            [],
        )
        .unwrap();

        // Old-style arXiv IDs: cs/0701001 and cs.DC/0701001.
        insert_paper(
            &c,
            "cs/0701001",
            "2007-01-02T00:00:00Z",
            "Legacy Archive Paper",
            "C. Old",
            &["cs.OS"],
            false,
        );
        insert_judgement(
            &c,
            "cs/0701001",
            "valuecache",
            MODEL,
            &h_vc,
            "weak",
            &["Admission of one-hit items"],
            "old-style mech",
            "2026-12-02T12:00:00Z",
        );
        insert_paper(
            &c,
            "cs.DC/0701001",
            "2007-01-03T00:00:00Z",
            "Legacy Subcategory Paper",
            "D. Sub",
            &["cs.DC", "cs.NI"],
            false,
        );
        insert_judgement(
            &c,
            "cs.DC/0701001",
            "secretproj",
            MODEL,
            &h_sec,
            "strong",
            &["Tail loss on short responses"],
            "sub secret mech",
            "2026-12-02T13:00:00Z",
        );
    }

    // 1. Full detail on new-style ID 2612.00001.
    let raw = f.get_raw("/api/v1/papers/2612.00001");
    assert_eq!(raw.status().as_u16(), 200);
    let body_text = raw.text().unwrap();
    assert!(
        !body_text.contains("192.0.2.55")
            && !body_text.contains("192.0.2.88")
            && !body_text.contains("192.0.2.99"),
        "feedback.client IP must never be serialized: {body_text}"
    );
    let d: Value = serde_json::from_str(&body_text).unwrap();
    assert_eq!(d["api_version"], 1);
    assert_eq!(d["model"], MODEL);
    assert_eq!(d["paper"]["id"], "2612.00001");
    assert_eq!(d["paper"]["datestamp"], "2026-12-05");
    assert_eq!(d["paper"]["submitted"], "2026-12-01T12:00:00Z");
    assert_eq!(d["paper"]["latest_version"], "v2");
    assert_eq!(d["paper"]["latest_posted"], "2026-12-03T00:00:00Z");
    assert_eq!(d["paper"]["primary_category"], "cs.NI");
    assert_eq!(
        d["paper"]["categories"],
        serde_json::json!(["cs.NI", "cs.OS"])
    );
    assert_eq!(d["paper"]["title"], "Alpha Kernel Bypass Networking");
    assert_eq!(d["paper"]["authors"], "Ada Jones");
    assert_eq!(d["paper"]["abstract_text"], "Abstract text.");
    assert_eq!(d["paper"]["comments"], "14 pages, 6 figures");
    assert_eq!(
        d["paper"]["license"],
        "http://creativecommons.org/licenses/by/4.0/"
    );
    assert_eq!(d["paper"]["deleted"], false);
    assert_eq!(d["paper"]["harvested_at"], "2026-12-05T00:00:00Z");

    // Mirror versions ordered ascending; text_status from highest version (v2 -> ok).
    let versions = d["mirror"]["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["version"], 1);
    assert_eq!(versions[0]["size"], 1100000);
    assert_eq!(versions[1]["version"], 2);
    assert_eq!(versions[1]["size"], 2200000);
    assert_eq!(d["mirror"]["text_status"], "ok");

    // Verdicts: current-prompt first (netstack strong, secretproj strong, valuecache none),
    // followed by historical (other/model 20:00 then old_prompt_hash 15:00). Orphaned removed_secret absent.
    let verdicts = d["verdicts"].as_array().unwrap();
    assert_eq!(verdicts.len(), 5, "{verdicts:#?}");
    assert_eq!(verdicts[0]["profile"], "netstack");
    assert_eq!(verdicts[0]["project"], "NET");
    assert_eq!(verdicts[0]["is_current_prompt"], true);
    assert_eq!(verdicts[0]["verdict"], "strong");
    assert_eq!(verdicts[0]["mechanism"], "netstack summary 1");
    assert_eq!(verdicts[0]["reason"], "fallback reason");
    assert_eq!(verdicts[1]["profile"], "secretproj");
    assert_eq!(verdicts[1]["is_current_prompt"], true);
    assert_eq!(verdicts[2]["profile"], "valuecache");
    assert!(verdicts[2]["project"].is_null());
    assert_eq!(verdicts[2]["is_current_prompt"], true);
    assert_eq!(verdicts[2]["verdict"], "none");
    // Historical verdicts: both is_current_prompt = false, newest judged_at first.
    assert_eq!(verdicts[3]["model"], "other/model");
    assert_eq!(verdicts[3]["is_current_prompt"], false);
    assert_eq!(verdicts[3]["secs"], 3.25);
    assert_eq!(verdicts[4]["prompt"], "old_prompt_hash");
    assert_eq!(verdicts[4]["is_current_prompt"], false);
    assert!(verdicts[4]["mechanism"].is_null());
    assert!(
        verdicts.iter().all(|v| v["profile"] != "removed_secret"),
        "orphaned profile must not leak into verdicts"
    );

    // Posted: netstack + secretproj only (no removed_secret).
    let posted = d["posted"].as_array().unwrap();
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[0]["task_ref"], "NET-10");
    assert_eq!(posted[1]["task_ref"], "SECRET-1");
    assert!(posted.iter().all(|p| p["profile"] != "removed_secret"));

    // Feedback: 4 rows (valuecache web, secretproj, netstack bob/none, netstack alice/relevant);
    // no removed_secret; no `client` key on any row.
    let fb = d["feedback"].as_array().unwrap();
    assert_eq!(fb.len(), 4);
    assert_eq!(fb[0]["profile"], "valuecache");
    assert!(fb[0]["project"].is_null());
    assert_eq!(fb[0]["source"], "web");
    for row in fb {
        assert!(row.get("client").is_none(), "client must be omitted: {row}");
        assert_ne!(row["profile"], "removed_secret");
    }

    // 2. exclude_projects=SECRET strips secretproj (and keeps removed_secret absent) across all three lists.
    let ex = f.ok_json("/api/v1/papers/2612.00001?exclude_projects=secret");
    assert_eq!(ex["verdicts"].as_array().unwrap().len(), 4);
    for v in ex["verdicts"].as_array().unwrap() {
        assert_ne!(v["profile"], "secretproj");
        assert_ne!(v["profile"], "removed_secret");
    }
    let ex_posted = ex["posted"].as_array().unwrap();
    assert_eq!(ex_posted.len(), 1);
    assert_eq!(ex_posted[0]["profile"], "netstack");
    let ex_fb = ex["feedback"].as_array().unwrap();
    assert_eq!(ex_fb.len(), 3);
    for row in ex_fb {
        assert_ne!(row["profile"], "secretproj");
        assert_ne!(row["profile"], "removed_secret");
    }

    // 3. Old-style arXiv IDs (with `/` and subcategory `.` + `/`) + unmirrored + deleted paper.
    let old1 = f.ok_json("/api/v1/papers/cs/0701001");
    assert_eq!(old1["paper"]["id"], "cs/0701001");
    assert!(old1["mirror"]["versions"].as_array().unwrap().is_empty());
    assert!(old1["mirror"]["text_status"].is_null());
    assert_eq!(old1["verdicts"].as_array().unwrap().len(), 1);
    assert_eq!(old1["verdicts"][0]["profile"], "valuecache");
    assert!(old1["verdicts"][0]["project"].is_null());

    let old2 = f.ok_json("/api/v1/papers/cs.DC/0701001?exclude_projects=SECRET");
    assert_eq!(old2["paper"]["id"], "cs.DC/0701001");
    assert_eq!(
        old2["paper"]["categories"],
        serde_json::json!(["cs.DC", "cs.NI"])
    );
    assert!(old2["verdicts"].as_array().unwrap().is_empty());

    let deleted = f.ok_json("/api/v1/papers/2612.00009");
    assert_eq!(deleted["paper"]["deleted"], true);

    // 4. Invalid syntax -> 400 bad_request; unknown valid ID -> 404 not_found (not unknown_route).
    for bad in [
        "/api/v1/papers/2612.00001v1",
        "/api/v1/papers/cs/0701001v2",
        "/api/v1/papers/2612..00001",
        "/api/v1/papers/cs%2F0701001",
        "/api/v1/papers/2612.00001/extra",
        "/api/v1/papers/not-an-id",
        "/api/v1/papers/2612.00001?bad=1",
    ] {
        let (status, body) = f.get_json(bad);
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{bad}: {body}");
    }
    // Send a literal `..` segment over raw TCP (bypassing client-side URL normalization)
    // to verify the server itself rejects path traversal with 400 bad_request.
    {
        use std::io::{Read, Write};
        let mut sock = std::net::TcpStream::connect(f.addr()).unwrap();
        sock.write_all(
            b"GET /api/v1/papers/.. HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
        let mut resp = String::new();
        sock.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 400 "), "{resp}");
        let body_str = resp.split_once("\r\n\r\n").unwrap().1;
        let body: Value = serde_json::from_str(body_str).unwrap();
        assert_eq!(body["api_version"], 1);
        assert_eq!(body["error"]["code"], "bad_request");
    }
    for missing in ["/api/v1/papers/9999.99999", "/api/v1/papers/cs/9999999"] {
        let (status, body) = f.get_json(missing);
        assert_eq!(status, 404, "{missing}: {body}");
        assert_eq!(body["error"]["code"], "not_found", "{missing}: {body}");
    }
}

#[test]
fn digest_endpoint_covers_dates_cap_pending_ordering_and_exclude_projects() {
    let f = setup();
    let prompts = judge::load_prompts(&f.profiles_dir, &[]).unwrap();
    let h_net = prompts
        .iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash
        .clone();
    let h_vc = prompts
        .iter()
        .find(|p| p.profile == "valuecache")
        .unwrap()
        .hash
        .clone();

    {
        let c = Connection::open(&f.db_path).unwrap();
        // Add extra papers for thorough confirmed / unanswered / rejected ordering across verdicts and timestamps.
        for (id, submitted, title) in [
            (
                "2612.00010",
                "2026-12-01T10:00:00Z",
                "Older Confirmed Strong",
            ),
            (
                "2612.00011",
                "2026-12-03T10:00:00Z",
                "Newer Confirmed Strong",
            ),
            ("2612.00012", "2026-12-04T10:00:00Z", "Confirmed Weak"),
            (
                "2612.00013",
                "2026-12-02T10:00:00Z",
                "Unanswered Strong NoneFb",
            ),
            (
                "2612.00014",
                "2026-12-03T12:00:00Z",
                "Unanswered Strong NoFb",
            ),
            ("2612.00015", "2026-12-04T12:00:00Z", "Unanswered Weak"),
            ("2612.00016", "2026-12-05T10:00:00Z", "Rejected Strong"),
            ("2612.00017", "2026-12-05T12:00:00Z", "Rejected Weak"),
            ("2612.00018", "2026-12-05T14:00:00Z", "Pending Null Mech"),
        ] {
            insert_paper(&c, id, submitted, title, "Author X", &["cs.OS"], false);
        }

        // Judgements on the digest-date papers:
        // - 010: netstack strong, current prompt, confirmed relevant
        // - 011: netstack strong, stale prompt (re-judged none under current prompt -> current_prompt=false!)
        // - 012: valuecache weak, current prompt, confirmed relevant
        // - 013: netstack strong, current prompt, none-only feedback (unanswered bucket!)
        // - 014: valuecache strong, current prompt, no feedback (unanswered bucket, newer than 013)
        // - 015: netstack weak, current prompt, no feedback (unanswered bucket)
        // - 016: netstack strong, current prompt, rejected not-relevant
        // - 017: valuecache weak, current prompt, rejected not-relevant
        insert_judgement(
            &c,
            "2612.00010",
            "netstack",
            MODEL,
            &h_net,
            "strong",
            &["Tail loss on short responses"],
            "mech 010",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00011",
            "netstack",
            MODEL,
            "old_digest_prompt",
            "strong",
            &["Tail loss on short responses"],
            "old mech 011",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00011",
            "netstack",
            MODEL,
            &h_net,
            "none",
            &[],
            "rejudged none 011",
            "2026-12-05T02:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00012",
            "valuecache",
            MODEL,
            &h_vc,
            "weak",
            &["Admission of one-hit items"],
            "mech 012",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00013",
            "netstack",
            MODEL,
            &h_net,
            "strong",
            &["Polling cost at light load"],
            "mech 013",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00014",
            "valuecache",
            MODEL,
            &h_vc,
            "strong",
            &["Admission of one-hit items"],
            "mech 014",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00015",
            "netstack",
            MODEL,
            &h_net,
            "weak",
            &["Polling cost at light load"],
            "mech 015",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00016",
            "netstack",
            MODEL,
            &h_net,
            "strong",
            &["Tail loss on short responses"],
            "mech 016",
            "2026-12-05T01:00:00Z",
        );
        insert_judgement(
            &c,
            "2612.00017",
            "valuecache",
            MODEL,
            &h_vc,
            "weak",
            &["Memory held by expired items"],
            "mech 017",
            "2026-12-05T01:00:00Z",
        );
        // Pending flag with NULL mechanism and stale prompt hash + orphaned removed_secret pending flag.
        c.execute(
            "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                     secs, judged_at, mechanism)
             VALUES ('2612.00018', 'netstack', ?1, 'stale_pending_prompt', 'weak', '[\"Polling cost at light load\"]',
                     'pending reason 018', 1.0, '2026-12-05T03:00:00Z', NULL),
                    ('2612.00018', 'removed_secret', ?1, 'orphan_p', 'strong', '[]',
                     'orphan pending', 1.0, '2026-12-05T03:00:00Z', 'orphan mech')",
            params![MODEL],
        )
        .unwrap();

        // Feedback rows for digest ordering.
        for (pid, prof, ans, at) in [
            ("2612.00010", "netstack", "relevant", "2026-12-06T01:00:00Z"),
            ("2612.00011", "netstack", "relevant", "2026-12-06T01:00:00Z"),
            (
                "2612.00012",
                "valuecache",
                "relevant",
                "2026-12-06T01:00:00Z",
            ),
            ("2612.00013", "netstack", "none", "2026-12-06T01:00:00Z"),
            (
                "2612.00016",
                "netstack",
                "not-relevant",
                "2026-12-06T01:00:00Z",
            ),
            (
                "2612.00017",
                "valuecache",
                "not-relevant",
                "2026-12-06T01:00:00Z",
            ),
        ] {
            c.execute(
                "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
                 VALUES (?1, ?2, 'lead', ?3, 'note', NULL, ?4)",
                params![pid, prof, ans, at],
            )
            .unwrap();
        }

        // Put all 8 ordering pairs into digest 2026-12-06, plus one secretproj and one removed_secret row.
        for (pid, prof, verdict) in [
            ("2612.00010", "netstack", "strong"),
            ("2612.00011", "netstack", "strong"),
            ("2612.00012", "valuecache", "weak"),
            ("2612.00013", "netstack", "strong"),
            ("2612.00014", "valuecache", "strong"),
            ("2612.00015", "netstack", "weak"),
            ("2612.00016", "netstack", "strong"),
            ("2612.00017", "valuecache", "weak"),
            ("2612.00001", "secretproj", "strong"),
            ("2612.00001", "removed_secret", "strong"),
        ] {
            c.execute(
                "INSERT INTO digested (paper_id, profile, verdict, digest)
                 VALUES (?1, ?2, ?3, '2026-12-06')",
                params![pid, prof, verdict],
            )
            .unwrap();
        }
        // A digest date (2026-12-07) belonging ONLY to secretproj, and 2026-12-08 ONLY to removed_secret.
        c.execute(
            "INSERT INTO digested (paper_id, profile, verdict, digest)
             VALUES ('2612.00003', 'secretproj', 'weak', '2026-12-07'),
                    ('2612.00004', 'removed_secret', 'strong', '2026-12-08')",
            [],
        )
        .unwrap();
        // Seed 95 older distinct digest dates for netstack to verify the 90-date cap.
        let base_day = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        for i in 0..95 {
            let pid = format!("2606.{:05}", i + 1);
            let day_str = (base_day + Duration::days(i)).to_string();
            c.execute(
                "INSERT INTO digested (paper_id, profile, verdict, digest)
                 VALUES (?1, 'netstack', 'weak', ?2)",
                params![pid, day_str],
            )
            .unwrap();
        }
        // Mark 2612.00001/netstack as already digested as weak on 2026-12-01 (currently strong -> still pending!).
        c.execute(
            "INSERT INTO digested (paper_id, profile, verdict, digest)
             VALUES ('2612.00001', 'netstack', 'weak', '2026-12-01')",
            [],
        )
        .unwrap();
    }

    // 1. Default digest without exclude_projects:
    //    2026-12-08 (removed_secret only) MUST NOT appear; 2026-12-07 (secretproj) is newest.
    //    available_dates is capped at 90 newest distinct dates.
    let def = f.ok_json("/api/v1/digest");
    assert_eq!(def["mode"], "date");
    assert_eq!(def["date"], "2026-12-07");
    let avail = def["available_dates"].as_array().unwrap();
    assert_eq!(avail.len(), 90);
    assert_eq!(avail[0], "2026-12-07");
    assert_eq!(avail[1], "2026-12-06");
    assert!(
        !avail.iter().any(|d| d == "2026-12-08"),
        "removed profile digest date must not appear"
    );

    // 2. With exclude_projects=SECRET: 2026-12-07 disappears and default date becomes 2026-12-06!
    let ex = f.ok_json("/api/v1/digest?exclude_projects=SECRET");
    assert_eq!(ex["mode"], "date");
    assert_eq!(ex["date"], "2026-12-06");
    let ex_avail = ex["available_dates"].as_array().unwrap();
    assert_eq!(ex_avail.len(), 90);
    assert_eq!(ex_avail[0], "2026-12-06");
    assert!(!ex_avail.iter().any(|d| d == "2026-12-07"));

    // Verify exact confirmed -> unanswered -> rejected, strong -> weak, newest submitted first order:
    let items = ex["items"].as_array().unwrap();
    let order: Vec<&str> = items
        .iter()
        .map(|it| it["paper_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        vec![
            "2612.00011", // confirmed, strong, 2026-12-03
            "2612.00010", // confirmed, strong, 2026-12-01
            "2612.00012", // confirmed, weak,   2026-12-04
            "2612.00014", // unanswered (no fb), strong, 2026-12-03
            "2612.00013", // unanswered (none fb), strong, 2026-12-02
            "2612.00015", // unanswered (no fb), weak, 2026-12-04
            "2612.00016", // rejected, strong, 2026-12-05
            "2612.00017", // rejected, weak,   2026-12-05
        ],
        "digest item ordering mismatch: {items:#?}"
    );
    // Check item details: 011 was re-judged none under current prompt so it falls back to digested
    // strong judgement with current_prompt = false; 010 has current_prompt = true; 012 has project = null.
    assert_eq!(items[0]["current_prompt"], false);
    assert_eq!(items[0]["mechanism"], "old mech 011");
    assert_eq!(items[0]["digest_date"], "2026-12-06");
    assert_eq!(items[1]["current_prompt"], true);
    assert_eq!(items[1]["project"], "NET");
    assert_eq!(items[2]["profile"], "valuecache");
    assert!(items[2]["project"].is_null());
    assert_eq!(items[4]["feedback"]["answer"], "none");

    // 3. Project filter + excluded-project rejection parity.
    let only_vc =
        f.ok_json("/api/v1/digest?date=2026-12-06&project=valuecache&exclude_projects=SECRET");
    assert_eq!(only_vc["items"].as_array().unwrap().len(), 3);
    for it in only_vc["items"].as_array().unwrap() {
        assert_eq!(it["profile"], "valuecache");
        assert!(it["project"].is_null());
    }
    let (s1, e1) = f.get_json("/api/v1/digest?exclude_projects=SECRET&project=SECRET");
    let (s2, e2) = f.get_json("/api/v1/digest?project=NO_SUCH_KEY");
    assert_eq!((s1, s2), (400, 400));
    assert_eq!(e1["error"]["code"], "bad_request");
    assert_eq!(e2["error"]["code"], "bad_request");

    // 4. mode=pending: date is null, digest_date is null, includes mechanism + current_prompt,
    //    includes upgraded 2612.00001/netstack (digested weak -> now strong) and 2612.00018 (NULL mech, stale prompt),
    //    omits secretproj and removed_secret.
    let pend = f.ok_json("/api/v1/digest?mode=pending&exclude_projects=SECRET");
    assert_eq!(pend["mode"], "pending");
    assert!(pend["date"].is_null());
    let p_items = pend["items"].as_array().unwrap();
    assert!(!p_items.is_empty());
    for it in p_items {
        assert!(
            it["digest_date"].is_null(),
            "pending item must have digest_date: null: {it}"
        );
        assert_ne!(it["profile"], "secretproj");
        assert_ne!(it["profile"], "removed_secret");
    }
    let p001 = p_items
        .iter()
        .find(|it| it["paper_id"] == "2612.00001" && it["profile"] == "netstack")
        .expect("weak->strong upgraded pair must appear in pending");
    assert_eq!(p001["verdict"], "strong");
    assert_eq!(p001["current_prompt"], true);
    assert_eq!(p001["mechanism"], "netstack summary 1");
    assert_eq!(p001["task_ref"], "NET-10");
    assert_eq!(p001["feedback"]["answer"], "relevant");

    let p018 = p_items
        .iter()
        .find(|it| it["paper_id"] == "2612.00018" && it["profile"] == "netstack")
        .expect("pending pair with NULL mechanism must appear");
    assert!(p018["mechanism"].is_null());
    assert_eq!(p018["current_prompt"], false);
    assert_eq!(p018["reason"], "pending reason 018");

    let empty_date = f.ok_json("/api/v1/digest?date=2026-11-01");
    assert_eq!(empty_date["mode"], "date");
    assert_eq!(empty_date["date"], "2026-11-01");
    assert!(empty_date["items"].as_array().unwrap().is_empty());

    // 5. Validation errors -> 400 bad_request.
    for bad in [
        "/api/v1/digest?mode=pending&date=2026-12-06",
        "/api/v1/digest?mode=invalid",
        "/api/v1/digest?date=0999-12-31",
        "/api/v1/digest?unknown=1",
    ] {
        let (status, body) = f.get_json(bad);
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{bad}: {body}");
    }
}

#[test]
fn feedback_endpoint_computes_precision_recall_reasons_limit_date_bounds_and_exclude_projects() {
    let f = setup();
    let prompts = judge::load_prompts(&f.profiles_dir, &[]).unwrap();
    let h_net = prompts
        .iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash
        .clone();
    let h_vc = prompts
        .iter()
        .find(|p| p.profile == "valuecache")
        .unwrap()
        .hash
        .clone();
    let h_sec = prompts
        .iter()
        .find(|p| p.profile == "secretproj")
        .unwrap()
        .hash
        .clone();

    {
        let c = Connection::open(&f.db_path).unwrap();
        // Add extra papers for feedback scenarios.
        for (id, title) in [
            ("2612.00020", "Weak Flag Relevant"),
            ("2612.00021", "Weak Flag Rejected 1"),
            ("2612.00022", "Weak Flag Rejected 2"),
            ("2612.00023", "Weak Flag None Only"),
            ("2612.00024", "Weak Flag Awaiting"),
            ("2612.00025", "Recall Sample Relevant"),
            ("2612.00026", "Recall Sample Rejected"),
            ("2612.00027", "Failed Null TaskRef"),
        ] {
            insert_paper(
                &c,
                id,
                "2026-12-01T12:00:00Z",
                title,
                "Author Y",
                &["cs.NI"],
                false,
            );
        }

        // Additional posted rows for netstack (setup already has NET-10 strong relevant, NET-2 strong not-relevant):
        // - 020: weak flag -> relevant (2026-12-05)
        // - 021: weak flag -> not-relevant (2026-12-06, reason "outside scope")
        // - 022: weak flag -> not-relevant (2026-12-07, reason NULL)
        // - 023: weak flag -> none only (2026-12-05)
        // - 024: weak flag -> awaiting (no feedback)
        // - 025: sample -> relevant (2026-12-06)
        // - 026: sample -> not-relevant (2026-12-06)
        // - 027: flag with NULL task_ref (must NOT count in posted_flags or awaiting_feedback)
        for (pid, prof, tref, kind, verdict, prompt, posted_at) in [
            (
                "2612.00020",
                "netstack",
                Some("NET-20"),
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-04T10:00:00Z",
            ),
            (
                "2612.00021",
                "netstack",
                Some("NET-21"),
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-05T10:00:00Z",
            ),
            (
                "2612.00022",
                "netstack",
                Some("NET-22"),
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-06T10:00:00Z",
            ),
            (
                "2612.00023",
                "netstack",
                Some("NET-23"),
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-05T10:00:00Z",
            ),
            (
                "2612.00024",
                "netstack",
                Some("NET-24"),
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-06T10:00:00Z",
            ),
            (
                "2612.00025",
                "netstack",
                Some("NET-25"),
                "sample",
                "none",
                h_net.as_str(),
                "2026-12-05T10:00:00Z",
            ),
            (
                "2612.00026",
                "netstack",
                Some("NET-26"),
                "sample",
                "none",
                h_net.as_str(),
                "2026-12-05T10:00:00Z",
            ),
            (
                "2612.00027",
                "netstack",
                None,
                "flag",
                "weak",
                h_net.as_str(),
                "2026-12-05T10:00:00Z",
            ),
            // valuecache (project: null): 1 posted flag answered none-only -> precision must be null!
            (
                "2612.00002",
                "valuecache",
                Some("VC-1"),
                "flag",
                "strong",
                h_vc.as_str(),
                "2026-12-02T10:00:00Z",
            ),
            // secretproj (setup already has SECRET-1): 1 strong relevant -> excluded when exclude_projects=SECRET.
            // removed_secret: 1 strong not-relevant -> always excluded (not a loaded profile).
            (
                "2612.00020",
                "removed_secret",
                Some("OLDSEC-1"),
                "flag",
                "strong",
                "old_p",
                "2026-12-02T10:00:00Z",
            ),
            (
                "2612.00003",
                "secretproj",
                Some("SECRET-2"),
                "flag",
                "weak",
                h_sec.as_str(),
                "2026-12-02T10:00:00Z",
            ),
        ] {
            c.execute(
                "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![pid, prof, tref, kind, verdict, prompt, posted_at],
            )
            .unwrap();
        }

        // Feedback rows:
        // Include a same-second tie on 2612.00020 (relevant after not-relevant at the exact same
        // timestamp -> later rowid wins, keeping 2612.00020 relevant).
        c.execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
             VALUES ('2612.00020', 'netstack', 'alice/lead', 'not-relevant', 'retracted', NULL, '2026-12-05T10:00:00Z')",
            [],
        )
        .unwrap();
        for (pid, prof, src, ans, reason, tref, at) in [
            (
                "2612.00020",
                "netstack",
                "alice/lead",
                "relevant",
                Some("useful"),
                Some("NET-20"),
                "2026-12-05T10:00:00Z",
            ),
            (
                "2612.00021",
                "netstack",
                "bob/lead",
                "not-relevant",
                Some("outside scope"),
                Some("NET-21"),
                "2026-12-06T10:00:00Z",
            ),
            (
                "2612.00022",
                "netstack",
                "carol/lead",
                "not-relevant",
                None,
                Some("NET-22"),
                "2026-12-07T10:00:00Z",
            ),
            (
                "2612.00023",
                "netstack",
                "missing",
                "none",
                None,
                Some("NET-23"),
                "2026-12-05T12:00:00Z",
            ),
            (
                "2612.00025",
                "netstack",
                "alice/lead",
                "relevant",
                Some("missed paper"),
                Some("NET-25"),
                "2026-12-06T11:00:00Z",
            ),
            (
                "2612.00026",
                "netstack",
                "bob/lead",
                "not-relevant",
                Some("good reject"),
                Some("NET-26"),
                "2026-12-06T12:00:00Z",
            ),
            (
                "2612.00001",
                "secretproj",
                "sec/lead",
                "relevant",
                Some("secret hit"),
                Some("SECRET-1"),
                "2026-12-05T08:00:00Z",
            ),
            (
                "2612.00003",
                "secretproj",
                "sec/lead",
                "not-relevant",
                Some("secret miss"),
                Some("SECRET-2"),
                "2026-12-05T09:00:00Z",
            ),
            (
                "2612.00020",
                "removed_secret",
                "eve/lead",
                "not-relevant",
                Some("orphan reject"),
                Some("OLDSEC-1"),
                "2026-12-06T09:00:00Z",
            ),
        ] {
            c.execute(
                "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, answered_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![pid, prof, src, ans, reason, tref, at],
            )
            .unwrap();
        }
    }

    // 1. Full stats with exclude_projects=SECRET and reasons_limit=2.
    let res = f.ok_json("/api/v1/feedback?exclude_projects=SECRET&reasons_limit=2");
    assert_eq!(res["model"], MODEL);
    let by_profile = res["by_profile"].as_array().unwrap();
    let prof_names: Vec<&str> = by_profile
        .iter()
        .map(|p| p["profile"].as_str().unwrap())
        .collect();
    assert_eq!(prof_names, vec!["netstack", "valuecache"]);

    // netstack:
    // posted_flags = 7 (NET-10, NET-2, NET-20..24; NET-27 has NULL task_ref, NET-25/26 are samples)
    // strong: 1 relevant (NET-10, even with later `none`), 1 not-relevant (NET-2, later not-relevant beat relevant) -> strong_precision = 0.5
    // weak: 1 relevant (NET-20), 2 not-relevant (NET-21, NET-22) -> weak_precision = 1/3
    // answered_none = 1 (NET-23), awaiting_feedback = 1 (NET-24)
    // overall_precision = 2 / (2 + 3) = 0.4 (excludes `none`!)
    // recall_samples: 2 posted, 1 relevant, 1 not-relevant
    let net = &by_profile[0];
    assert_eq!(net["profile"], "netstack");
    assert_eq!(net["project"], "NET");
    assert_eq!(net["posted_flags"], 7);
    assert_eq!(net["answered_relevant"], 2);
    assert_eq!(net["answered_not_relevant"], 3);
    assert_eq!(net["answered_none"], 1);
    assert_eq!(net["awaiting_feedback"], 1);
    assert_eq!(net["strong_relevant"], 1);
    assert_eq!(net["strong_not_relevant"], 1);
    assert!((net["strong_precision"].as_f64().unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(net["weak_relevant"], 1);
    assert_eq!(net["weak_not_relevant"], 2);
    assert!((net["weak_precision"].as_f64().unwrap() - (1.0 / 3.0)).abs() < 1e-9);
    assert!((net["overall_precision"].as_f64().unwrap() - 0.4).abs() < 1e-9);
    assert_eq!(net["recall_samples_posted"], 2);
    assert_eq!(net["recall_samples_relevant"], 1);
    assert_eq!(net["recall_samples_not_relevant"], 1);

    // valuecache: project = null, 1 posted flag answered `none` only -> all precisions null!
    let vc = &by_profile[1];
    assert_eq!(vc["profile"], "valuecache");
    assert!(vc["project"].is_null());
    assert_eq!(vc["posted_flags"], 1);
    assert_eq!(vc["answered_relevant"], 0);
    assert_eq!(vc["answered_not_relevant"], 0);
    assert_eq!(vc["answered_none"], 1);
    assert_eq!(vc["awaiting_feedback"], 0);
    assert!(vc["strong_precision"].is_null());
    assert!(vc["weak_precision"].is_null());
    assert!(vc["overall_precision"].is_null());

    // Totals match sum of visible profiles (no secretproj, no removed_secret).
    assert_eq!(res["totals"]["posted_flags"], 8);
    assert_eq!(res["totals"]["answered_relevant"], 2);
    assert_eq!(res["totals"]["answered_not_relevant"], 3);
    assert_eq!(res["totals"]["answered_none"], 2);
    assert_eq!(res["totals"]["awaiting_feedback"], 1);
    assert!((res["totals"]["overall_precision"].as_f64().unwrap() - 0.4).abs() < 1e-9);
    assert_eq!(res["totals"]["recall_samples_posted"], 2);
    assert_eq!(res["totals"]["recall_samples_relevant"], 1);
    assert_eq!(res["totals"]["recall_samples_not_relevant"], 1);

    // not_relevant_reasons: only netstack (valuecache has 0, secretproj excluded, removed_secret omitted).
    // total = 3, capped to reasons_limit = 2, newest answered_at first (NET-22 12-07, then NET-21 12-06).
    let reasons = res["not_relevant_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0]["profile"], "netstack");
    assert_eq!(reasons[0]["project"], "NET");
    assert_eq!(reasons[0]["total"], 3);
    let r_items = reasons[0]["items"].as_array().unwrap();
    assert_eq!(r_items.len(), 2);
    assert_eq!(r_items[0]["paper_id"], "2612.00022");
    assert_eq!(r_items[0]["title"], "Weak Flag Rejected 2");
    assert_eq!(r_items[0]["verdict"], "weak");
    assert!(r_items[0]["reason"].is_null());
    assert_eq!(r_items[0]["source"], "carol/lead");
    assert_eq!(r_items[0]["task_ref"], "NET-22");
    assert_eq!(r_items[1]["paper_id"], "2612.00021");
    assert_eq!(r_items[1]["reason"], "outside scope");

    // 2. Without exclude_projects: secretproj is included (micro-averaged precision in totals),
    //    while orphaned removed_secret is still excluded!
    let all_fb = f.ok_json("/api/v1/feedback");
    assert_eq!(all_fb["by_profile"].as_array().unwrap().len(), 3);
    assert!(
        all_fb["by_profile"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["profile"] != "removed_secret")
    );
    // totals: 3 relevant (2 net + 1 sec), 4 not-relevant (3 net + 1 sec) -> 3/7.
    assert_eq!(all_fb["totals"]["answered_relevant"], 3);
    assert_eq!(all_fb["totals"]["answered_not_relevant"], 4);
    assert!((all_fb["totals"]["overall_precision"].as_f64().unwrap() - (3.0 / 7.0)).abs() < 1e-9);

    // 3. Date bounds (`since` / `until`) scope posted_at and answered_at.
    let bounded = f.ok_json(
        "/api/v1/feedback?since=2026-12-05&until=2026-12-06&project=NET&exclude_projects=SECRET",
    );
    assert_eq!(bounded["by_profile"].as_array().unwrap().len(), 1);
    let b_net = &bounded["by_profile"][0];
    // posted_at in [12-05, 12-06]: flags NET-21, NET-22, NET-23, NET-24 -> 4 posted_flags, 1 awaiting (NET-24);
    // samples NET-25, NET-26 -> 2 recall_samples_posted.
    assert_eq!(b_net["posted_flags"], 4);
    assert_eq!(b_net["awaiting_feedback"], 1);
    assert_eq!(b_net["recall_samples_posted"], 2);
    // answered_at in [12-05, 12-06]: flags NET-20 (relevant 12-05), NET-21 (not-relevant 12-06), NET-23 (none 12-05)
    // (NET-22 is 12-07 outside until; NET-10/NET-2 are 12-03/12-04 outside since).
    assert_eq!(b_net["answered_relevant"], 1);
    assert_eq!(b_net["answered_not_relevant"], 1);
    assert_eq!(b_net["answered_none"], 1);
    assert!((b_net["overall_precision"].as_f64().unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(b_net["recall_samples_relevant"], 1);
    assert_eq!(b_net["recall_samples_not_relevant"], 1);
    assert_eq!(bounded["not_relevant_reasons"][0]["total"], 1);

    // 4. Excluded project filter parity and bad params -> 400 bad_request.
    let (s1, e1) = f.get_json("/api/v1/feedback?exclude_projects=SECRET&project=SECRET");
    let (s2, e2) = f.get_json("/api/v1/feedback?project=NO_SUCH_KEY");
    assert_eq!((s1, s2), (400, 400));
    assert_eq!(e1["error"]["code"], "bad_request");
    assert_eq!(e2["error"]["code"], "bad_request");
    for bad in [
        "/api/v1/feedback?reasons_limit=0",
        "/api/v1/feedback?reasons_limit=201",
        "/api/v1/feedback?reasons_limit=",
        "/api/v1/feedback?since=bad",
        "/api/v1/feedback?until=0999-12-31",
        "/api/v1/feedback?extra=1",
    ] {
        let (status, body) = f.get_json(bad);
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{bad}: {body}");
    }
}

#[test]
fn runs_endpoint_returns_slots_stale_abandonment_userinfo_stripping_and_fast_mirror_summary() {
    let f = setup();

    // 1. Empty runs + empty pdfs/gcs_objects -> mirror is null, slots empty.
    let empty = f.ok_json("/api/v1/runs");
    assert_eq!(empty["api_version"], 1);
    assert!(empty["judge"]["current"].is_null());
    assert!(empty["judge"]["last"].is_null());
    assert!(empty["daily"]["current"].is_null());
    assert!(empty["daily"]["last"].is_null());
    assert_eq!(empty["recent"].as_array().unwrap().len(), 0);
    assert!(empty["mirror"].is_null());

    // 2. Seed finished, stale-abandoned, and active runs + mirror tables directly.
    let now = chrono::Utc::now();
    let fmt = |d: chrono::Duration| (now - d).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let conn = Connection::open(&f.db_path).unwrap();
    // Finished judge run (#1) with raw credentials in SQLite to verify read-side stripping too.
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('judge', ?1, ?2, ?2, 100, 100, 'http://bob:topsecret@127.0.0.1:8090/v1', 'ok')",
        params![
            fmt(chrono::Duration::hours(4)),
            fmt(chrono::Duration::hours(3))
        ],
    )
    .unwrap();
    // Stale unfinished judge run (#2, updated 45 min ago > 30 min threshold) -> abandoned, not current.
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('judge', ?1, NULL, ?2, 40, 200, 'http://alice:pw@127.0.0.1:8090/v1', 'running')",
        params![
            fmt(chrono::Duration::minutes(50)),
            fmt(chrono::Duration::minutes(45))
        ],
    )
    .unwrap();
    // Finished daily run (#3) and active daily run (#4, updated 2 h ago < 6 h threshold).
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('daily', ?1, ?2, ?2, NULL, NULL, NULL, 'ok')",
        params![
            fmt(chrono::Duration::hours(26)),
            fmt(chrono::Duration::hours(25))
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('daily', ?1, NULL, ?2, NULL, NULL, NULL, 'running')",
        params![
            fmt(chrono::Duration::hours(2)),
            fmt(chrono::Duration::hours(2))
        ],
    )
    .unwrap();
    // Mirror run (#5) + pdfs/texts rows whose paper_id is NOT in `papers` (proves mirror::wanted is not called).
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('mirror', ?1, ?2, ?2, 2, 430000, NULL, 'ok')",
        params![
            fmt(chrono::Duration::hours(1)),
            fmt(chrono::Duration::minutes(55))
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO pdfs (paper_id, version, path, size, generation, fetched_at)
         VALUES ('9999.00001', 1, 'a.pdf', 1000000, 1, '2026-12-16T01:00:00Z'),
                ('9999.00002', 1, 'b.pdf', 2500000, 1, '2026-12-16T01:01:00Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages, extractor, extracted_at)
         VALUES ('9999.00001', 1, 1, 'ok', 'a.txt', 500, 3, 'pdftotext', '2026-12-16T02:00:00Z'),
                ('9999.00002', 1, 1, 'empty', 'b.txt', 10, 1, 'pdftotext', '2026-12-16T02:01:00Z'),
                ('9999.00003', 1, 1, 'failed', NULL, NULL, NULL, 'pdftotext', '2026-12-16T02:02:00Z')",
        [],
    )
    .unwrap();
    drop(conn);

    let r = f.ok_json("/api/v1/runs");
    assert_eq!(r["api_version"], 1);
    // Judge: stale run #2 is abandoned (not current) and becomes last, with credentials stripped.
    assert!(
        r["judge"]["current"].is_null(),
        "stale judge must not be current: {r}"
    );
    assert_eq!(r["judge"]["last"]["status"], "abandoned");
    assert_eq!(r["judge"]["last"]["done"], 40);
    assert_eq!(r["judge"]["last"]["total"], 200);
    assert_eq!(r["judge"]["last"]["url"], "http://127.0.0.1:8090/v1");
    assert!(!r.to_string().contains("topsecret"));
    assert!(!r.to_string().contains("alice:pw"));

    // Daily: active run #4 is current, previous run #3 is last.
    assert_eq!(r["daily"]["current"]["status"], "running");
    assert_eq!(r["daily"]["last"]["status"], "ok");

    // Recent: all 5 rows newest first.
    let recent = r["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 5);
    assert_eq!(recent[0]["kind"], "mirror");

    // Mirror fast summary: aggregates on pdfs/texts + latest mirror run row.
    assert_eq!(r["mirror"]["pdfs_stored"], 2);
    assert_eq!(r["mirror"]["pdfs_bytes"], 3_500_000);
    assert_eq!(r["mirror"]["texts_ok"], 1);
    assert_eq!(r["mirror"]["texts_empty"], 1);
    assert_eq!(r["mirror"]["texts_failed"], 1);
    assert_eq!(r["mirror"]["last_target_wanted"], 430_000);
    assert!(r["mirror"]["last_run_at"].as_str().unwrap().ends_with('Z'));

    // 3. Query filtering: kind + limit.
    let judge_only = f.ok_json("/api/v1/runs?kind=judge&limit=1");
    let j_recent = judge_only["recent"].as_array().unwrap();
    assert_eq!(j_recent.len(), 1);
    assert_eq!(j_recent[0]["kind"], "judge");
    assert_eq!(j_recent[0]["status"], "abandoned");

    // 4. Invalid query parameters -> 400 bad_request.
    for bad in [
        "/api/v1/runs?limit=0",
        "/api/v1/runs?limit=101",
        "/api/v1/runs?limit=",
        "/api/v1/runs?kind=bogus",
        "/api/v1/runs?extra=1",
    ] {
        let (status, body) = f.get_json(bad);
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "bad_request", "{bad}: {body}");
    }
}

#[test]
fn cli_run_start_and_finish_round_trip_through_api_v1_runs() {
    let f = setup();
    let bin = env!("CARGO_BIN_EXE_researcher");

    let start_out = std::process::Command::new(bin)
        .args([
            "--db",
            f.db_path.to_str().unwrap(),
            "run",
            "start",
            "daily",
            "--url",
            "http://alice:secret@127.0.0.1:8090/v1",
        ])
        .output()
        .unwrap();
    assert!(
        start_out.status.success(),
        "run start failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    let id_str = String::from_utf8(start_out.stdout)
        .unwrap()
        .trim()
        .to_string();
    let id: i64 = id_str.parse().expect("run start must print integer id");

    let running = f.ok_json("/api/v1/runs");
    assert_eq!(running["daily"]["current"]["id"], id);
    assert_eq!(running["daily"]["current"]["status"], "running");
    assert_eq!(
        running["daily"]["current"]["url"],
        "http://127.0.0.1:8090/v1"
    );
    assert!(!running.to_string().contains("secret"));

    let finish_out = std::process::Command::new(bin)
        .args([
            "--db",
            f.db_path.to_str().unwrap(),
            "run",
            "finish",
            &id_str,
            "--status",
            "ok",
        ])
        .output()
        .unwrap();
    assert!(
        finish_out.status.success(),
        "run finish failed: {}",
        String::from_utf8_lossy(&finish_out.stderr)
    );

    let finished = f.ok_json("/api/v1/runs");
    assert!(finished["daily"]["current"].is_null());
    assert_eq!(finished["daily"]["last"]["id"], id);
    assert_eq!(finished["daily"]["last"]["status"], "ok");
    assert!(finished["daily"]["last"]["finished_at"].is_string());

    // Finishing a non-existent run id exits non-zero.
    let bad_finish = std::process::Command::new(bin)
        .args([
            "--db",
            f.db_path.to_str().unwrap(),
            "run",
            "finish",
            "999999",
            "--status",
            "ok",
        ])
        .output()
        .unwrap();
    assert!(!bad_finish.status.success());
}

/// A fixture value, not a deployed token.
const FIXTURE_TOKEN: &str = "fixture-api-token";

/// Every `/api/v1` route but health, with one path each.
const TOKEN_ROUTES: &[&str] = &[
    "/api/v1/overview",
    "/api/v1/day/2026-12-01",
    "/api/v1/papers",
    "/api/v1/papers/search?q=kernel",
    "/api/v1/papers/2612.00001",
    "/api/v1/papers/2612.00001/text",
    "/api/v1/runs",
    "/api/v1/digest",
    "/api/v1/feedback",
    "/api/v1/nope",
    "/api/v1",
];

fn token_server(f: &Fixture, token: Option<&str>) -> Server {
    Server::start_with_token(
        &f.db_path,
        "127.0.0.1:0",
        Some(Portal {
            profiles: f.profiles_dir.clone(),
            model: Some(MODEL.into()),
            post_from: None,
            autobahn_url: None,
        }),
        None,
        token.map(str::to_string),
    )
    .unwrap()
}

fn get_with(
    f: &Fixture,
    server: &Server,
    path: &str,
    auth: Option<&str>,
) -> (u16, Option<String>, Value) {
    let mut req = f.client.get(format!("http://{}{path}", server.addr()));
    if let Some(a) = auth {
        req = req.header(reqwest::header::AUTHORIZATION, a);
    }
    let r = req.send().unwrap();
    let status = r.status().as_u16();
    let www = r
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .map(|v| v.to_str().unwrap().to_string());
    let body = r.text().unwrap();
    let json = serde_json::from_str(&body).unwrap_or(Value::Null);
    (status, www, json)
}

#[test]
fn with_a_token_every_api_route_but_health_needs_the_bearer() {
    let f = setup();
    let server = token_server(&f, Some(FIXTURE_TOKEN));
    let good = format!("Bearer {FIXTURE_TOKEN}");
    let lower = format!("bearer {FIXTURE_TOKEN}");
    let wrong = format!("Bearer {FIXTURE_TOKEN}x");
    let short = format!("Bearer {}", &FIXTURE_TOKEN[1..]);
    let basic = format!("Basic {FIXTURE_TOKEN}");
    for path in TOKEN_ROUTES {
        for auth in [
            None,
            Some(wrong.as_str()),
            Some(short.as_str()),
            Some(basic.as_str()),
        ] {
            let (status, www, json) = get_with(&f, &server, path, auth);
            assert_eq!(status, 401, "{path} with {auth:?}: {json}");
            assert_eq!(www.as_deref(), Some("Bearer"), "{path}");
            assert_eq!(json["error"]["code"], "unauthorized", "{path}");
            assert!(
                !json.to_string().contains(FIXTURE_TOKEN),
                "{path}: the 401 must not echo a token: {json}"
            );
        }
        for auth in [good.as_str(), lower.as_str()] {
            let (status, _, json) = get_with(&f, &server, path, Some(auth));
            assert_ne!(status, 401, "{path} with the token: {json}");
        }
    }
    // The token is checked before the method.
    let r = f
        .client
        .post(format!("http://{}/api/v1/overview", server.addr()))
        .send()
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    // Health, /stream and the HTML pages stay tokenless.
    for path in ["/api/v1/health", "/stream", "/", "/papers"] {
        let (status, _, _) = get_with(&f, &server, path, None);
        assert_eq!(status, 200, "{path} without a token");
    }
    let (status, _, json) = get_with(&f, &server, "/api/v1/overview", Some(&good));
    assert_eq!(status, 200, "{json}");
    server.stop();
}

#[test]
fn without_a_token_the_api_stays_open() {
    let f = setup();
    let server = token_server(&f, None);
    let stray = format!("Bearer {FIXTURE_TOKEN}");
    for path in TOKEN_ROUTES {
        for auth in [None, Some(stray.as_str())] {
            let (status, _, json) = get_with(&f, &server, path, auth);
            assert_ne!(status, 401, "{path} with {auth:?}: {json}");
        }
    }
    let (status, _, json) = get_with(&f, &server, "/api/v1/overview", None);
    assert_eq!(status, 200, "{json}");
    server.stop();
}
