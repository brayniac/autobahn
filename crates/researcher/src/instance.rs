//! Instance directories: one directory holding an instance's
//! `config.toml`, database, profiles, digests and logs.
//!
//! `config.toml` (every key optional; an unknown key is an error):
//!
//! ```toml
//! db = "researcher.db"        # relative paths are relative to the directory
//! profiles = "profiles"
//! digest = "digest"
//! logs = "logs"
//! # Paper source: OAI-PMH harvests (the default; `source = "oai"` says so
//! # explicitly), RSS daily ingest (`source = "rss"`), Atom API date-window
//! # backfill (`source = "atom"`), or another instance's `serve`:
//! from = "http://producer.example:8095"
//!
//! [judge]
//! url = "http://127.0.0.1:8090/v1"
//! model = "Qwen/Qwen4-35B-A3B/gguf/q4_k_m"
//! token_file = "judge-token"
//! profile_categories = true   # judge only papers in the profile's
//!                             # categories; default false, every paper
//!
//! [autobahn]                  # for match post and match feedback
//! url = "https://autobahn.example"   # the server; requests go to <url>/mcp
//! token_file = "autobahn-token"
//! post_from = "2026-12-15"    # match post posts flags from this date on;
//!                             # unset, nothing is posted
//! ```

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::stream::normalise_source;

/// Database file when neither `--db` nor an instance names one.
pub const DEFAULT_DB: &str = "researcher.db";
/// Profiles directory when neither `--profiles` nor an instance names one.
pub const DEFAULT_PROFILES: &str = "profiles";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    db: Option<PathBuf>,
    profiles: Option<PathBuf>,
    digest: Option<PathBuf>,
    logs: Option<PathBuf>,
    source: Option<String>,
    from: Option<String>,
    #[serde(default)]
    judge: JudgeConfig,
    autobahn: Option<AutobahnConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct JudgeConfig {
    url: Option<String>,
    model: Option<String>,
    token_file: Option<PathBuf>,
    #[serde(default)]
    profile_categories: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutobahnConfig {
    url: String,
    token_file: PathBuf,
    post_from: Option<String>,
}

/// Where `fetch` gets paper metadata.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Harvest arXiv over OAI-PMH (with automatic Atom API fallback on
    /// unreachable errors unless `--no-fallback` or `--source oai` is given).
    Oai,
    /// Ingest daily arXiv announcements from RSS with Atom API enrichment.
    Rss,
    /// Backfill arXiv date windows directly over the Atom API.
    Atom,
    /// Pull the `/stream` of the `serve` at this base URL.
    Stream(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Autobahn {
    pub url: String,
    pub token_file: PathBuf,
    /// First digest date (UTC) whose flags `match post` posts. None: posting
    /// is not enabled.
    pub post_from: Option<chrono::NaiveDate>,
}

/// Explicit command-line (or environment) values, which win over
/// `config.toml`.
#[derive(Debug, Default)]
pub struct Overrides {
    pub db: Option<PathBuf>,
    pub profiles: Option<PathBuf>,
    pub digest: Option<PathBuf>,
    pub logs: Option<PathBuf>,
}

/// The settings every command reads, resolved from the flags and, with
/// `--instance`, the instance's `config.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The instance directory, absolute, if one was given.
    pub instance: Option<PathBuf>,
    pub db: PathBuf,
    pub profiles: PathBuf,
    pub digest: Option<PathBuf>,
    pub logs: Option<PathBuf>,
    pub source: Source,
    pub judge_url: Option<String>,
    pub judge_model: Option<String>,
    pub judge_token_file: Option<PathBuf>,
    /// `match judge` over a date range skips papers in none of a profile's
    /// categories.
    pub judge_profile_categories: bool,
    pub autobahn: Option<Autobahn>,
}

/// Resolve the settings. With no instance, every value is the flag's or
/// the built-in default (`researcher.db` and `profiles` in the current
/// directory, OAI harvests). With an
/// instance, `<instance>/config.toml` must exist; its paths are relative to
/// the instance directory, and each defaults to `researcher.db`,
/// `profiles`, `digest` and `logs` there. A flag wins over config.toml.
pub fn resolve(instance: Option<&Path>, o: Overrides) -> Result<Settings> {
    let Some(dir) = instance else {
        return Ok(Settings {
            instance: None,
            db: o.db.unwrap_or_else(|| DEFAULT_DB.into()),
            profiles: o.profiles.unwrap_or_else(|| DEFAULT_PROFILES.into()),
            digest: o.digest,
            logs: o.logs,
            source: Source::Oai,
            judge_url: None,
            judge_model: None,
            judge_token_file: None,
            judge_profile_categories: false,
            autobahn: None,
        });
    };
    let dir = std::fs::canonicalize(dir)
        .with_context(|| format!("instance directory {}", dir.display()))?;
    let path = dir.join("config.toml");
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}; an instance needs one", path.display()))?;
    let c: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let at = |p: Option<PathBuf>, default: &str| dir.join(p.unwrap_or_else(|| default.into()));
    let source = match (c.source.as_deref(), c.from) {
        (Some(_), Some(_)) => bail!("{}: set source or from, not both", path.display()),
        (Some("oai") | None, None) => Source::Oai,
        (Some("rss"), None) => Source::Rss,
        (Some("atom"), None) => Source::Atom,
        (Some(other), None) => bail!(
            "{}: source must be \"oai\", \"rss\" or \"atom\" (or set from = \"<URL>\" instead): {other:?}",
            path.display()
        ),
        (None, Some(url)) => Source::Stream(
            normalise_source(&url).with_context(|| format!("{}: from", path.display()))?,
        ),
    };
    if let Some(url) = &c.judge.url {
        check_http_url(url).with_context(|| format!("{}: [judge] url", path.display()))?;
    }
    if c.judge
        .model
        .as_deref()
        .is_some_and(|m| m.trim().is_empty())
    {
        bail!("{}: [judge] model is empty", path.display());
    }
    let autobahn = match c.autobahn {
        None => None,
        Some(a) => {
            check_http_url(&a.url)
                .with_context(|| format!("{}: [autobahn] url", path.display()))?;
            if a.token_file.as_os_str().is_empty() {
                bail!("{}: [autobahn] token_file is empty", path.display());
            }
            Some(Autobahn {
                url: a.url,
                token_file: dir.join(a.token_file),
                post_from: a
                    .post_from
                    .map(|d| {
                        chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").with_context(|| {
                            format!(
                                "{}: [autobahn] post_from is not a date, YYYY-MM-DD: {d:?}",
                                path.display()
                            )
                        })
                    })
                    .transpose()?,
            })
        }
    };
    Ok(Settings {
        db: o.db.unwrap_or_else(|| at(c.db, "researcher.db")),
        profiles: o.profiles.unwrap_or_else(|| at(c.profiles, "profiles")),
        digest: Some(o.digest.unwrap_or_else(|| at(c.digest, "digest"))),
        logs: Some(o.logs.unwrap_or_else(|| at(c.logs, "logs"))),
        source,
        judge_url: c.judge.url,
        judge_model: c.judge.model,
        judge_token_file: c.judge.token_file.map(|p| dir.join(p)),
        judge_profile_categories: c.judge.profile_categories,
        autobahn,
        instance: Some(dir),
    })
}

fn check_http_url(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("not a URL: {url:?}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("not an http or https URL: {url:?}");
    }
    Ok(())
}

/// Read a token file: its contents, trimmed. An empty file is an error.
pub fn read_token(path: &Path) -> Result<String> {
    let t = std::fs::read_to_string(path)
        .with_context(|| format!("reading token file {}", path.display()))?;
    let t = t.trim();
    if t.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        dir
    }

    #[test]
    fn no_instance_keeps_the_old_defaults() {
        let s = resolve(None, Overrides::default()).unwrap();
        assert_eq!(s.db, PathBuf::from("researcher.db"));
        assert_eq!(s.profiles, PathBuf::from("profiles"));
        assert_eq!(s.digest, None);
        assert_eq!(s.source, Source::Oai);
        assert_eq!(s.judge_model, None);
    }

    #[test]
    fn an_empty_config_gives_paths_inside_the_instance() {
        let d = instance("");
        let root = std::fs::canonicalize(d.path()).unwrap();
        let s = resolve(Some(d.path()), Overrides::default()).unwrap();
        assert_eq!(s.db, root.join("researcher.db"));
        assert_eq!(s.profiles, root.join("profiles"));
        assert_eq!(s.digest, Some(root.join("digest")));
        assert_eq!(s.logs, Some(root.join("logs")));
        assert_eq!(s.source, Source::Oai);
    }

    #[test]
    fn config_values_and_flag_overrides() {
        let d = instance(
            r#"
db = "state/papers.db"
profiles = "/abs/profiles"
digest = "out"
from = "http://producer.lan:8095/"
[judge]
url = "http://gateway.lan/v1"
model = "m"
token_file = "judge-token"
[autobahn]
url = "https://tracker.lan"
token_file = "ab-token"
post_from = "2026-12-15"
"#,
        );
        let root = std::fs::canonicalize(d.path()).unwrap();
        let s = resolve(Some(d.path()), Overrides::default()).unwrap();
        assert_eq!(s.db, root.join("state/papers.db"));
        assert_eq!(s.profiles, PathBuf::from("/abs/profiles"));
        assert_eq!(s.digest, Some(root.join("out")));
        assert_eq!(s.source, Source::Stream("http://producer.lan:8095".into()));
        assert_eq!(s.judge_url.as_deref(), Some("http://gateway.lan/v1"));
        assert_eq!(s.judge_token_file, Some(root.join("judge-token")));
        assert_eq!(
            s.autobahn,
            Some(Autobahn {
                url: "https://tracker.lan".into(),
                token_file: root.join("ab-token"),
                post_from: Some(chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()),
            })
        );
        let s = resolve(
            Some(d.path()),
            Overrides {
                db: Some("other.db".into()),
                profiles: Some("p".into()),
                digest: Some("d".into()),
                logs: None,
            },
        )
        .unwrap();
        assert_eq!(s.db, PathBuf::from("other.db"));
        assert_eq!(s.profiles, PathBuf::from("p"));
        assert_eq!(s.digest, Some(PathBuf::from("d")));
    }

    #[test]
    fn profile_categories_is_off_unless_set() {
        for (config, want) in [
            ("", false),
            ("[judge]\nmodel = \"m\"\n", false),
            ("[judge]\nprofile_categories = true\n", true),
        ] {
            let d = instance(config);
            let s = resolve(Some(d.path()), Overrides::default()).unwrap();
            assert_eq!(s.judge_profile_categories, want, "{config:?}");
        }
        let none = resolve(None, Overrides::default()).unwrap();
        assert!(!none.judge_profile_categories);
    }

    #[test]
    fn rss_source_config_resolves_to_rss() {
        let d = instance("source = \"rss\"\n");
        let s = resolve(Some(d.path()), Overrides::default()).unwrap();
        assert_eq!(s.source, Source::Rss);
    }

    #[test]
    fn atom_source_config_resolves_to_atom() {
        let d = instance("source = \"atom\"\n");
        let s = resolve(Some(d.path()), Overrides::default()).unwrap();
        assert_eq!(s.source, Source::Atom);
    }

    #[test]
    fn bad_configs_are_rejected() {
        for bad in [
            "typo = 1",
            "source = \"oai\"\nfrom = \"http://x\"",
            "source = \"rss\"\nfrom = \"http://x\"",
            "source = \"atom\"\nfrom = \"http://x\"",
            "source = \"arxiv\"",
            "from = \"ftp://x\"",
            "[autobahn]\nurl = \"http://x\"",
            "[autobahn]\nurl = \"nope\"\ntoken_file = \"t\"",
            "[judge]\nurl = \"nope\"",
            "[autobahn]\nurl = \"http://x\"\ntoken_file = \"t\"\npost_from = \"2026-13-01\"",
            "[autobahn]\nurl = \"http://x\"\ntoken_file = \"t\"\npost_from = \"soon\"",
        ] {
            let d = instance(bad);
            assert!(
                resolve(Some(d.path()), Overrides::default()).is_err(),
                "accepted {bad:?}"
            );
        }
        let missing = tempfile::tempdir().unwrap();
        assert!(resolve(Some(missing.path()), Overrides::default()).is_err());
    }
}
