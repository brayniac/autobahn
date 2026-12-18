//! Integration tests and synthetic fixture baseline for `search-eval`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use autobahn_server::model::Actor;
use autobahn_server::search_eval::{self, EvalReport};
use autobahn_server::service::{DocScope, Service};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

struct FixtureDoc {
    project: Option<&'static str>,
    path: &'static str,
    title: &'static str,
    body: &'static str,
}

/// Twelve invented docs across one customer (`northstar`) and two projects
/// (`CORE` and `BILL`).
const FIXTURE_DOCS: &[FixtureDoc] = &[
    FixtureDoc {
        project: None,
        path: "onboarding/access",
        title: "Engineering Access and Accounts",
        body: "New engineers receive SSH keys, VPN certificates, staging credentials, \
               and repository membership during week one. Open an IT access ticket with \
               your team lead's approval to mint a VPN profile.",
    },
    FixtureDoc {
        project: None,
        path: "policies/incident-response",
        title: "Incident Severity and Escalation",
        body: "SEV1 outages page the primary and secondary on-call rotation immediately \
               and require a status page update within fifteen minutes. Every SEV1 and \
               SEV2 incident produces a blameless postmortem within three business days.",
    },
    FixtureDoc {
        project: Some("CORE"),
        path: "runbooks/deploy",
        title: "Production Deployment Procedure",
        body: "Tag a release commit, wait for signed artifacts, and run a 10% canary \
               rollout in eu-west-1. Watch error-rate and latency health probes for ten \
               minutes before promoting to all regions. Abort with `corectl rollback`.",
    },
    FixtureDoc {
        project: Some("CORE"),
        path: "runbooks/database-backup",
        title: "Database Backup and Point-in-Time Recovery",
        body: "Continuous WAL archiving streams segments to object storage alongside \
               nightly base snapshots retained for thirty days. Monthly drills restore a \
               snapshot into the sandbox cluster and verify table checksums.",
    },
    FixtureDoc {
        project: Some("CORE"),
        path: "architecture/rate-limiter",
        title: "Edge Token-Bucket Rate Limiter",
        body: "Each tenant is assigned a sustained request quota and a short burst \
               allowance tracked in Redis sliding-window counters. Requests over quota \
               receive HTTP 429 with a Retry-After header naming the backoff window.",
    },
    FixtureDoc {
        project: Some("CORE"),
        path: "architecture/auth-tokens",
        title: "Service Token Rotation and Signing Keys",
        body: "Internal services sign short-lived bearer tokens with Ed25519 keypairs \
               published at the JWKS endpoint (15-minute cache TTL). Key rotation keeps \
               both the previous and next public keys published for a 24-hour overlap.",
    },
    FixtureDoc {
        project: Some("CORE"),
        path: "postmortems/cache-hit-drop",
        title: "Cache Hit Ratio Regression on October 14",
        body: "Between 11:00 and 14:20 UTC the edge cache hit ratio fell from 94% to \
               61%. A serializer upgrade stopped sorting JSON object keys when building \
               cache lookup strings, fragmenting identical queries across distinct keys. \
               Restoring canonical key ordering recovered the hit ratio within five minutes.",
    },
    FixtureDoc {
        project: Some("BILL"),
        path: "architecture/ledger",
        title: "Double-Entry Ledger Schema",
        body: "Every balance movement appends balanced debit and credit lines to an \
               immutable ledger table keyed by caller-supplied idempotency tokens. \
               Monetary amounts are stored in integer minor units (cents) and verified \
               by a nightly reconciliation job.",
    },
    FixtureDoc {
        project: Some("BILL"),
        path: "runbooks/invoice-retry",
        title: "Handling Failed Invoice Charges",
        body: "Soft declines from the payment gateway follow an automatic dunning \
               schedule on day 1, day 3, and day 7 before suspending the subscription. \
               Hard declines notify the billing contact immediately and skip retries.",
    },
    FixtureDoc {
        project: Some("BILL"),
        path: "decisions/tax-engine",
        title: "Choosing the Indirect Tax Engine",
        body: "We evaluated live per-checkout tax APIs against signed regional VAT and \
               sales tax table snapshots bundled with the billing worker. Snapshots \
               avoided third-party latency spikes and kept nexus threshold rules \
               reproducible during audits.",
    },
    FixtureDoc {
        project: Some("BILL"),
        path: "postmortems/throughput-drop",
        title: "Webhook Worker Throughput Regression",
        body: "During end-of-month invoice generation, webhook delivery throughput fell \
               by 70%. The worker polled `webhook_attempts.next_retry_at` without an \
               index, saturating database connections as the backlog grew. Adding a \
               partial index on pending attempts restored normal throughput.",
    },
    FixtureDoc {
        project: Some("BILL"),
        path: "runbooks/refund-reconciliation",
        title: "Manual Refunds and Chargeback Disputes",
        body: "Support engineers issue partial or full refunds by posting a credit note \
               to the ledger. Card chargeback disputes require exporting signed invoice \
               and delivery evidence within seven days of the network notice.",
    },
];

fn fixture_questions_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/search_eval/questions.toml")
}

async fn seed_fixture(svc: &Service) -> (Actor, Actor) {
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(Some(&admin), "northstar", "Northstar Systems")
        .await
        .unwrap();
    svc.add_member("northstar", "alice").await.unwrap();
    svc.create_project(&admin, "northstar", "CORE", "Core Platform", "", None)
        .await
        .unwrap();
    svc.create_project(&admin, "northstar", "BILL", "Billing Service", "", None)
        .await
        .unwrap();
    for doc in FIXTURE_DOCS {
        let scope = match doc.project {
            Some(p) => DocScope {
                customer: None,
                project: Some(p.into()),
            },
            None => DocScope {
                customer: Some("northstar".into()),
                project: None,
            },
        };
        svc.write_doc(&admin, &scope, doc.path, doc.title, doc.body, "seed", None)
            .await
            .unwrap();
    }
    (admin, alice)
}

fn run_bin(db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

#[tokio::test]
async fn fixture_baseline_eval() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    seed_fixture(&svc).await;
    let questions = search_eval::load_questions(&fixture_questions_path()).unwrap();
    assert_eq!(FIXTURE_DOCS.len(), 12);
    assert_eq!(questions.len(), 21);

    let report = search_eval::evaluate(&svc, "alice", &questions, 5)
        .await
        .unwrap();
    let rendered = search_eval::format_text(&report);
    println!("{rendered}");

    let t = &report.totals;
    assert_eq!(t.questions, 19);
    assert_eq!(t.controls, 2);
    assert!(t.found_at_1 <= t.found_at_k && t.found_at_k <= t.questions);
    assert!(t.recall_at_1 <= t.recall_at_k);
    assert!(t.mrr_at_k >= t.recall_at_1 && t.mrr_at_k <= t.recall_at_k);

    let kw_results: Vec<_> = report
        .questions
        .iter()
        .filter(|q| q.id.starts_with("kw-"))
        .collect();
    assert_eq!(kw_results.len(), 6);
    for q in kw_results {
        assert!(
            q.rank.is_some(),
            "keyword question {} should find its expected doc, got miss (hits={})",
            q.id,
            q.hits
        );
    }
}

#[tokio::test]
async fn invisible_or_missing_expected_doc_is_an_error_not_a_miss() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let (admin, _alice) = seed_fixture(&svc).await;

    // A second customer that `alice` is NOT a member of.
    svc.create_customer(Some(&admin), "veridian", "Veridian Labs")
        .await
        .unwrap();
    svc.create_project(&admin, "veridian", "SEC", "Security", "", None)
        .await
        .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("SEC".into()),
        },
        "keys/vault",
        "Vault Key Rotation",
        "HSM key ceremony steps for Veridian.",
        "seed",
        None,
    )
    .await
    .unwrap();

    // Expected doc exists, but `alice` cannot see customer `veridian`.
    let hidden_q = search_eval::parse_questions(
        r#"
        [[question]]
        id = "secret-vault"
        query = "vault ceremony"
        expect = [{ project = "SEC", path = "keys/vault" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "alice", &hidden_q, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("secret-vault") && msg.contains("SEC") && msg.contains("keys/vault"),
        "unexpected error: {msg}"
    );

    // Admin can see it, so the same question succeeds as `root`.
    let ok = search_eval::evaluate(&svc, "root", &hidden_q, 5)
        .await
        .unwrap();
    assert_eq!(ok.questions[0].rank, Some(1));

    // A doc that does not exist at all in a visible project is also an error.
    let missing_q = search_eval::parse_questions(
        r#"
        [[question]]
        id = "missing-doc"
        query = "canary"
        expect = [{ project = "CORE", path = "runbooks/nonexistent" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "alice", &missing_q, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("missing-doc") && msg.contains("runbooks/nonexistent"),
        "unexpected error: {msg}"
    );

    // A customer-level doc that `alice` cannot see is also an error.
    svc.write_doc(
        &admin,
        &DocScope {
            customer: Some("veridian".into()),
            project: None,
        },
        "handbook",
        "Veridian Handbook",
        "Confidential handbook.",
        "seed",
        None,
    )
    .await
    .unwrap();
    let hidden_cust_q = search_eval::parse_questions(
        r#"
        [[question]]
        id = "secret-handbook"
        query = "handbook"
        expect = [{ customer = "veridian", path = "handbook" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "alice", &hidden_cust_q, 5)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("secret-handbook"));
}

#[tokio::test]
async fn customer_visibility_applies_to_search_results() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let (admin, _alice) = seed_fixture(&svc).await;
    svc.create_customer(Some(&admin), "veridian", "Veridian Labs")
        .await
        .unwrap();
    svc.create_project(&admin, "veridian", "SEC", "Security", "", None)
        .await
        .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("SEC".into()),
        },
        "keys/ceremony",
        "Quantum HSM Ceremony",
        "Unique phrase xylophone_quasar_token inside veridian only.",
        "seed",
        None,
    )
    .await
    .unwrap();

    // Unscoped control query matches veridian's doc: alice sees 0 hits,
    // admin sees 1 hit (so controls_with_hits differs by caller visibility).
    let q = search_eval::parse_questions(
        r#"
        [[question]]
        id = "ctrl-hidden"
        query = "xylophone_quasar_token"
        expect = []
        "#,
    )
    .unwrap();

    let alice_report = search_eval::evaluate(&svc, "alice", &q, 5).await.unwrap();
    assert_eq!(alice_report.totals.controls, 1);
    assert_eq!(alice_report.totals.controls_with_hits, 0);

    let root_report = search_eval::evaluate(&svc, "root", &q, 5).await.unwrap();
    assert_eq!(root_report.totals.controls, 1);
    assert_eq!(root_report.totals.controls_with_hits, 1);
}

#[tokio::test]
async fn renamed_project_alias_in_expected_doc_matches_canonical_hit() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    seed_fixture(&svc).await;
    svc.rename_project("CORE", "PLAT", false).await.unwrap();

    // Question file still references the former key `CORE`.
    let q = search_eval::parse_questions(
        r#"
        [[question]]
        id = "alias-check"
        query = "canary rollback"
        project = "CORE"
        expect = [{ project = "CORE", path = "runbooks/deploy" }]
        "#,
    )
    .unwrap();

    let report = search_eval::evaluate(&svc, "alice", &q, 5).await.unwrap();
    assert_eq!(report.questions[0].rank, Some(1));

    // Question scoped by alias `CORE` with expected doc using canonical `PLAT`.
    let q_mixed = search_eval::parse_questions(
        r#"
        [[question]]
        id = "alias-mixed"
        query = "canary rollback"
        project = "CORE"
        expect = [{ project = "PLAT", path = "runbooks/deploy" }]
        "#,
    )
    .unwrap();
    let report = search_eval::evaluate(&svc, "alice", &q_mixed, 5)
        .await
        .unwrap();
    assert_eq!(report.questions[0].rank, Some(1));
}

#[tokio::test]
async fn evaluate_forwards_scope_and_k_limit_to_search() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let (admin, _alice) = seed_fixture(&svc).await;

    // Two docs in two projects of one customer sharing an invented word.
    let shared_word = "zephyrium_quorum_marker";
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("CORE".into()),
        },
        "notes/marker-core",
        "Core Marker Note",
        &format!("Contains {shared_word} for CORE."),
        "seed",
        None,
    )
    .await
    .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("BILL".into()),
        },
        "notes/marker-bill",
        "Bill Marker Note",
        &format!("Contains {shared_word} for BILL."),
        "seed",
        None,
    )
    .await
    .unwrap();

    let project_scoped = search_eval::parse_questions(&format!(
        r#"
        [[question]]
        id = "scope-project"
        query = "{shared_word}"
        project = "CORE"
        expect = [{{ project = "CORE", path = "notes/marker-core" }}]
        "#
    ))
    .unwrap();
    let customer_scoped = search_eval::parse_questions(&format!(
        r#"
        [[question]]
        id = "scope-customer"
        query = "{shared_word}"
        customer = "northstar"
        expect = [{{ project = "CORE", path = "notes/marker-core" }}]
        "#
    ))
    .unwrap();
    let unscoped = search_eval::parse_questions(&format!(
        r#"
        [[question]]
        id = "scope-none"
        query = "{shared_word}"
        expect = [{{ project = "CORE", path = "notes/marker-core" }}]
        "#
    ))
    .unwrap();

    // Project scope -> 1 hit; customer scope -> 2 hits; no scope -> 2 hits.
    let r_proj = search_eval::evaluate(&svc, "alice", &project_scoped, 5)
        .await
        .unwrap();
    assert_eq!(r_proj.questions[0].hits, 1);

    let r_cust = search_eval::evaluate(&svc, "alice", &customer_scoped, 5)
        .await
        .unwrap();
    assert_eq!(r_cust.questions[0].hits, 2);

    let r_none = search_eval::evaluate(&svc, "alice", &unscoped, 5)
        .await
        .unwrap();
    assert_eq!(r_none.questions[0].hits, 2);

    // Cutoff k is passed as search limit: k=1 -> 1 hit, k=2 -> 2 hits.
    let r_k1 = search_eval::evaluate(&svc, "alice", &unscoped, 1)
        .await
        .unwrap();
    assert_eq!(r_k1.questions[0].hits, 1);

    let r_k2 = search_eval::evaluate(&svc, "alice", &unscoped, 2)
        .await
        .unwrap();
    assert_eq!(r_k2.questions[0].hits, 2);

    // Add a third matching doc in a second visible customer so dropping the
    // customer scope alone also changes the hit count (2 vs 3).
    svc.create_customer(Some(&admin), "veridian", "Veridian Labs")
        .await
        .unwrap();
    svc.add_member("veridian", "alice").await.unwrap();
    svc.create_project(&admin, "veridian", "SEC", "Security", "", None)
        .await
        .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("SEC".into()),
        },
        "notes/marker-sec",
        "Sec Marker Note",
        &format!("Contains {shared_word} for SEC."),
        "seed",
        None,
    )
    .await
    .unwrap();

    let r_cust_after = search_eval::evaluate(&svc, "alice", &customer_scoped, 5)
        .await
        .unwrap();
    assert_eq!(r_cust_after.questions[0].hits, 2);

    let r_none_after = search_eval::evaluate(&svc, "alice", &unscoped, 5)
        .await
        .unwrap();
    assert_eq!(r_none_after.questions[0].hits, 3);
}

#[tokio::test]
async fn expected_doc_outside_question_scope_is_refused() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let (admin, _alice) = seed_fixture(&svc).await;
    svc.create_customer(Some(&admin), "veridian", "Veridian Labs")
        .await
        .unwrap();
    svc.create_project(&admin, "veridian", "SEC", "Security", "", None)
        .await
        .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: None,
            project: Some("SEC".into()),
        },
        "keys/vault",
        "Vault Key Rotation",
        "HSM key ceremony steps.",
        "seed",
        None,
    )
    .await
    .unwrap();
    svc.write_doc(
        &admin,
        &DocScope {
            customer: Some("veridian".into()),
            project: None,
        },
        "handbook",
        "Veridian Handbook",
        "Customer-level handbook.",
        "seed",
        None,
    )
    .await
    .unwrap();

    // Project scope CORE, expected doc in project BILL (same customer, wrong project).
    let wrong_project = search_eval::parse_questions(
        r#"
        [[question]]
        id = "wrong-proj"
        query = "dunning"
        project = "CORE"
        expect = [{ project = "BILL", path = "runbooks/invoice-retry" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "alice", &wrong_project, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("wrong-proj") && msg.contains("outside question project scope"),
        "unexpected error: {msg}"
    );

    // Project scope CORE, expected doc is customer-level (cannot be returned by project scope).
    let cust_doc_in_proj_scope = search_eval::parse_questions(
        r#"
        [[question]]
        id = "cust-in-proj"
        query = "VPN"
        project = "CORE"
        expect = [{ customer = "northstar", path = "onboarding/access" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "alice", &cust_doc_in_proj_scope, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("cust-in-proj") && msg.contains("outside question project scope"),
        "unexpected error: {msg}"
    );

    // Customer scope northstar, expected doc in another visible customer's project (as admin).
    let wrong_customer_proj = search_eval::parse_questions(
        r#"
        [[question]]
        id = "wrong-cust-proj"
        query = "ceremony"
        customer = "northstar"
        expect = [{ project = "SEC", path = "keys/vault" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "root", &wrong_customer_proj, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("wrong-cust-proj") && msg.contains("outside question customer scope"),
        "unexpected error: {msg}"
    );

    // Customer scope northstar, expected doc is another visible customer's customer-level doc.
    let wrong_customer_doc = search_eval::parse_questions(
        r#"
        [[question]]
        id = "wrong-cust-doc"
        query = "handbook"
        customer = "northstar"
        expect = [{ customer = "veridian", path = "handbook" }]
        "#,
    )
    .unwrap();
    let err = search_eval::evaluate(&svc, "root", &wrong_customer_doc, 5)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("wrong-cust-doc") && msg.contains("outside question customer scope"),
        "unexpected error: {msg}"
    );

    // Question setting both project and customer scope is also refused by evaluate.
    let both_scopes = vec![search_eval::Question {
        id: "both-scopes".into(),
        query: "canary".into(),
        customer: Some("northstar".into()),
        project: Some("CORE".into()),
        expect: vec![search_eval::ExpectedDoc {
            customer: None,
            project: Some("CORE".into()),
            path: "runbooks/deploy".into(),
        }],
    }];
    let err = search_eval::evaluate(&svc, "alice", &both_scopes, 5)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("not both"),
        "unexpected error: {err:#}"
    );
}

#[tokio::test]
async fn cli_search_eval_help_text_json_errors_and_no_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");

    // `--help` documents every flag.
    let help = Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .args(["search-eval", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout).unwrap();
    for flag in ["--questions", "--user", "--k", "--json", "--db"] {
        assert!(
            help_text.contains(flag),
            "search-eval --help missing {flag}:\n{help_text}"
        );
    }

    // Running against a nonexistent db file fails without creating it.
    let missing_db = dir.path().join("does-not-exist.db");
    let missing = run_bin(
        &missing_db,
        &[
            "search-eval",
            "--questions",
            fixture_questions_path().to_str().unwrap(),
            "--user",
            "alice",
        ],
    );
    assert!(!missing.status.success());
    assert!(
        !missing_db.exists(),
        "search-eval must not create a missing database file"
    );

    // Seed a real SQLite database file and close connections.
    let expected_report = {
        let svc = Service::open(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        seed_fixture(&svc).await;
        let qs = search_eval::load_questions(&fixture_questions_path()).unwrap();
        let report = search_eval::evaluate(&svc, "alice", &qs, 5).await.unwrap();
        svc.pool().close().await;
        report
    };

    let events_before: i64 = {
        let svc = Service::open(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events")
            .fetch_one(svc.pool())
            .await
            .unwrap();
        svc.pool().close().await;
        n
    };

    // Text output
    let text_out = run_bin(
        &db,
        &[
            "search-eval",
            "--questions",
            fixture_questions_path().to_str().unwrap(),
            "--user",
            "alice",
            "--k",
            "5",
        ],
    );
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text = String::from_utf8(text_out.stdout).unwrap();
    assert!(text.contains("kw-canary-rollback\trank 1\t"), "{text}");
    assert!(text.contains("questions: 19"), "{text}");
    assert!(text.contains("recall@1:"), "{text}");
    assert!(text.contains("recall@5:"), "{text}");
    assert!(text.contains("mrr@5:"), "{text}");
    assert!(text.contains("zero hits:"), "{text}");
    assert!(text.contains("controls: 2 ("), "{text}");

    // JSON output matches library report exactly.
    let json_out = run_bin(
        &db,
        &[
            "search-eval",
            "--questions",
            fixture_questions_path().to_str().unwrap(),
            "--user",
            "alice",
            "--k",
            "5",
            "--json",
        ],
    );
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: EvalReport = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed.k, expected_report.k);
    assert_eq!(parsed.questions, expected_report.questions);
    assert_eq!(parsed.totals.questions, expected_report.totals.questions);
    assert_eq!(parsed.totals.found_at_1, expected_report.totals.found_at_1);
    assert_eq!(parsed.totals.found_at_k, expected_report.totals.found_at_k);
    assert_eq!(parsed.totals.zero_hits, expected_report.totals.zero_hits);
    assert_eq!(parsed.totals.controls, expected_report.totals.controls);
    assert_eq!(
        parsed.totals.controls_with_hits,
        expected_report.totals.controls_with_hits
    );
    assert!((parsed.totals.recall_at_1 - expected_report.totals.recall_at_1).abs() < 1e-12);
    assert!((parsed.totals.recall_at_k - expected_report.totals.recall_at_k).abs() < 1e-12);
    assert!((parsed.totals.mrr_at_k - expected_report.totals.mrr_at_k).abs() < 1e-12);

    // No rows were written to events by search-eval.
    let events_after: i64 = {
        let svc = Service::open(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM events")
            .fetch_one(svc.pool())
            .await
            .unwrap();
        svc.pool().close().await;
        n
    };
    assert_eq!(events_before, events_after);

    // Malformed question file is refused through the binary.
    let bad_file = dir.path().join("bad.toml");
    std::fs::write(
        &bad_file,
        r#"
[[question]]
id = "q1"
query = "canary"
unknown_key = true
expect = [{ project = "CORE", path = "runbooks/deploy" }]
"#,
    )
    .unwrap();
    let bad = run_bin(
        &db,
        &[
            "search-eval",
            "--questions",
            bad_file.to_str().unwrap(),
            "--user",
            "alice",
        ],
    );
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unknown field"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // `--k 0` is refused through the binary.
    let bad_k = run_bin(
        &db,
        &[
            "search-eval",
            "--questions",
            fixture_questions_path().to_str().unwrap(),
            "--user",
            "alice",
            "--k",
            "0",
        ],
    );
    assert!(!bad_k.status.success());
    assert!(
        String::from_utf8_lossy(&bad_k.stderr).contains("between 1 and"),
        "{}",
        String::from_utf8_lossy(&bad_k.stderr)
    );
}

#[tokio::test]
async fn search_eval_restricts_to_doc_source_so_handoffs_and_reviews_do_not_displace_docs() {
    use autobahn_server::model::{
        AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, TaskState, Verdict,
    };
    use autobahn_server::service::NewTask;

    let svc = Service::open("sqlite::memory:").await.unwrap();
    let (admin, _alice) = seed_fixture(&svc).await;
    let (worker, _) = svc
        .create_token("alice", Some("eval-worker"), "eval")
        .await
        .unwrap();

    // Add tasks with handoffs and review findings heavily repeating "canary" and the control
    // query's words so they would outrank docs or trigger controls if search-eval did not pass
    // `sources = ["doc"]`.
    for i in 0..3 {
        let t = svc
            .create_task(
                &admin,
                NewTask {
                    project: "CORE".into(),
                    title: format!("Eval Noise {i}"),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        svc.claim_task(&worker, &t.reference, None, None)
            .await
            .unwrap();
        let h = svc
            .write_handoff(
                &worker,
                &t.reference,
                &NewHandoff {
                    body: "## canary\ncanary canary canary iOS push notification certificate"
                        .into(),
                    code: None,
                    agent: None,
                },
            )
            .await
            .unwrap();
        svc.release_task(
            &worker,
            &t.reference,
            Some(TaskState::Review),
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let a = svc
            .record_attempt(
                &worker,
                &NewAttempt {
                    task: t.reference.clone(),
                    agent: AgentInfo {
                        agent: "eval-worker".into(),
                        model: Some("m".into()),
                        session_id: None,
                        machine: None,
                    },
                    worker: None,
                    outcome: AttemptOutcome::Succeeded,
                    error: None,
                    base_commit: "1111111".into(),
                    code: None,
                    handoff_id: Some(h.id),
                    duration_ms: None,
                    prompt: "p".into(),
                    prompt_sources: vec![],
                    prompt_template: None,
                    prompt_template_version: None,
                    trajectory: None,
                    trajectory_format: None,
                    diff: None,
                    delivered_memories: vec![],
                    memory_arm: None,
                    memory_fetch_status: None,
                    idempotency_key: None,
                    usage: None,
                    job_id: None,
                    served_models: None,
                    agent_session_id: None,
                    default_branch_commit: None,
                    sibling_refs: None,
                },
            )
            .await
            .unwrap();
        svc.review_attempt(
            &admin,
            &t.reference,
            &a.id,
            &NewReview {
                agent: Some(AgentInfo {
                    agent: "rev".into(),
                    model: Some("m".into()),
                    session_id: None,
                    machine: None,
                }),
                verdict: Verdict::Reject,
                findings: vec!["canary canary canary iOS push notification certificate".into()],
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                prompt_template: None,
                prompt_template_version: None,
                usage: None,
                usage_window: None,
                usage_omitted: None,
            },
        )
        .await
        .unwrap();
    }

    let qs = search_eval::parse_questions(
        r#"
[[question]]
id = "canary-doc"
query = "canary"
project = "CORE"
expect = [{ project = "CORE", path = "runbooks/deploy" }]

[[question]]
id = "control-ios"
query = "iOS push notification"
project = "CORE"
expect = []
"#,
    )
    .unwrap();
    let report = search_eval::evaluate(&svc, "alice", &qs, 1).await.unwrap();
    assert_eq!(report.questions[0].rank, Some(1), "{report:?}");
    assert_eq!(report.questions[0].hits, 1, "{report:?}");
    assert_eq!(
        report.questions[1].hits, 0,
        "handoff/review hits must not leak into doc-only search-eval: {report:?}"
    );
}
