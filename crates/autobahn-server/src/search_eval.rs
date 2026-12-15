//! Retrieval evaluation for `Service::search_knowledge`: recall@1, recall@k
//! and mean reciprocal rank at k from a TOML question file.
//!
//! Scoring (`first_expected_rank`, `score`) is pure so tests can exercise it
//! without a database or the CLI. [`evaluate`] resolves the user's actor,
//! validates that every expected doc exists and is visible to that user, and
//! runs each question through [`Service::search_knowledge`].

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::{DocHit, KnowledgeSource};
use crate::service::{DocScope, Service};

/// Maximum `k` accepted by [`evaluate`], matching `Service::search_knowledge`'s
/// `limit.clamp(1, 100)`.
pub const MAX_K: usize = 100;

/// Top-level TOML question file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionFile {
    pub question: Vec<Question>,
}

/// One evaluation question from the TOML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub id: String,
    pub query: String,
    /// Optional customer scope, as in `search_knowledge`.
    #[serde(default)]
    pub customer: Option<String>,
    /// Optional project scope, as in `search_knowledge`.
    #[serde(default)]
    pub project: Option<String>,
    /// Acceptable docs; hitting any one counts as found. Empty marks a control
    /// question, which should return nothing relevant and is reported
    /// separately from recall.
    pub expect: Vec<ExpectedDoc>,
}

/// An expected doc in a question file: either a project doc
/// (`{ project = "WEB", path = "runbooks/deploy" }`) or a customer-level doc
/// (`{ customer = "acme", path = "..." }`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub path: String,
}

impl ExpectedDoc {
    fn display_ref(&self) -> String {
        match (&self.project, &self.customer) {
            (Some(p), None) => format!("{{ project = {p:?}, path = {:?} }}", self.path),
            (None, Some(c)) => format!("{{ customer = {c:?}, path = {:?} }}", self.path),
            (Some(p), Some(c)) => format!(
                "{{ customer = {c:?}, project = {p:?}, path = {:?} }}",
                self.path
            ),
            (None, None) => format!("{{ path = {:?} }}", self.path),
        }
    }
}

/// Canonical identity of a knowledge doc, read from `DocHit`'s `customer`,
/// `project` and `path` fields only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DocKey {
    pub customer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub path: String,
}

impl DocKey {
    pub fn project(
        customer: impl Into<String>,
        project: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            customer: customer.into(),
            project: Some(project.into()),
            path: path.into(),
        }
    }

    pub fn customer(customer: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            customer: customer.into(),
            project: None,
            path: path.into(),
        }
    }

    pub fn from_hit(hit: &DocHit) -> Self {
        Self {
            customer: hit.customer.clone(),
            project: hit.project.clone(),
            path: hit.path.clone(),
        }
    }
}

/// Input to the pure [`score`] function for one question.
#[derive(Debug, Clone)]
pub struct ScoreInput {
    pub id: String,
    pub query: String,
    /// Acceptable docs; empty means a control question.
    pub expected: Vec<DocKey>,
    /// Returned hits in rank order; may list the same doc more than once
    /// (for example one hit per section).
    pub hits: Vec<DocKey>,
}

/// Per-question outcome in an [`EvalReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionResult {
    pub id: String,
    pub query: String,
    pub control: bool,
    /// 1-based rank of the first expected doc among distinct docs within top
    /// `k`, or `None` for a miss or a control.
    pub rank: Option<usize>,
    /// Number of hits returned by `search_knowledge`.
    pub hits: usize,
}

/// Aggregate metrics across all questions in an [`EvalReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    /// Scored question count (excludes controls; denominator for recall and MRR).
    pub questions: usize,
    /// Scored questions whose first expected doc ranked at 1.
    pub found_at_1: usize,
    /// Scored questions with an expected doc within top `k` distinct docs.
    pub found_at_k: usize,
    pub recall_at_1: f64,
    pub recall_at_k: f64,
    pub mrr_at_k: f64,
    /// Scored questions that returned zero hits.
    pub zero_hits: usize,
    /// Number of control questions (empty `expect`).
    pub controls: usize,
    /// Control questions that returned at least one hit.
    pub controls_with_hits: usize,
}

/// Full evaluation output, serialized directly by `--json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub k: usize,
    pub questions: Vec<QuestionResult>,
    pub totals: Totals,
}

/// Parse and validate a TOML question file from a string.
pub fn parse_questions(toml_str: &str) -> Result<Vec<Question>> {
    let file: QuestionFile = toml::from_str(toml_str).context("parsing question file")?;
    validate_questions(&file.question)?;
    Ok(file.question)
}

/// Read, parse and validate a TOML question file from disk.
pub fn load_questions(path: &Path) -> Result<Vec<Question>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading question file {}", path.display()))?;
    parse_questions(&text).with_context(|| format!("in {}", path.display()))
}

/// Check structural invariants of parsed questions: non-empty list, unique
/// non-empty ids, non-empty queries, valid scope and expected doc refs.
pub fn validate_questions(questions: &[Question]) -> Result<()> {
    if questions.is_empty() {
        bail!("question file has no [[question]] entries");
    }
    let mut seen_ids = HashSet::with_capacity(questions.len());
    for (idx, q) in questions.iter().enumerate() {
        if q.id.trim().is_empty() {
            bail!("question #{}: id must not be empty", idx + 1);
        }
        if !seen_ids.insert(q.id.as_str()) {
            bail!("duplicate question id {:?}", q.id);
        }
        if q.query.trim().is_empty() {
            bail!("question {:?}: query must not be empty", q.id);
        }
        if q.project.is_some() && q.customer.is_some() {
            bail!(
                "question {:?}: must set either project or customer scope, not both",
                q.id
            );
        }
        if let Some(c) = &q.customer
            && c.trim().is_empty()
        {
            bail!("question {:?}: customer scope must not be empty", q.id);
        }
        if let Some(p) = &q.project
            && p.trim().is_empty()
        {
            bail!("question {:?}: project scope must not be empty", q.id);
        }
        for exp in &q.expect {
            match (&exp.project, &exp.customer) {
                (Some(p), None) if !p.trim().is_empty() => {}
                (None, Some(c)) if !c.trim().is_empty() => {}
                (Some(_), Some(_)) => {
                    bail!(
                        "question {:?}: expected doc {} must set either project or customer, not both",
                        q.id,
                        exp.display_ref()
                    );
                }
                _ => {
                    bail!(
                        "question {:?}: expected doc {} must set a non-empty project or customer",
                        q.id,
                        exp.display_ref()
                    );
                }
            }
            if exp.path.trim().is_empty() {
                bail!("question {:?}: expected doc path must not be empty", q.id);
            }
        }
    }
    Ok(())
}

/// 1-based rank of the first expected doc in `hits`, counting distinct docs
/// only and stopping after `k` distinct docs. Returns `None` if `expected` is
/// empty, `k == 0`, or no expected doc appears in the top `k` distinct docs.
pub fn first_expected_rank(hits: &[DocKey], expected: &[DocKey], k: usize) -> Option<usize> {
    if expected.is_empty() || k == 0 {
        return None;
    }
    let mut seen: HashSet<&DocKey> = HashSet::new();
    let mut distinct_rank = 0usize;
    for hit in hits {
        if seen.insert(hit) {
            distinct_rank += 1;
            if distinct_rank > k {
                break;
            }
            if expected.contains(hit) {
                return Some(distinct_rank);
            }
        }
    }
    None
}

/// Score a list of search results against expected docs at cutoff `k`.
pub fn score(inputs: &[ScoreInput], k: usize) -> Result<EvalReport> {
    if k == 0 {
        bail!("k must be at least 1");
    }
    let mut results = Vec::with_capacity(inputs.len());
    let mut questions = 0usize;
    let mut found_at_1 = 0usize;
    let mut found_at_k = 0usize;
    let mut rr_sum = 0.0_f64;
    let mut zero_hits = 0usize;
    let mut controls = 0usize;
    let mut controls_with_hits = 0usize;

    for input in inputs {
        let hit_count = input.hits.len();
        if input.expected.is_empty() {
            controls += 1;
            if hit_count > 0 {
                controls_with_hits += 1;
            }
            results.push(QuestionResult {
                id: input.id.clone(),
                query: input.query.clone(),
                control: true,
                rank: None,
                hits: hit_count,
            });
        } else {
            questions += 1;
            if hit_count == 0 {
                zero_hits += 1;
            }
            let rank = first_expected_rank(&input.hits, &input.expected, k);
            if let Some(r) = rank {
                found_at_k += 1;
                if r == 1 {
                    found_at_1 += 1;
                }
                rr_sum += 1.0 / (r as f64);
            }
            results.push(QuestionResult {
                id: input.id.clone(),
                query: input.query.clone(),
                control: false,
                rank,
                hits: hit_count,
            });
        }
    }

    let (recall_at_1, recall_at_k, mrr_at_k) = if questions == 0 {
        (0.0, 0.0, 0.0)
    } else {
        let denom = questions as f64;
        (
            found_at_1 as f64 / denom,
            found_at_k as f64 / denom,
            rr_sum / denom,
        )
    };

    Ok(EvalReport {
        k,
        questions: results,
        totals: Totals {
            questions,
            found_at_1,
            found_at_k,
            recall_at_1,
            recall_at_k,
            mrr_at_k,
            zero_hits,
            controls,
            controls_with_hits,
        },
    })
}

/// Run `questions` through [`Service::search_knowledge`] acting as `user_handle`
/// and score the results at cutoff `k`.
///
/// Every expected doc is verified with [`Service::read_doc`] first and checked
/// against the question's own scope: a doc that does not exist, that
/// `user_handle` cannot see, or that lies outside the question's `project` or
/// `customer` scope is returned as an error rather than scored as a miss.
/// Performs no database writes.
pub async fn evaluate(
    svc: &Service,
    user_handle: &str,
    questions: &[Question],
    k: usize,
) -> Result<EvalReport> {
    if k == 0 || k > MAX_K {
        bail!("k must be between 1 and {MAX_K}, got {k}");
    }
    validate_questions(questions)?;
    let actor = svc
        .human_actor(user_handle)
        .await
        .with_context(|| format!("looking up user {user_handle:?}"))?;

    // Resolve and check every question's scope and expected docs up front so
    // missing, invisible, or out-of-scope expected docs fail as question-file
    // errors rather than misses.
    let mut resolved_expected: Vec<Vec<DocKey>> = Vec::with_capacity(questions.len());
    let mut bad_expected: Vec<String> = Vec::new();
    for q in questions {
        enum ResolvedQuestionScope {
            Any,
            Project(String),
            Customer(String),
        }
        let q_scope = if let Some(proj) = &q.project {
            match svc.resolve_project(&actor, proj).await {
                Ok(p) => Some(ResolvedQuestionScope::Project(p.key)),
                Err(err) => {
                    bad_expected.push(format!(
                        "  question {:?}: project scope {proj:?}: {err}",
                        q.id
                    ));
                    None
                }
            }
        } else if let Some(cust) = &q.customer {
            match svc.resolve_customer(&actor, cust).await {
                Ok(c) => Some(ResolvedQuestionScope::Customer(c.slug)),
                Err(err) => {
                    bad_expected.push(format!(
                        "  question {:?}: customer scope {cust:?}: {err}",
                        q.id
                    ));
                    None
                }
            }
        } else {
            Some(ResolvedQuestionScope::Any)
        };

        let mut keys = Vec::with_capacity(q.expect.len());
        for exp in &q.expect {
            let scope = DocScope {
                customer: exp.customer.clone(),
                project: exp.project.clone(),
            };
            match svc.read_doc(&actor, &scope, &exp.path, None).await {
                Ok(doc) => {
                    let key = DocKey {
                        customer: doc.summary.customer,
                        project: doc.summary.project,
                        path: doc.summary.path,
                    };
                    match &q_scope {
                        Some(ResolvedQuestionScope::Project(proj_key))
                            if key.project.as_deref() != Some(proj_key.as_str()) =>
                        {
                            bad_expected.push(format!(
                                "  question {:?}: expected {} is outside question project scope {:?}",
                                q.id,
                                exp.display_ref(),
                                q.project.as_deref().unwrap_or(proj_key)
                            ));
                        }
                        Some(ResolvedQuestionScope::Customer(cust_slug))
                            if key.customer != *cust_slug =>
                        {
                            bad_expected.push(format!(
                                "  question {:?}: expected {} is outside question customer scope {:?}",
                                q.id,
                                exp.display_ref(),
                                q.customer.as_deref().unwrap_or(cust_slug)
                            ));
                        }
                        _ => keys.push(key),
                    }
                }
                Err(err) => bad_expected.push(format!(
                    "  question {:?}: expected {}: {err}",
                    q.id,
                    exp.display_ref()
                )),
            }
        }
        resolved_expected.push(keys);
    }
    if !bad_expected.is_empty() {
        bail!(
            "question file has scopes or expected docs that are missing, invisible, or out of scope for user {user_handle:?}:\n{}",
            bad_expected.join("\n")
        );
    }

    let mut inputs = Vec::with_capacity(questions.len());
    for (q, expected) in questions.iter().zip(resolved_expected) {
        let scope = DocScope {
            customer: q.customer.clone(),
            project: q.project.clone(),
        };
        let hits = svc
            .search_knowledge_sources(
                &actor,
                &q.query,
                &scope,
                &[KnowledgeSource::Doc],
                k as i64,
            )
            .await
            .with_context(|| format!("searching for question {:?}", q.id))?;
        let hit_keys = hits.iter().map(DocKey::from_hit).collect();
        inputs.push(ScoreInput {
            id: q.id.clone(),
            query: q.query.clone(),
            expected,
            hits: hit_keys,
        });
    }

    score(&inputs, k)
}

/// Human-readable table of per-question results followed by summary totals.
pub fn format_text(report: &EvalReport) -> String {
    let mut out = String::from("id\tresult\thits\n");
    for q in &report.questions {
        if q.control {
            let _ = writeln!(out, "{}\tcontrol\t{}", q.id, q.hits);
        } else if let Some(r) = q.rank {
            let _ = writeln!(out, "{}\trank {r}\t{}", q.id, q.hits);
        } else {
            let _ = writeln!(out, "{}\tmiss\t{}", q.id, q.hits);
        }
    }
    let t = &report.totals;
    let _ = writeln!(out);
    let _ = writeln!(out, "questions: {}", t.questions);
    let _ = writeln!(
        out,
        "recall@1: {:.3} ({}/{})",
        t.recall_at_1, t.found_at_1, t.questions
    );
    let _ = writeln!(
        out,
        "recall@{}: {:.3} ({}/{})",
        report.k, t.recall_at_k, t.found_at_k, t.questions
    );
    let _ = writeln!(out, "mrr@{}: {:.3}", report.k, t.mrr_at_k);
    let _ = writeln!(out, "zero hits: {}", t.zero_hits);
    let _ = writeln!(
        out,
        "controls: {} ({} with hits)",
        t.controls, t.controls_with_hits
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn score_matches_hand_computed_recall_and_mrr() {
        let d_deploy = DocKey::project("acme", "WEB", "runbooks/deploy");
        let d_other = DocKey::project("acme", "WEB", "notes/other");
        let d_auth = DocKey::project("acme", "WEB", "arch/auth");
        let d_alt1 = DocKey::project("acme", "WEB", "guides/one");
        let d_alt2 = DocKey::project("acme", "WEB", "guides/two");
        let d_cust = DocKey::customer("acme", "onboarding");

        // 4 scored questions + 2 controls at k = 5:
        // 1. q-rank1: expected at rank 1 -> rr = 1.0
        // 2. q-rank2: expected at rank 2 -> rr = 0.5
        // 3. q-miss: zero hits -> rr = 0.0 (counts in zero_hits)
        // 4. q-two-expected: lists two acceptable docs, second expected appears at rank 3 -> rr = 1/3
        // 5. ctrl-clean: control with 0 hits -> excluded from recall/MRR and zero_hits
        // 6. ctrl-noisy: control with 1 hit -> counted in controls_with_hits
        let inputs = vec![
            ScoreInput {
                id: "q-rank1".into(),
                query: "deploy".into(),
                expected: vec![d_deploy.clone()],
                hits: vec![d_deploy.clone(), d_other.clone()],
            },
            ScoreInput {
                id: "q-rank2".into(),
                query: "auth".into(),
                expected: vec![d_auth.clone()],
                hits: vec![d_other.clone(), d_auth.clone(), d_deploy.clone()],
            },
            ScoreInput {
                id: "q-miss".into(),
                query: "missing".into(),
                expected: vec![d_cust.clone()],
                hits: vec![],
            },
            ScoreInput {
                id: "q-two-expected".into(),
                query: "guides".into(),
                expected: vec![d_alt1.clone(), d_alt2.clone()],
                hits: vec![
                    d_other.clone(),
                    d_deploy.clone(),
                    d_alt2.clone(),
                    d_alt1.clone(),
                ],
            },
            ScoreInput {
                id: "ctrl-clean".into(),
                query: "unrelated".into(),
                expected: vec![],
                hits: vec![],
            },
            ScoreInput {
                id: "ctrl-noisy".into(),
                query: "noisy".into(),
                expected: vec![],
                hits: vec![d_other.clone()],
            },
        ];

        let report = score(&inputs, 5).unwrap();
        assert_eq!(report.k, 5);
        assert_eq!(report.questions.len(), 6);
        assert_eq!(report.questions[0].rank, Some(1));
        assert_eq!(report.questions[0].hits, 2);
        assert_eq!(report.questions[1].rank, Some(2));
        assert_eq!(report.questions[1].hits, 3);
        assert_eq!(report.questions[2].rank, None);
        assert_eq!(report.questions[2].hits, 0);
        assert_eq!(report.questions[3].rank, Some(3));
        assert_eq!(report.questions[3].hits, 4);
        assert!(report.questions[4].control);
        assert_eq!(report.questions[4].rank, None);
        assert_eq!(report.questions[4].hits, 0);
        assert!(report.questions[5].control);
        assert_eq!(report.questions[5].rank, None);
        assert_eq!(report.questions[5].hits, 1);

        let t = &report.totals;
        assert_eq!(t.questions, 4);
        assert_eq!(t.found_at_1, 1);
        assert_eq!(t.found_at_k, 3);
        assert!(approx_eq(t.recall_at_1, 1.0 / 4.0), "{}", t.recall_at_1);
        assert!(approx_eq(t.recall_at_k, 3.0 / 4.0), "{}", t.recall_at_k);
        let expected_mrr = (1.0 + 0.5 + 0.0 + (1.0 / 3.0)) / 4.0;
        assert!(
            approx_eq(t.mrr_at_k, expected_mrr),
            "got {}, expected {}",
            t.mrr_at_k,
            expected_mrr
        );
        assert_eq!(t.zero_hits, 1);
        assert_eq!(t.controls, 2);
        assert_eq!(t.controls_with_hits, 1);
    }

    #[test]
    fn duplicate_doc_hits_are_ranked_by_distinct_doc() {
        let a = DocKey::project("acme", "WEB", "a");
        let b = DocKey::project("acme", "WEB", "b");
        let c = DocKey::project("acme", "WEB", "c");

        // `a` appears 3 times (e.g. 3 matching sections), then `b`, then `c`.
        // Distinct doc order is [a, b, c], so `b` is rank 2 (within k = 2),
        // and `c` is rank 3 (missed at k = 2).
        let hits = vec![a.clone(), a.clone(), a.clone(), b.clone(), c.clone()];
        assert_eq!(
            first_expected_rank(&hits, std::slice::from_ref(&b), 2),
            Some(2)
        );
        assert_eq!(
            first_expected_rank(&hits, std::slice::from_ref(&c), 2),
            None
        );
        assert_eq!(
            first_expected_rank(&hits, std::slice::from_ref(&c), 3),
            Some(3)
        );

        // Scoring reflects rank 2 (rr = 0.5) and preserves returned hit count (5).
        let report = score(
            &[ScoreInput {
                id: "sec".into(),
                query: "q".into(),
                expected: vec![b],
                hits,
            }],
            2,
        )
        .unwrap();
        assert_eq!(report.questions[0].rank, Some(2));
        assert_eq!(report.questions[0].hits, 5);
        assert!(approx_eq(report.totals.mrr_at_k, 0.5));
    }

    #[test]
    fn controls_only_produces_zero_rates_not_nan() {
        let report = score(
            &[ScoreInput {
                id: "c1".into(),
                query: "nothing".into(),
                expected: vec![],
                hits: vec![],
            }],
            5,
        )
        .unwrap();
        assert_eq!(report.totals.questions, 0);
        assert_eq!(report.totals.recall_at_1, 0.0);
        assert_eq!(report.totals.recall_at_k, 0.0);
        assert_eq!(report.totals.mrr_at_k, 0.0);
        assert_eq!(report.totals.controls, 1);
        assert_eq!(report.totals.controls_with_hits, 0);
    }

    #[test]
    fn miss_with_hits_does_not_count_in_zero_hits() {
        let d_expected = DocKey::project("acme", "WEB", "runbooks/deploy");
        let d_wrong1 = DocKey::project("acme", "WEB", "notes/one");
        let d_wrong2 = DocKey::project("acme", "WEB", "notes/two");

        let report = score(
            &[
                ScoreInput {
                    id: "miss-with-hits".into(),
                    query: "deploy".into(),
                    expected: vec![d_expected.clone()],
                    hits: vec![d_wrong1, d_wrong2],
                },
                ScoreInput {
                    id: "miss-zero-hits".into(),
                    query: "nothing".into(),
                    expected: vec![d_expected],
                    hits: vec![],
                },
            ],
            5,
        )
        .unwrap();

        assert_eq!(report.questions[0].rank, None);
        assert_eq!(report.questions[0].hits, 2);
        assert_eq!(report.questions[1].rank, None);
        assert_eq!(report.questions[1].hits, 0);
        assert_eq!(report.totals.questions, 2);
        assert_eq!(report.totals.found_at_1, 0);
        assert_eq!(report.totals.found_at_k, 0);
        assert_eq!(report.totals.zero_hits, 1);
    }

    #[test]
    fn k_zero_is_rejected() {
        assert!(score(&[], 0).is_err());
    }

    #[test]
    fn malformed_question_files_are_refused() {
        // Unknown top-level key
        let err = parse_questions(
            r#"
            extra = true
            [[question]]
            id = "q1"
            query = "deploy"
            expect = [{ project = "WEB", path = "a" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown field"),
            "expected unknown field error, got: {err:#}"
        );

        // Unknown key inside [[question]]
        let err = parse_questions(
            r#"
            [[question]]
            id = "q1"
            query = "deploy"
            bogus = 123
            expect = [{ project = "WEB", path = "a" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown field"),
            "expected unknown field error, got: {err:#}"
        );

        // Unknown key inside expect entry
        let err = parse_questions(
            r#"
            [[question]]
            id = "q1"
            query = "deploy"
            expect = [{ project = "WEB", path = "a", section = "top" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown field"),
            "expected unknown field error, got: {err:#}"
        );

        // Duplicate id
        let err = parse_questions(
            r#"
            [[question]]
            id = "dup"
            query = "first"
            expect = [{ project = "WEB", path = "a" }]

            [[question]]
            id = "dup"
            query = "second"
            expect = [{ project = "WEB", path = "b" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("duplicate question id"),
            "expected duplicate id error, got: {err:#}"
        );

        // Neither project nor customer on expected doc
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "q1"
                query = "deploy"
                expect = [{ path = "a" }]
                "#,
            )
            .is_err()
        );

        // Both project and customer on expected doc
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "q1"
                query = "deploy"
                expect = [{ customer = "acme", project = "WEB", path = "a" }]
                "#,
            )
            .is_err()
        );

        // Missing expect key
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "q1"
                query = "deploy"
                "#,
            )
            .is_err()
        );

        // Empty question list
        assert!(parse_questions("question = []").is_err());

        // Empty id
        let err = parse_questions(
            r#"
            [[question]]
            id = ""
            query = "deploy"
            expect = [{ project = "WEB", path = "a" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("id must not be empty"),
            "expected empty id error, got: {err:#}"
        );
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "   "
                query = "deploy"
                expect = [{ project = "WEB", path = "a" }]
                "#,
            )
            .is_err()
        );

        // Empty query
        let err = parse_questions(
            r#"
            [[question]]
            id = "q1"
            query = ""
            expect = [{ project = "WEB", path = "a" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("query must not be empty"),
            "expected empty query error, got: {err:#}"
        );
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "q1"
                query = "   "
                expect = [{ project = "WEB", path = "a" }]
                "#,
            )
            .is_err()
        );

        // Empty expected doc path
        let err = parse_questions(
            r#"
            [[question]]
            id = "q1"
            query = "deploy"
            expect = [{ project = "WEB", path = "" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("path must not be empty"),
            "expected empty path error, got: {err:#}"
        );
        assert!(
            parse_questions(
                r#"
                [[question]]
                id = "q1"
                query = "deploy"
                expect = [{ project = "WEB", path = "   " }]
                "#,
            )
            .is_err()
        );

        // Both project and customer scope on a question
        let err = parse_questions(
            r#"
            [[question]]
            id = "q1"
            query = "deploy"
            customer = "acme"
            project = "WEB"
            expect = [{ project = "WEB", path = "a" }]
            "#,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("not both"),
            "expected scope conflict error, got: {err:#}"
        );
    }

    #[test]
    fn customer_and_project_docs_with_same_path_are_distinct() {
        let cust_doc = DocKey::customer("acme", "readme");
        let proj_doc = DocKey::project("acme", "WEB", "readme");
        assert_ne!(cust_doc, proj_doc);
        assert_eq!(
            first_expected_rank(&[proj_doc], std::slice::from_ref(&cust_doc), 5),
            None
        );
    }
}
