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
    DayWire, HealthWire, OverviewQuery, OverviewWire, PapersQuery, PapersWire, ResearchClient,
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

    c.execute(
        "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
         VALUES ('2612.00001', 'netstack', 'NET-1', 'flag', 'strong', ?1, '2026-12-16T03:05:00Z')",
        params![hash_of("netstack")],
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
    assert_eq!(papers.category_matched, true);
    assert_eq!(papers.items[0].verdicts[0].task_ref, None);
    assert!(papers.items[0].none_profiles.is_empty());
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
}
