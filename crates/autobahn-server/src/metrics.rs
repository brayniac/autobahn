//! Prometheus text exposition, computed from the database on each scrape.
//!
//! Every series is labelled `model` (the attempt's worker model, empty if
//! unknown), `agent` and `project` (key); review usage series are labelled
//! by the reviewed attempt's and add `reviewer_model`. Rows are never deleted, so the
//! sums only grow and are exposed as counters, with two exceptions:
//! `attempt-set-model` moves an attempt's counts from its old `model` label
//! to the new one, and Prometheus reads the drop on the old label as a
//! counter reset. `project-merge` does the same to the `project` label.

use std::fmt::Write;

use sqlx::AssertSqlSafe;

use crate::error::Result;
use crate::service::Service;

const ATTEMPT_LABELS: &str = "COALESCE(a.model, '') AS model, a.agent AS agent, p.key AS project";
const ATTEMPT_JOIN: &str =
    "FROM attempts a JOIN tasks t ON t.id = a.task_id JOIN projects p ON p.id = t.project_id";

/// Binds one parameter (`?1`, used twice): a JSON array of excluded project
/// keys. A key matches the project's current key or a former key, so an
/// exclusion survives `project-rename`. A key merged into another project
/// excludes that project.
const NOT_EXCLUDED: &str = "p.key NOT IN (SELECT value FROM json_each(?1)) \
    AND p.id NOT IN (SELECT project_id FROM project_key_aliases \
    WHERE key IN (SELECT value FROM json_each(?1)))";

/// Escape a label value per the text exposition format.
fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn labels(model: &str, agent: &str, project: &str, extra: &[(&str, &str)]) -> String {
    let mut s = format!(
        "model=\"{}\",agent=\"{}\",project=\"{}\"",
        esc(model),
        esc(agent),
        esc(project)
    );
    for (k, v) in extra {
        let _ = write!(s, ",{k}=\"{}\"", esc(v));
    }
    s
}

fn header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

/// Render the series, leaving out every attempt, review and claim of the
/// projects whose keys are in `exclude`.
pub async fn render(svc: &Service, exclude: &[String]) -> Result<String> {
    let excl = serde_json::to_string(exclude).expect("strings serialise");
    // One read transaction for every query: SQLite gives it a single
    // snapshot, so no series counts an attempt that another series misses.
    let mut tx = svc.pool().begin().await?;
    let mut out = String::new();

    // Attempts by outcome.
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, a.outcome, COUNT(*) {ATTEMPT_JOIN} \
         WHERE {NOT_EXCLUDED} GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    header(
        &mut out,
        "autobahn_attempts_total",
        "counter",
        "Recorded worker attempts by outcome.",
    );
    for (m, ag, p, outcome, n) in rows {
        let _ = writeln!(
            out,
            "autobahn_attempts_total{{{}}} {n}",
            labels(&m, &ag, &p, &[("outcome", &outcome)])
        );
    }

    // Reviews by verdict.
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, r.verdict, COUNT(*) {ATTEMPT_JOIN} \
         JOIN reviews r ON r.attempt_id = a.id WHERE {NOT_EXCLUDED} GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    header(
        &mut out,
        "autobahn_reviews_total",
        "counter",
        "Reviews of attempts by verdict (an attempt can have several).",
    );
    for (m, ag, p, verdict, n) in rows {
        let _ = writeln!(
            out,
            "autobahn_reviews_total{{{}}} {n}",
            labels(&m, &ag, &p, &[("verdict", &verdict)])
        );
    }

    // Claims checked by reviews, and those found unsupported.
    let rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, COUNT(*), \
         COALESCE(SUM(json_extract(c.value, '$.supported') = 0), 0) {ATTEMPT_JOIN} \
         JOIN reviews r ON r.attempt_id = a.id, json_each(r.claims) c \
         WHERE {NOT_EXCLUDED} GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    header(
        &mut out,
        "autobahn_claims_checked_total",
        "counter",
        "Handoff claims checked by reviews.",
    );
    for (m, ag, p, n, _) in &rows {
        let _ = writeln!(
            out,
            "autobahn_claims_checked_total{{{}}} {n}",
            labels(m, ag, p, &[])
        );
    }
    header(
        &mut out,
        "autobahn_claims_unsupported_total",
        "counter",
        "Checked claims found unsupported.",
    );
    for (m, ag, p, _, bad) in &rows {
        let _ = writeln!(
            out,
            "autobahn_claims_unsupported_total{{{}}} {bad}",
            labels(m, ag, p, &[])
        );
    }

    // Usage sums. TOTAL() skips NULLs, gives 0.0 when all are NULL, and
    // returns a float, so it cannot fail on integer overflow as SUM() does.
    // autobahn_attempts_with_usage_total counts the attempts that contributed.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    )> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, \
             TOTAL(a.input_tokens), TOTAL(a.output_tokens), \
             TOTAL(a.cache_read_tokens), TOTAL(a.cache_write_tokens), \
             TOTAL(a.turns), TOTAL(a.duration_ms), \
             TOTAL(a.api_ms), \
             TOTAL(a.cost_usd) \
             {ATTEMPT_JOIN} WHERE {NOT_EXCLUDED} GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    let with_usage: Vec<(String, String, String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, COUNT(*) {ATTEMPT_JOIN} \
         WHERE {NOT_EXCLUDED} AND (a.input_tokens IS NOT NULL OR a.output_tokens IS NOT NULL \
         OR a.cache_read_tokens IS NOT NULL OR a.cache_write_tokens IS NOT NULL \
         OR a.turns IS NOT NULL OR a.api_ms IS NOT NULL OR a.cost_usd IS NOT NULL) \
         GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    header(
        &mut out,
        "autobahn_attempts_with_usage_total",
        "counter",
        "Attempts whose trajectory reported usage; the token sums cover only these.",
    );
    for (m, ag, p, n) in &with_usage {
        let _ = writeln!(
            out,
            "autobahn_attempts_with_usage_total{{{}}} {n}",
            labels(m, ag, p, &[])
        );
    }
    header(
        &mut out,
        "autobahn_tokens_total",
        "counter",
        "Tokens used by attempts, by kind.",
    );
    for r in &rows {
        for (kind, v) in [
            ("input", r.3),
            ("output", r.4),
            ("cache_read", r.5),
            ("cache_write", r.6),
        ] {
            let _ = writeln!(
                out,
                "autobahn_tokens_total{{{}}} {v}",
                labels(&r.0, &r.1, &r.2, &[("kind", kind)])
            );
        }
    }
    header(
        &mut out,
        "autobahn_turns_total",
        "counter",
        "Agent turns across attempts that reported them.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_turns_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[]),
            r.7
        );
    }
    header(
        &mut out,
        "autobahn_attempt_wall_seconds_total",
        "counter",
        "Wall-clock run time of attempts that reported it.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_attempt_wall_seconds_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[]),
            r.8 / 1000.0
        );
    }
    header(
        &mut out,
        "autobahn_attempt_api_seconds_total",
        "counter",
        "Time in model API calls (Claude Code only).",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_attempt_api_seconds_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[]),
            r.9 / 1000.0
        );
    }
    header(
        &mut out,
        "autobahn_attempt_cost_usd_total",
        "counter",
        "Notional cost reported by the agent; not a charge for subscription use.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_attempt_cost_usd_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[]),
            r.10
        );
    }

    // Review usage: the reviewer's own tokens and cost, labelled by the
    // reviewed attempt's model, agent and project (so a worker's review
    // overhead sums with its attempts) and by the reviewer's model.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        i64,
        f64,
        f64,
        f64,
        f64,
        f64,
        f64,
    )> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ATTEMPT_LABELS}, COALESCE(r.model, '') AS reviewer_model, COUNT(*), \
             TOTAL(r.input_tokens), TOTAL(r.output_tokens), \
             TOTAL(r.cache_read_tokens), TOTAL(r.cache_write_tokens), \
             TOTAL(r.turns), TOTAL(r.cost_usd) \
             {ATTEMPT_JOIN} JOIN reviews r ON r.attempt_id = a.id \
             WHERE {NOT_EXCLUDED} AND (r.input_tokens IS NOT NULL OR r.output_tokens IS NOT NULL \
             OR r.cache_read_tokens IS NOT NULL OR r.cache_write_tokens IS NOT NULL \
             OR r.turns IS NOT NULL OR r.api_ms IS NOT NULL OR r.cost_usd IS NOT NULL) \
             GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4"
    )))
    .bind(&excl)
    .fetch_all(&mut *tx)
    .await?;
    header(
        &mut out,
        "autobahn_reviews_with_usage_total",
        "counter",
        "Reviews recorded with the reviewer's usage; the review token sums cover only these.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_reviews_with_usage_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[("reviewer_model", &r.3)]),
            r.4
        );
    }
    header(
        &mut out,
        "autobahn_review_tokens_total",
        "counter",
        "Tokens used by reviewers, by kind.",
    );
    for r in &rows {
        for (kind, v) in [
            ("input", r.5),
            ("output", r.6),
            ("cache_read", r.7),
            ("cache_write", r.8),
        ] {
            let _ = writeln!(
                out,
                "autobahn_review_tokens_total{{{}}} {v}",
                labels(
                    &r.0,
                    &r.1,
                    &r.2,
                    &[("reviewer_model", &r.3), ("kind", kind)]
                )
            );
        }
    }
    header(
        &mut out,
        "autobahn_review_turns_total",
        "counter",
        "Reviewer turns across reviews that reported them.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_review_turns_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[("reviewer_model", &r.3)]),
            r.9
        );
    }
    header(
        &mut out,
        "autobahn_review_cost_usd_total",
        "counter",
        "Notional cost of reviews; not a charge for subscription use.",
    );
    for r in &rows {
        let _ = writeln!(
            out,
            "autobahn_review_cost_usd_total{{{}}} {}",
            labels(&r.0, &r.1, &r.2, &[("reviewer_model", &r.3)]),
            r.10
        );
    }
    Ok(out)
}
