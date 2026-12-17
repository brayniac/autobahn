//! End-to-end HTTP tests for `researcher serve`'s read-only JSON API v1
//! (`/api/v1/health`, `/api/v1/overview`, `/api/v1/day/{date}`,
//! `/api/v1/papers`) and non-regression of `/`, `/day/<date>`, `/papers`,
//! and `/stream`.

use chrono::{Duration, NaiveDate, SecondsFormat, Utc};
use researcher::db::{Db, SCHEMA_VERSION};
use researcher::judge;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::path::{Path, PathBuf};

const MODEL: &str = "test/model";
const POST_FROM: &str = "2026-12-01";

struct Fixture {
    server: Server,
    client: reqwest::blocking::Client,
    db_path: PathBuf,
    profiles_dir: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn get_raw(&self, path: &str) -> reqwest::blocking::Response {
        self.client
            .get(format!("http://{}{path}", self.server.addr()))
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
        server,
        client,
        db_path,
        profiles_dir,
        _dir: dir,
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
        serde_json::json!(["overview", "day", "papers"])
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
        "/api/v1/runs",
        "/api/v1/digest",
        "/api/v1/feedback",
        "/api/v1/papers/2612.00001",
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
    ] {
        let r = f
            .client
            .post(format!("http://{}{path}", f.server.addr()))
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
        .post(format!("http://{}/", f.server.addr()))
        .send()
        .unwrap();
    assert_eq!(post_root.status().as_u16(), 405);
    assert_eq!(post_root.text().unwrap().trim(), "only GET is supported");
}
