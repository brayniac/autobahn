//! The Antigravity (`agy`) model list, so that an `agy` session records the
//! model *id* and not the display name it was told.
//!
//! An interactive `agy` session knows its model only by the name agy shows
//! it, and writes that name into the `model` argument of `pickup` and
//! `checkpoint`: the AB-533 round trip recorded "Gemini 4 Hydrogen (High)"
//! where every other agent records an id (`gemini-4-hydrogen-high`); see
//! `docs/agents.md`, "Antigravity as a worker: what was tried" (AB-79). agy
//! sends no model in the MCP request's `_meta` (only Codex does) and sets no
//! model variable in the environment of the MCP server it starts, so the id
//! is available in one place only: agy's own list. `agy models` prints one
//! `<id>\t<display name>` row per model on stdout (its progress line goes to
//! stderr), and it takes about a second on a signed-in machine.
//!
//! A headless worker does not come through here: dispatch and the supervisor
//! record the `model` of its `client.toml` entry, which is already an id
//! (`dispatch.rs`, `supervisor.rs::load`).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The Antigravity CLI. The MCP server runs on the machine of the `agy` that
/// started it, so it is on `PATH`.
const AGY: &str = "agy";

/// How long a fetched list is kept. The list changes when agy or its model
/// catalog changes, not during a session.
const TTL: Duration = Duration::from_secs(60 * 30);

/// How long to wait after a fetch that returned no rows (no `agy` on `PATH`,
/// not signed in, no network) before asking again.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 10);

/// How long to wait for `agy models`. A call must not stall a checkpoint for
/// longer than this; the same bound covers a CLI that stops answering.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// One row of `agy models`: the id to record, and the name the model sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub display: String,
}

/// Parse the rows of `agy models`. A row is `<id>\t<display name>`; a line
/// with no tab, or with an empty id or name, is not a row and is skipped.
pub fn parse_models(out: &str) -> Vec<Model> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let Some((id, display)) = line.split_once('\t') else {
            continue;
        };
        let (id, display) = (id.trim(), display.trim());
        if id.is_empty() || display.is_empty() {
            continue;
        }
        if !rows.iter().any(|m: &Model| m.id == id) {
            rows.push(Model {
                id: id.to_string(),
                display: display.to_string(),
            });
        }
    }
    rows
}

/// `s` lower-cased with every character that is not an ASCII letter or digit
/// dropped, and with the digits kept or dropped. An agy display name and its
/// id differ by case and punctuation, and sometimes by a digit the name
/// leaves out: with the digits kept, "Claude Opus 5.5 (High)" and
/// `claude-opus-5-5-high` are the same key, and with the digits dropped,
/// "Gemini Neon (High)" and `gemini-4-neon-high` are the same key.
fn key(s: &str, keep_digits: bool) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .filter(|c| keep_digits || !c.is_ascii_digit())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// The id `given` names in `models`, or `None` when it names no row or more
/// than one, in this order:
///
/// 1. an id names its own row;
/// 2. the display name, read off the list and compared ignoring case, which
///    is how a name like "Orchestrator (Carbon)" reaches
///    `gemini-pro-orchestrator`;
/// 3. [`key`] of the id, digits kept: the name quotes the id, as "Gemini 4
///    Hydrogen (High)" did while that name was current, and as "Claude Opus
///    5.5 (High)" does;
/// 4. [`key`] of the id, digits dropped: the name leaves a digit out, as
///    "Gemini Neon (High)" does for `gemini-4-neon-high`.
///
/// A step that matches two rows is a tie and is not guessed; the next step is
/// tried only when the one before matched none.
pub fn resolve(models: &[Model], given: &str) -> Option<String> {
    let given = given.trim();
    if given.is_empty() {
        return None;
    }
    if let Some(m) = models.iter().find(|m| m.id == given) {
        return Some(m.id.clone());
    }
    let named: Vec<&Model> = models
        .iter()
        .filter(|m| m.display.eq_ignore_ascii_case(given))
        .collect();
    match named.len() {
        1 => return Some(named[0].id.clone()),
        0 => {}
        _ => return None,
    }
    for keep_digits in [true, false] {
        let k = key(given, keep_digits);
        if k.is_empty() {
            return None;
        }
        let hits: Vec<&Model> = models
            .iter()
            .filter(|m| key(&m.id, keep_digits) == k)
            .collect();
        match hits.len() {
            1 => return Some(hits[0].id.clone()),
            0 => continue,
            _ => return None,
        }
    }
    None
}

/// Whether `model` is a name to map rather than an id to leave alone. An agy
/// model id is lower-case letters, digits and separators, so a space, a
/// bracket or a capital letter means the session wrote what agy shows it.
pub fn looks_like_display_name(model: &str) -> bool {
    model
        .chars()
        .any(|c| c.is_ascii_uppercase() || c.is_whitespace() || matches!(c, '(' | ')'))
}

/// Whether this client works for Antigravity. `scripts/connect-agent agy`
/// registers the MCP server with `--agent antigravity`; the CLI's own name is
/// accepted too.
pub fn is_antigravity(agent: &str) -> bool {
    agent.eq_ignore_ascii_case("antigravity") || agent.eq_ignore_ascii_case("agy")
}

/// A read of `agy models`, with when it happened. An empty list is a read
/// that returned nothing, kept so that a machine with no `agy` is asked
/// again no sooner than [`RETRY_AFTER`].
struct Fetched {
    at: Instant,
    list: Vec<Model>,
}

static LIST: OnceLock<Mutex<Option<Fetched>>> = OnceLock::new();

/// The model id to record for a session of agent `agent` that gave `model`.
///
/// `model` comes back unchanged unless this is an Antigravity session, what
/// it gave looks like a display name, and agy's list maps it to exactly one
/// id. Nothing is ever dropped: when the list cannot be read or names no row
/// (a renamed or brand new model), the session's own text is recorded, which
/// is what every agent before this one recorded.
pub async fn model_id(agent: &str, model: &str) -> String {
    if !is_antigravity(agent) || !looks_like_display_name(model) {
        return model.to_string();
    }
    match resolve(&models().await, model) {
        Some(id) if id == model => model.to_string(),
        Some(id) => {
            tracing::debug!("agy: recorded {id} for the model named {model:?}");
            id
        }
        None => {
            tracing::warn!(
                "agy: recorded the model {model:?} as given: no single id in `agy models` \
                 for that name"
            );
            model.to_string()
        }
    }
}

/// agy's model list, fetched at most once per [`TTL`] per process. A tool
/// call must not fail because of this cache, so a poisoned lock is taken
/// as-is.
async fn models() -> Vec<Model> {
    let slot = LIST.get_or_init(Default::default);
    {
        let cached = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(fetched) = cached.as_ref() {
            let after = if fetched.list.is_empty() {
                RETRY_AFTER
            } else {
                TTL
            };
            if fetched.at.elapsed() < after {
                return fetched.list.clone();
            }
        }
    }
    let list = fetch().await;
    let fetched = Fetched {
        at: Instant::now(),
        list: list.clone(),
    };
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fetched);
    list
}

/// Ask agy for its models. Any failure is no list, so that a checkpoint
/// still records what the session gave.
async fn fetch() -> Vec<Model> {
    let out = tokio::process::Command::new(AGY)
        .arg("models")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(FETCH_TIMEOUT, out).await {
        Ok(Ok(o)) if o.status.success() => {
            let rows = parse_models(&String::from_utf8_lossy(&o.stdout));
            if rows.is_empty() {
                tracing::warn!("`agy models` returned no rows");
            }
            rows
        }
        Ok(Ok(o)) => {
            tracing::warn!(
                "`agy models` failed ({}): {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            );
            Vec::new()
        }
        Ok(Err(e)) => {
            tracing::warn!("cannot run `agy models`: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("`agy models` took over {} s", FETCH_TIMEOUT.as_secs());
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `agy models` output of 2026-12-19, trimmed to the rows the tests
    /// name, in the CLI's own order.
    const MODELS: &str = "gemini-4-neon-high\tGemini Neon (High)\n\
        gemini-4-neon-low\tGemini Neon (Low)\n\
        gemini-4-carbon-high\tGemini Carbon (High)\n\
        gemini-helium-high\tGemini Helium (High)\n\
        gemini-4-hydrogen-high\tGemini Hydrogen (High)\n\
        gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
        claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
        claude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)\n";

    fn table() -> Vec<Model> {
        parse_models(MODELS)
    }

    #[test]
    fn rows_are_id_tab_display_name() {
        let m = table();
        assert_eq!(m.len(), 8);
        assert_eq!(m[0].id, "gemini-4-neon-high");
        assert_eq!(m[0].display, "Gemini Neon (High)");
        // A line that is not a row is skipped: the CLI's own progress line
        // (which it prints on stderr), a line with no tab, an empty row.
        let noisy = parse_models(
            "Fetching available models...\n\n\
            no tab here\n\tmissing id\nid-without-a-name\t\ngemini-x\tGemini X\n",
        );
        assert_eq!(
            noisy,
            vec![Model {
                id: "gemini-x".into(),
                display: "Gemini X".into()
            }]
        );
    }

    #[test]
    fn a_display_name_maps_to_the_id_of_its_row() {
        let m = table();
        // What a session says today. The display name leaves out the digit
        // the id carries.
        assert_eq!(
            resolve(&m, "Gemini Neon (High)").as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(
            resolve(&m, "Gemini Hydrogen (High)").as_deref(),
            Some("gemini-4-hydrogen-high")
        );
        assert_eq!(
            resolve(&m, "Claude Opus 5.5 (High)").as_deref(),
            Some("claude-opus-5-5-high")
        );
        // A name whose id is not a rearrangement of it at all: matched off
        // the list's own display column.
        assert_eq!(
            resolve(&m, "Orchestrator (Carbon)").as_deref(),
            Some("gemini-pro-orchestrator")
        );
        // The same name in another case, as a model that retyped it gives it.
        assert_eq!(
            resolve(&m, "gemini helium (high)").as_deref(),
            Some("gemini-helium-high")
        );
        // Surrounding space from a model that wrote it roughly.
        assert_eq!(
            resolve(&m, "  Gemini Carbon (High)  ").as_deref(),
            Some("gemini-4-carbon-high")
        );
    }

    #[test]
    fn a_name_is_matched_on_the_id_when_the_list_no_longer_shows_it() {
        // An agy that renamed its models: the display column says something
        // else entirely, so only the id's own text is left. The name leaves
        // out the digit the id carries, which is the last thing dropped.
        let m =
            parse_models("gemini-4-neon-high\tNeon Prime\ngemini-4-neon-low\tNeon Prime (Low)\n");
        assert_eq!(
            resolve(&m, "Gemini Neon (High)").as_deref(),
            Some("gemini-4-neon-high")
        );
        // and the digit is dropped last: a name that quotes one id is never
        // read as another one whose text is the same apart from that digit.
        assert_eq!(
            resolve(&m, "gemini-4-neon-low").as_deref(),
            Some("gemini-4-neon-low")
        );
    }

    #[test]
    fn an_id_that_names_a_row_maps_to_itself() {
        let m = table();
        assert_eq!(
            resolve(&m, "gemini-4-hydrogen-high").as_deref(),
            Some("gemini-4-hydrogen-high")
        );
        assert_eq!(
            resolve(&m, "claude-sonnet-5-5-low").as_deref(),
            Some("claude-sonnet-5-5-low")
        );
    }

    #[test]
    fn the_name_an_older_agy_used_still_maps() {
        // AB-533 recorded "Gemini 4 Hydrogen (High)" (docs/agents.md); agy
        // has since shown the same model as "Gemini Hydrogen (High)". The
        // older name quotes the id, so it maps against today's list.
        assert_eq!(
            resolve(&table(), "Gemini 4 Hydrogen (High)").as_deref(),
            Some("gemini-4-hydrogen-high")
        );
    }

    #[test]
    fn a_name_that_maps_to_no_row_or_to_two_is_not_guessed() {
        let m = table();
        // No row: a model agy added since, or a name the model invented.
        assert_eq!(resolve(&m, "Gemini Lithium (High)"), None);
        assert_eq!(resolve(&m, ""), None);
        assert_eq!(resolve(&m, "(High)"), None);
        // Two rows once the digits are dropped: agy has renamed both, so the
        // name given matches neither exactly and neither id is preferred.
        let two = parse_models(
            "gemini-4-neon-high\tNeon Alpha (High)\ngemini-5-neon-high\tNeon Beta (High)\n",
        );
        assert_eq!(resolve(&two, "Neon (High)"), None);
        // The same name twice in the list is a tie as well.
        let same = parse_models(
            "gemini-4-neon-high\tGemini Neon (High)\ngemini-5-neon-high\tGemini Neon (High)\n",
        );
        assert_eq!(resolve(&same, "Gemini Neon (High)"), None);
    }

    #[test]
    fn only_a_name_looks_like_a_display_name() {
        // An id is left alone without reading agy's list at all, so a
        // session of a model that passes its id costs no fetch.
        assert!(!looks_like_display_name("gemini-4-hydrogen-high"));
        assert!(!looks_like_display_name("claude-opus-5-5-high"));
        assert!(!looks_like_display_name("gpt-6.1-sol"));
        assert!(looks_like_display_name("Gemini Neon (High)"));
        assert!(looks_like_display_name("Gemini 4 Hydrogen (High)"));
        assert!(looks_like_display_name("Claude Opus 5.5 (High)"));
    }

    #[test]
    fn antigravity_is_matched_by_the_name_the_connector_uses() {
        assert!(is_antigravity("antigravity"));
        assert!(is_antigravity("Antigravity"));
        assert!(is_antigravity("agy"));
        assert!(!is_antigravity("claude-code"));
        assert!(!is_antigravity("codex"));
        assert!(!is_antigravity("pi"));
        // A worker named for one model is not an agent name.
        assert!(!is_antigravity("agy-hydrogen"));
    }
}
