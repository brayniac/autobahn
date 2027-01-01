//! Cross-crate contract tests between `researcher::stream::Server`'s
//! `/api/v1/*` JSON API and `autobahn_server`'s `ResearchClient` + `/research*`
//! web UI routes (`docs/research-portal.md` Sections 2.1 and 6 item 2).
//!
//! Includes mixed-version compatibility fixtures (older payloads omitting
//! optional fields, and newer payloads with extra unknown fields and novel
//! open-vocabulary string values).

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

use std::path::{Path, PathBuf};

use autobahn_server::api;
use autobahn_server::service::{ActorSettings, NewTask, Service};
use autobahn_server::web::research_client::{
    DayWire, DigestQuery, DigestWire, FeedbackQuery, FeedbackWire, HealthWire, OverviewQuery,
    OverviewWire, PaperDetailWire, PapersQuery, PapersWire, ResearchClient, ResearchError,
    RunsQuery, RunsWire,
};
use chrono::NaiveDate;
use researcher::db::Db;
use researcher::judge;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const MODEL: &str = "example/model-7b";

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

fn seed_researcher_db(dir: &Path) -> (PathBuf, PathBuf) {
    let db_path = dir.join("researcher.db");
    Db::open(&db_path).unwrap();
    let profiles_dir = write_profiles(dir);
    let prompts = judge::load_prompts(&profiles_dir, &[]).unwrap();
    let hash_of = |name: &str| {
        prompts
            .iter()
            .find(|p| p.profile == name)
            .unwrap()
            .hash
            .clone()
    };

    let c = Connection::open(&db_path).unwrap();
    for (id, submitted, title, cat) in [
        (
            "2612.00001",
            "2026-12-16T01:00:00Z",
            "Zero-Copy Packet Framing",
            "cs.NI",
        ),
        (
            "cs/0701001",
            "2026-12-16T02:00:00Z",
            "Adaptive Slab Eviction",
            "cs.OS",
        ),
        (
            "2612.00002",
            "2026-12-15T01:00:00Z",
            "Internal Scheduler Tuning",
            "cs.DC",
        ),
    ] {
        c.execute(
            "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                                 abstract, deleted, harvested_at)
             VALUES (?1, '2026-12-16', ?2, ?3, ?4, 'A. One, B. Two', 'Synthetic abstract.', 0, '2026-12-16T00:00:00Z')",
            params![id, submitted, cat, title],
        )
        .unwrap();
        c.execute(
            "INSERT INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, 1)",
            params![id, cat],
        )
        .unwrap();
    }

    for (paper, profile, verdict, summary) in [
        ("2612.00001", "netstack", "strong", "Avoids RX ring copies."),
        ("2612.00001", "valuecache", "none", "Unrelated to caches."),
        ("2612.00001", "secretproj", "none", "Unrelated to secret."),
        ("cs/0701001", "valuecache", "weak", "Learns slab weights."),
        ("2612.00002", "secretproj", "strong", "Hidden finding."),
    ] {
        c.execute(
            "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason, mechanism, secs, judged_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '[\"Core\"]', ?6, ?6, 1.2, '2026-12-16T03:00:00Z')",
            params![paper, profile, MODEL, hash_of(profile), verdict, summary],
        )
        .unwrap();
    }

    // Historical verdict (older prompt) on 2612.00001 and mirror metadata for paper detail
    c.execute(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason, mechanism, secs, judged_at)
         VALUES ('2612.00001', 'netstack', ?1, 'oldprompt0000000', 'weak', '[\"Legacy\"]', 'Older prompt reason.', 'Older mech.', 0.8, '2026-12-15T03:00:00Z')",
        params![MODEL],
    )
    .unwrap();
    c.execute(
        "INSERT INTO pdfs (paper_id, version, path, size, generation, fetched_at)
         VALUES ('2612.00001', 1, 'pdf/2612/2612.00001v1.pdf', 102400, 1, '2026-12-16T05:00:00Z')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages, extractor, extracted_at)
         VALUES ('2612.00001', 1, 1, 'ok', 'txt/2612/2612.00001v1.txt', 4200, 10, 'pdftotext', '2026-12-16T05:05:00Z')",
        [],
    )
    .unwrap();

    // Digested rows for 2026-12-16 (2612.00001 confirmed, cs/0701001 left pending undigested,
    // 2612.00002 hidden secretproj)
    c.execute(
        "INSERT INTO digested (paper_id, profile, verdict, digest)
         VALUES ('2612.00001', 'netstack', 'strong', '2026-12-16')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO digested (paper_id, profile, verdict, digest)
         VALUES ('2612.00002', 'secretproj', 'strong', '2026-12-16')",
        [],
    )
    .unwrap();

    c.execute(
        "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
         VALUES ('2612.00001', 'netstack', 'NET-1', 'flag', 'strong', ?1, '2026-12-16T03:05:00Z')",
        params![hash_of("netstack")],
    )
    .unwrap();
    c.execute(
        "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
         VALUES ('cs/0701001', 'valuecache', 'NET-2', 'flag', 'weak', ?1, '2026-12-16T03:06:00Z')",
        params![hash_of("valuecache")],
    )
    .unwrap();
    c.execute(
        "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
         VALUES ('2612.00002', 'secretproj', 'SECRET-1', 'flag', 'strong', ?1, '2026-12-16T03:05:00Z')",
        params![hash_of("secretproj")],
    )
    .unwrap();
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
         VALUES ('2612.00001', 'netstack', 'alice/lead', 'relevant', 'Matches our stack.', 'NET-1', 'mcp', '2026-12-16T09:00:00Z')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
         VALUES ('cs/0701001', 'valuecache', 'alice/lead', 'not-relevant', 'Outside scope.', 'NET-2', 'mcp', '2026-12-16T09:10:00Z')",
        [],
    )
    .unwrap();

    c.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('judge', '2026-12-16T02:00:00Z', '2026-12-16T03:00:00Z', '2026-12-16T03:00:00Z', 120, 120, 'http://u:secret@127.0.0.1:8090/v1', 'ok')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('daily', '2026-12-16T01:55:00Z', '2026-12-16T03:10:00Z', '2026-12-16T03:10:00Z', NULL, NULL, NULL, 'ok')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES ('mirror', '2026-12-16T04:50:00Z', '2026-12-16T05:00:00Z', '2026-12-16T05:00:00Z', 1, 3, NULL, 'ok')",
        [],
    )
    .unwrap();

    (db_path, profiles_dir)
}

#[tokio::test]
async fn client_and_server_contract_against_in_process_researcher_serve() {
    let dir = tempfile::tempdir().unwrap();
    let (db_path, profiles_dir) = seed_researcher_db(dir.path());
    let portal = Portal {
        profiles: profiles_dir,
        model: Some(MODEL.into()),
        post_from: Some(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()),
        autobahn_url: None,
    };
    let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
    let researcher_url = format!("http://{}", server.addr());

    // 1. Exercise every /api/v1/* endpoint directly through ResearchClient
    let client = ResearchClient::new(&researcher_url).unwrap();

    let health = client.health().await.unwrap();
    assert_eq!(health.api_version, 1);
    assert_eq!(health.service, "researcher");
    assert_eq!(health.model.as_deref(), Some(MODEL));
    assert_eq!(health.profiles_count, 3);
    assert!(health.capabilities.iter().any(|c| c == "overview"));
    assert!(health.capabilities.iter().any(|c| c == "day"));
    assert!(health.capabilities.iter().any(|c| c == "papers"));
    assert!(health.capabilities.iter().any(|c| c == "runs"));
    assert!(health.capabilities.iter().any(|c| c == "paper_detail"));
    assert!(health.capabilities.iter().any(|c| c == "digest"));
    assert!(health.capabilities.iter().any(|c| c == "feedback"));

    let overview = client
        .overview(&OverviewQuery {
            until: Some(NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()),
            exclude_projects: vec!["SECRET".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(overview.api_version, 1);
    assert_eq!(overview.profiles.len(), 2);
    assert!(
        overview
            .profiles
            .iter()
            .all(|p| p.project.as_deref() != Some("SECRET"))
    );
    assert_eq!(overview.flags.total_matching, 2);
    let net_flag = overview
        .flags
        .items
        .iter()
        .find(|f| f.paper_id == "2612.00001")
        .unwrap();
    assert_eq!(net_flag.project.as_deref(), Some("NET"));
    assert_eq!(net_flag.task_ref.as_deref(), Some("NET-1"));
    assert_eq!(
        net_flag.feedback.as_ref().map(|fb| fb.answer.as_str()),
        Some("relevant")
    );
    let unmapped_flag = overview
        .flags
        .items
        .iter()
        .find(|f| f.paper_id == "cs/0701001")
        .unwrap();
    assert_eq!(unmapped_flag.project, None);

    let day = client
        .day(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            &["SECRET".into()],
        )
        .await
        .unwrap();
    assert_eq!(day.api_version, 1);
    assert_eq!(day.day, "2026-12-16");
    assert_eq!(day.groups.len(), 2);

    let papers = client
        .papers(&PapersQuery {
            exclude_projects: vec!["SECRET".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(papers.api_version, 1);
    assert_eq!(papers.items.len(), 3);
    let net_paper = papers.items.iter().find(|p| p.id == "2612.00001").unwrap();
    assert_eq!(net_paper.verdicts[0].task_ref.as_deref(), Some("NET-1"));
    let sec_paper = papers.items.iter().find(|p| p.id == "2612.00002").unwrap();
    assert!(sec_paper.verdicts.is_empty());

    let detail = client
        .paper_detail("2612.00001", &["SECRET".into()])
        .await
        .unwrap();
    assert_eq!(detail.api_version, 1);
    assert_eq!(detail.paper.id, "2612.00001");
    assert_eq!(detail.mirror.versions.len(), 1);
    assert_eq!(detail.mirror.text_status.as_deref(), Some("ok"));
    assert!(detail.verdicts.iter().all(|v| v.profile != "secretproj"));
    assert!(detail.verdicts.iter().any(|v| v.is_current_prompt));
    assert!(detail.verdicts.iter().any(|v| !v.is_current_prompt));

    let old_detail = client
        .paper_detail("cs/0701001", &["SECRET".into()])
        .await
        .unwrap();
    assert_eq!(old_detail.paper.id, "cs/0701001");

    let missing_err = client.paper_detail("2612.99999", &[]).await.unwrap_err();
    assert!(
        matches!(missing_err, ResearchError::NotFound(_)),
        "{missing_err}"
    );

    let digest_date = client
        .digest(&DigestQuery {
            exclude_projects: vec!["SECRET".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(digest_date.mode, "date");
    assert_eq!(digest_date.date.as_deref(), Some("2026-12-16"));
    assert_eq!(digest_date.items.len(), 1);
    assert_eq!(digest_date.items[0].paper_id, "2612.00001");

    let digest_pending = client
        .digest(&DigestQuery {
            mode: Some("pending".into()),
            exclude_projects: vec!["SECRET".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(digest_pending.mode, "pending");
    assert_eq!(digest_pending.date, None);
    assert_eq!(digest_pending.items.len(), 1);
    assert_eq!(digest_pending.items[0].paper_id, "cs/0701001");

    let fb = client
        .feedback(&FeedbackQuery {
            exclude_projects: vec!["SECRET".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(fb.by_profile.len(), 2);
    assert!(fb.by_profile.iter().all(|p| p.profile != "secretproj"));
    assert_eq!(fb.totals.answered_relevant, 1);
    assert_eq!(fb.totals.answered_not_relevant, 1);
    assert_eq!(fb.totals.overall_precision, Some(0.5));

    let runs = client.runs(&RunsQuery::default()).await.unwrap();
    assert_eq!(runs.api_version, 1);
    assert_eq!(runs.judge.current, None);
    let last_judge = runs.judge.last.as_ref().unwrap();
    assert_eq!(last_judge.done, Some(120));
    assert_eq!(last_judge.total, Some(120));
    assert_eq!(last_judge.url.as_deref(), Some("http://127.0.0.1:8090/v1"));
    assert_eq!(runs.daily.last.as_ref().unwrap().status, "ok");
    let mirror = runs.mirror.as_ref().unwrap();
    assert_eq!(mirror.pdfs_stored, 1);
    assert_eq!(mirror.pdfs_bytes, 102400);
    assert_eq!(mirror.texts_ok, 1);
    assert_eq!(mirror.last_target_wanted, Some(3));
    assert_eq!(mirror.last_run_at.as_deref(), Some("2026-12-16T05:00:00Z"));
    let runs_filtered = client
        .runs(&RunsQuery {
            limit: Some(1),
            kind: Some("judge".into()),
        })
        .await
        .unwrap();
    assert_eq!(runs_filtered.recent.len(), 1);
    assert_eq!(runs_filtered.recent[0].kind, "judge");

    // 2. End-to-end autobahn-server router wired to in-process researcher::stream::Server
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let lead = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&lead, "acme", "NET", "Netstack", "", None)
        .await
        .unwrap();
    svc.create_project(&lead, "acme", "SECRET", "Secret", "", None)
        .await
        .unwrap();
    let (finder, _) = svc
        .create_token_with(
            "alice",
            Some("finder"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    svc.set_actor_files_flags("alice", Some("finder"), true)
        .await
        .unwrap();
    svc.create_task(
        &finder,
        NewTask {
            project: "NET".into(),
            title: "Zero-Copy Packet Framing".into(),
            labels: vec!["research-flag".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let app = api::router(
        svc,
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec!["SECRET".into()],
            researcher_url: Some(researcher_url),
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web_base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let http = reqwest::Client::new();
    let res: Value = http
        .get(format!("{web_base}/research.json?until=2026-12-16"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["flags"]["items"].as_array().unwrap().len(), 2);
    let item = res["flags"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["paper_id"] == "2612.00001")
        .unwrap();
    assert_eq!(item["live_task"]["status"], "proposed");
    assert_eq!(item["live_task"]["canonical_ref"], "NET-1");
    assert_eq!(item["live_task"]["inbox_href"], "/p/NET?proposed=true");
    assert!(res["runs_note"].is_null());
    assert_eq!(res["runs"]["judge"]["last"]["done"], 120);
    assert_eq!(res["runs"]["judge"]["last"]["total"], 120);
    assert_eq!(
        res["runs"]["judge"]["last"]["url"],
        "http://127.0.0.1:8090/v1"
    );
    assert_eq!(res["runs"]["daily"]["last"]["status"], "ok");
    assert_eq!(res["runs"]["mirror"]["pdfs_stored"], 1);
    assert_eq!(res["runs"]["mirror"]["last_target_wanted"], 3);

    let day_res: Value = http
        .get(format!("{web_base}/research/day.json/2026-12-16"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(day_res["day"], "2026-12-16");
    assert_eq!(day_res["groups"].as_array().unwrap().len(), 2);

    // HTML shells render cleanly with embedded JSON and #autobahn-ui
    let html = http
        .get(format!("{web_base}/research?until=2026-12-16"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("id=\"autobahn-data\""));
    assert!(html.contains("id=\"autobahn-ui\""));

    let day_html = http
        .get(format!("{web_base}/research/day/2026-12-16"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(day_html.contains("id=\"autobahn-data\""));
    assert!(day_html.contains("id=\"autobahn-ui\""));

    // /research/papers.json and /research/papers against real researcher::stream::Server
    let papers_res: Value = http
        .get(format!("{web_base}/research/papers.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(papers_res["profiles"].as_array().unwrap().len(), 2);
    assert!(
        papers_res["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["name"] != "secretproj")
    );
    assert_eq!(papers_res["category_matched"], true);
    let p_items = papers_res["items"].as_array().unwrap();
    assert_eq!(p_items.len(), 3);
    let p_net = p_items.iter().find(|p| p["id"] == "2612.00001").unwrap();
    assert_eq!(p_net["arxiv_url"], "https://arxiv.org/abs/2612.00001");
    assert_eq!(p_net["verdicts"][0]["live_task"]["status"], "proposed");
    assert_eq!(p_net["verdicts"][0]["live_task"]["canonical_ref"], "NET-1");
    assert_eq!(
        p_net["verdicts"][0]["live_task"]["inbox_href"],
        "/p/NET?proposed=true"
    );
    assert_eq!(p_net["none_profiles"], json!(["valuecache"]));
    assert_eq!(p_net["unjudged_profiles"], json!([]));

    let p_old = p_items.iter().find(|p| p["id"] == "cs/0701001").unwrap();
    assert_eq!(p_old["arxiv_url"], "https://arxiv.org/abs/cs/0701001");

    // Public paper whose only flag was secretproj stays visible with verdicts/profiles stripped
    let p_sec = p_items.iter().find(|p| p["id"] == "2612.00002").unwrap();
    assert_eq!(p_sec["verdicts"], json!([]));
    assert_eq!(p_sec["none_profiles"], json!([]));
    assert_eq!(
        p_sec["unjudged_profiles"],
        json!(["netstack", "valuecache"])
    );

    // Search filters and pagination round-trip cleanly
    let filtered: Value = http
        .get(format!(
            "{web_base}/research/papers.json?title=Framing&category=cs.ni&since=2026-12-16&until=2026-12-16"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered["items"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["items"][0]["id"], "2612.00001");

    let page1: Value = http
        .get(format!(
            "{web_base}/research/papers.json?page=1&page_size=2"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page1["items"].as_array().unwrap().len(), 2);
    assert_eq!(page1["has_more"], true);
    let page2: Value = http
        .get(format!(
            "{web_base}/research/papers.json?page=2&page_size=2"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["has_more"], false);

    let unmatched_cat: Value = http
        .get(format!("{web_base}/research/papers.json?category=math.ZZ"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unmatched_cat["category_matched"], false);
    assert_eq!(unmatched_cat["items"], json!([]));

    let papers_html = http
        .get(format!("{web_base}/research/papers"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(papers_html.contains("id=\"autobahn-data\""));
    assert!(papers_html.contains("id=\"autobahn-ui\""));

    // Paper detail (/research/papers.json/{*id}, HTML, old-style cs/0701001, and 404 not_found)
    let pd_json: Value = http
        .get(format!("{web_base}/research/papers.json/2612.00001"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pd_json["paper"]["id"], "2612.00001");
    assert_eq!(
        pd_json["paper"]["paper_href"],
        "/research/papers/2612.00001"
    );
    assert_eq!(
        pd_json["paper"]["arxiv_url"],
        "https://arxiv.org/abs/2612.00001"
    );
    assert_eq!(pd_json["posted"][0]["live_task"]["status"], "proposed");
    assert_eq!(pd_json["posted"][0]["live_task"]["href"], "/t/NET-1");
    assert_eq!(
        pd_json["posted"][0]["live_task"]["inbox_href"],
        "/p/NET?proposed=true"
    );
    assert!(
        pd_json["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["profile"] != "secretproj")
    );

    let pd_old: Value = http
        .get(format!("{web_base}/research/papers.json/cs/0701001"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pd_old["paper"]["id"], "cs/0701001");
    assert_eq!(pd_old["paper"]["paper_href"], "/research/papers/cs/0701001");

    let pd_missing = http
        .get(format!("{web_base}/research/papers.json/2612.99999"))
        .send()
        .await
        .unwrap();
    assert_eq!(pd_missing.status(), reqwest::StatusCode::NOT_FOUND);

    let pd_html = http
        .get(format!("{web_base}/research/papers/cs/0701001"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(pd_html.contains("id=\"autobahn-data\""));
    assert!(pd_html.contains("id=\"autobahn-ui\""));

    // Digest (/research/digest.json date & pending + HTML)
    let digest_json: Value = http
        .get(format!("{web_base}/research/digest.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(digest_json["date"], "2026-12-16");
    assert_eq!(digest_json["items"].as_array().unwrap().len(), 1);
    assert_eq!(digest_json["items"][0]["feedback_state"], "confirmed");
    assert_eq!(
        digest_json["items"][0]["paper_href"],
        "/research/papers/2612.00001"
    );
    assert_eq!(digest_json["items"][0]["live_task"]["href"], "/t/NET-1");

    let pending_json: Value = http
        .get(format!("{web_base}/research/digest.json?mode=pending"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pending_json["mode"], "pending");
    assert_eq!(pending_json["items"].as_array().unwrap().len(), 1);
    assert_eq!(pending_json["items"][0]["paper_id"], "cs/0701001");
    assert_eq!(pending_json["items"][0]["feedback_state"], "rejected");
    assert_eq!(
        pending_json["items"][0]["paper_href"],
        "/research/papers/cs/0701001"
    );

    let digest_html = http
        .get(format!("{web_base}/research/digest"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(digest_html.contains("id=\"autobahn-data\""));
    assert!(digest_html.contains("id=\"autobahn-ui\""));

    // Feedback (/research/feedback.json + live open_flags_by_project + HTML)
    let fb_json: Value = http
        .get(format!("{web_base}/research/feedback.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fb_profiles = fb_json["by_profile"].as_array().unwrap();
    assert_eq!(fb_profiles.len(), 2);
    let net_fb = fb_profiles
        .iter()
        .find(|p| p["profile"] == "netstack")
        .unwrap();
    assert_eq!(net_fb["open_flags"], 1);
    assert_eq!(net_fb["inbox_href"], "/p/NET?proposed=true");
    assert_eq!(fb_json["total_open_flags"], 1);
    assert_eq!(fb_json["totals"]["overall_precision"], 0.5);

    let fb_html = http
        .get(format!("{web_base}/research/feedback"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(fb_html.contains("id=\"autobahn-data\""));
    assert!(fb_html.contains("id=\"autobahn-ui\""));

    server.stop();
}

#[test]
fn wire_deserializers_accept_older_payloads_missing_optional_fields() {
    let health: HealthWire = serde_json::from_value(json!({
        "api_version": 1
    }))
    .unwrap();
    assert_eq!(health.api_version, 1);
    assert_eq!(health.model, None);
    assert!(health.capabilities.is_empty());

    let overview: OverviewWire = serde_json::from_value(json!({
        "api_version": 1,
        "flags": {
            "items": [{
                "day": "2026-12-16",
                "paper_id": "2612.00001",
                "title": "Minimal",
                "profile": "netstack",
                "verdict": "strong"
            }]
        }
    }))
    .unwrap();
    assert_eq!(overview.flags.items.len(), 1);
    assert_eq!(overview.flags.items[0].project, None);
    assert!(overview.flags.items[0].matches.is_empty());
    assert_eq!(overview.flags.items[0].feedback, None);

    let day: DayWire = serde_json::from_value(json!({
        "api_version": 1,
        "day": "2026-12-16",
        "groups": [{ "profile": "netstack" }]
    }))
    .unwrap();
    assert_eq!(day.day, "2026-12-16");
    assert_eq!(day.groups[0].project, None);
    assert!(day.groups[0].flags.is_empty());

    let papers: PapersWire = serde_json::from_value(json!({
        "api_version": 1,
        "items": [{
            "id": "cs/0701001",
            "title": "Older Paper",
            "verdicts": [{ "profile": "netstack", "verdict": "weak" }]
        }]
    }))
    .unwrap();
    assert!(papers.category_matched);
    assert_eq!(papers.items[0].verdicts[0].task_ref, None);
    assert!(papers.items[0].none_profiles.is_empty());

    let detail: PaperDetailWire = serde_json::from_value(json!({
        "api_version": 1,
        "paper": { "id": "cs/0701001" }
    }))
    .unwrap();
    assert_eq!(detail.paper.id, "cs/0701001");
    assert!(!detail.paper.deleted);
    assert!(detail.mirror.versions.is_empty());
    assert!(detail.verdicts.is_empty());

    let digest: DigestWire = serde_json::from_value(json!({
        "api_version": 1,
        "items": [{
            "paper_id": "2612.00001",
            "title": "Minimal Digest",
            "profile": "netstack",
            "verdict": "strong"
        }]
    }))
    .unwrap();
    assert_eq!(digest.items.len(), 1);
    assert!(digest.items[0].current_prompt);
    assert_eq!(digest.items[0].feedback, None);

    let feedback: FeedbackWire = serde_json::from_value(json!({
        "api_version": 1,
        "by_profile": [{ "profile": "netstack" }],
        "not_relevant_reasons": [{
            "profile": "netstack",
            "items": [{ "paper_id": "2612.00001" }]
        }]
    }))
    .unwrap();
    assert_eq!(feedback.model, None);
    assert_eq!(feedback.by_profile[0].stats.posted_flags, 0);
    assert_eq!(feedback.by_profile[0].stats.overall_precision, None);
    assert_eq!(feedback.not_relevant_reasons[0].items.len(), 1);

    let runs: RunsWire = serde_json::from_value(json!({
        "api_version": 1
    }))
    .unwrap();
    assert_eq!(runs.judge.current, None);
    assert_eq!(runs.judge.last, None);
    assert!(runs.recent.is_empty());
    assert_eq!(runs.mirror, None);
}

#[test]
fn wire_deserializers_accept_newer_payloads_with_extra_fields_and_novel_vocab() {
    let health: HealthWire = serde_json::from_value(json!({
        "api_version": 1,
        "service": "researcher",
        "version": "1.2.0",
        "schema_version": 14,
        "capabilities": ["overview", "day", "papers", "runs", "future_cap"],
        "extra_future_field": { "nested": [1, 2, 3] }
    }))
    .unwrap();
    assert!(health.capabilities.contains(&"future_cap".to_string()));

    let overview: OverviewWire = serde_json::from_value(json!({
        "api_version": 1,
        "generated_at": "2026-12-16T18:00:00Z",
        "model": "future/model",
        "future_top_level": true,
        "profiles": [{ "name": "p1", "project": "NET", "title": "P1", "weight": 0.9 }],
        "days": [{
            "day": "2026-12-16",
            "papers": 10,
            "judged_pairs": 10,
            "expected_pairs": 10,
            "strong": 1,
            "weak": 0,
            "harvest_state": "partial_future_state",
            "harvest_final_days": 1,
            "harvest_required_days": 4,
            "extra_day_metric": 42
        }],
        "flags": {
            "total_matching": 1,
            "page": 1,
            "page_size": 200,
            "total_pages": 1,
            "sort": "novel_sort",
            "order": "desc",
            "items": [{
                "day": "2026-12-16",
                "paper_id": "2612.00001",
                "title": "Future Paper",
                "profile": "p1",
                "project": "NET",
                "verdict": "experimental",
                "task_status": "queued_v2",
                "feedback": {
                    "answer": "deferred",
                    "source": "lead",
                    "answered_at": "2026-12-16T10:00:00Z",
                    "confidence": 0.8
                },
                "extra_flag_field": "ignored"
            }]
        }
    }))
    .unwrap();
    assert_eq!(
        overview.days[0].summary.harvest_state,
        "partial_future_state"
    );
    assert_eq!(overview.flags.items[0].verdict, "experimental");
    assert_eq!(overview.flags.items[0].task_status, "queued_v2");
    assert_eq!(
        overview.flags.items[0].feedback.as_ref().unwrap().answer,
        "deferred"
    );

    let day: DayWire = serde_json::from_value(json!({
        "api_version": 1,
        "day": "2026-12-16",
        "future_field": 123,
        "day_summary": { "harvest_state": "future_state", "extra": 1 },
        "groups": [{ "profile": "p1", "extra": true, "flags": [] }]
    }))
    .unwrap();
    assert_eq!(day.day_summary.harvest_state, "future_state");

    let papers: PapersWire = serde_json::from_value(json!({
        "api_version": 1,
        "future_cursor": "abc",
        "items": [{
            "id": "2612.00001",
            "title": "Future",
            "extra_paper_meta": 1,
            "verdicts": [{ "profile": "p1", "verdict": "maybe", "score": 0.7 }]
        }]
    }))
    .unwrap();
    assert_eq!(papers.items[0].verdicts[0].verdict, "maybe");

    let detail: PaperDetailWire = serde_json::from_value(json!({
        "api_version": 1,
        "future_field": true,
        "paper": { "id": "cs/0701001", "extra": 1 },
        "mirror": { "text_status": "ocr_v2", "extra": true },
        "verdicts": [{ "profile": "p1", "verdict": "maybe", "confidence": 0.9 }],
        "posted": [{ "profile": "p1", "kind": "novel_kind", "extra": 2 }],
        "feedback": [{ "profile": "p1", "answer": "deferred", "extra": 3 }]
    }))
    .unwrap();
    assert_eq!(detail.mirror.text_status.as_deref(), Some("ocr_v2"));
    assert_eq!(detail.verdicts[0].verdict, "maybe");
    assert_eq!(detail.posted[0].kind, "novel_kind");
    assert_eq!(detail.feedback[0].answer, "deferred");

    let digest: DigestWire = serde_json::from_value(json!({
        "api_version": 1,
        "mode": "weekly_v2",
        "extra": 1,
        "items": [{
            "paper_id": "2612.00001",
            "title": "Future Digest",
            "profile": "p1",
            "verdict": "experimental",
            "extra_item": true
        }]
    }))
    .unwrap();
    assert_eq!(digest.mode, "weekly_v2");
    assert_eq!(digest.items[0].verdict, "experimental");

    let feedback: FeedbackWire = serde_json::from_value(json!({
        "api_version": 1,
        "extra_top": 1,
        "by_profile": [{ "profile": "p1", "posted_flags": 3, "future_metric": 0.42 }],
        "totals": { "posted_flags": 3, "future_metric": 0.42 },
        "not_relevant_reasons": [{
            "profile": "p1",
            "total": 1,
            "extra_group": true,
            "items": [{ "paper_id": "2612.00001", "verdict": "experimental", "extra_reason": 1 }]
        }]
    }))
    .unwrap();
    assert_eq!(feedback.totals.posted_flags, 3);
    assert_eq!(
        feedback.not_relevant_reasons[0].items[0].verdict,
        "experimental"
    );

    let runs: RunsWire = serde_json::from_value(json!({
        "api_version": 1,
        "extra_runs_field": true,
        "judge": {
            "current": null,
            "last": {
                "id": 99,
                "kind": "judge_v2",
                "status": "paused_for_quota",
                "extra_row_field": 123
            }
        },
        "recent": [{ "id": 99, "kind": "judge_v2", "status": "paused_for_quota" }],
        "mirror": {
            "pdfs_stored": 10,
            "pdfs_bytes": 1000,
            "extra_mirror_field": "ignored"
        }
    }))
    .unwrap();
    assert_eq!(runs.judge.last.as_ref().unwrap().status, "paused_for_quota");
    assert_eq!(runs.judge.last.as_ref().unwrap().kind, "judge_v2");
    assert_eq!(runs.mirror.as_ref().unwrap().pdfs_stored, 10);
}
