//! The job-end call to the inference gateway (docs/inference-gateway.md, A1
//! item 10): when a `gateway = true` worker's job ends, its supervisor sends
//! `DELETE {[gateway].url}/gateway/v1/jobs/{job_id}` with the gateway token,
//! so the endpoint frees the slots it holds for the job. The job id is the
//! value the worker's requests carry as `X-Autobahn-Job`.
//!
//! The call never changes the job's outcome. A 404 means the endpoint holds
//! nothing for the job. Any other failure is returned for the caller to log.
//! The token is sent in the `Authorization` header and is in no message this
//! module returns.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Per-try timeout of the call, connection included.
pub const TRY_TIMEOUT: Duration = Duration::from_secs(3);

/// Tries of the call, the first included.
pub const TRIES: u32 = 3;

/// Wait between tries.
pub const RETRY_DELAY: Duration = Duration::from_millis(500);

/// What the job's spec records of `[gateway]` for a `gateway = true` worker,
/// so a recovery, which has no `worker_env`, can make the call. The token
/// itself is not on disk in the job's files; a recovery reads `token_file`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayJob {
    pub url: String,
    pub token_file: std::path::PathBuf,
}

/// Read the token from `token_file` with trailing whitespace removed, as
/// [`crate::config::GatewayConfig::resolve`] does.
pub fn read_token(token_file: &Path) -> Result<String> {
    let t = std::fs::read_to_string(token_file)
        .with_context(|| format!("reading the gateway token file {}", token_file.display()))?;
    let t = t.trim_end_matches(['\n', '\r', ' ', '\t']);
    if t.is_empty() {
        bail!(
            "the gateway token file {} holds no token",
            token_file.display()
        );
    }
    Ok(t.to_string())
}

/// How the call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// A 2xx answer.
    Freed,
    /// A 404: the endpoint holds nothing for the job.
    NotFound,
}

/// The URL of the job-end call for `job_id` at the gateway `base`, without
/// the username and password `base` may carry: the call authenticates with
/// the token, and reqwest would send them as a second `Authorization`
/// header. The errors leave `base` out, since a password in it would reach
/// the log.
pub fn job_url(base: &str, job_id: &str) -> Result<reqwest::Url> {
    let mut u = reqwest::Url::parse(base.trim()).context("[gateway].url does not parse")?;
    // Another scheme is refused: `htp:/user:pw@host` parses with the
    // password in its path. An http or https URL has a host, so the two
    // setters below cannot fail.
    if !matches!(u.scheme(), "http" | "https") {
        bail!("[gateway].url is not an http or https URL");
    }
    let _ = u.set_username("");
    let _ = u.set_password(None);
    {
        let mut segs = u
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("[gateway].url cannot have a path"))?;
        segs.pop_if_empty()
            .extend(["gateway", "v1", "jobs", job_id]);
    }
    Ok(u)
}

/// Send the job-end call: up to `tries` tries of `try_timeout` each,
/// `retry_delay` apart. A connection failure, a timeout and a 5xx answer are
/// tried again; any other answer is final.
pub async fn end_job(
    base: &str,
    token: &str,
    job_id: &str,
    try_timeout: Duration,
    tries: u32,
    retry_delay: Duration,
) -> Result<Ended> {
    let url = job_url(base, job_id)?;
    // A redirect is an answer that is not a 2xx: a 302 to a page that
    // answers 200 has freed nothing.
    let client = reqwest::Client::builder()
        .timeout(try_timeout)
        .connect_timeout(try_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the gateway client")?;
    let tries = tries.max(1);
    let mut last = String::new();
    for n in 1..=tries {
        if n > 1 {
            tokio::time::sleep(retry_delay).await;
        }
        let r = client
            .delete(url.clone())
            .bearer_auth(token)
            .header("X-Autobahn-Job", job_id)
            .send()
            .await;
        match r {
            Ok(resp) if resp.status().is_success() => return Ok(Ended::Freed),
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                return Ok(Ended::NotFound);
            }
            Ok(resp) if resp.status().is_server_error() => {
                last = format!("answered {}", resp.status());
            }
            Ok(resp) => bail!("DELETE {url} answered {}", resp.status()),
            Err(e) => last = error_chain(e),
        }
    }
    bail!("DELETE {url} failed after {tries} tries: {last}")
}

/// `e` and each error it was caused by, joined with ": ", without the URL
/// reqwest adds, which the caller's message already has.
fn error_chain(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut parts = vec![e.to_string()];
    let mut src = std::error::Error::source(&e);
    while let Some(c) = src {
        let t = c.to_string();
        if parts.last() != Some(&t) {
            parts.push(t);
        }
        src = c.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_url_appends_to_the_base_path() {
        assert_eq!(
            job_url("http://gw:8080", "abc-1").unwrap().as_str(),
            "http://gw:8080/gateway/v1/jobs/abc-1"
        );
        assert_eq!(
            job_url("http://gw:8080/", "abc-1").unwrap().as_str(),
            "http://gw:8080/gateway/v1/jobs/abc-1"
        );
        assert_eq!(
            job_url("http://gw:8080/prefix/", "a/b").unwrap().as_str(),
            "http://gw:8080/prefix/gateway/v1/jobs/a%2Fb"
        );
    }

    /// A server on a free local port with `app`; its base URL.
    async fn serve(app: axum::Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://127.0.0.1:{port}")
    }

    const FAST: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_is_a_failure() {
        use axum::routing::{any, delete};
        let app = axum::Router::new()
            .route(
                "/gateway/v1/jobs/{job}",
                delete(|| async { axum::response::Redirect::temporary("/ok") }),
            )
            .route("/ok", any(|| async { "freed" }));
        let base = serve(app).await;
        let e = end_job(&base, "tok", "j1", FAST, 3, FAST)
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("307"), "{e:#}");
    }

    #[tokio::test]
    async fn a_failure_names_neither_the_password_nor_the_token() {
        use axum::routing::delete;
        let app = axum::Router::new().route(
            "/gateway/v1/jobs/{job}",
            delete(|| async { axum::http::StatusCode::BAD_REQUEST }),
        );
        let up = serve(app).await.replace("http://", "http://alice:hunter2@");
        // A port nothing listens on.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let down = format!("http://alice:hunter2@127.0.0.1:{port}");
        for base in [up, down] {
            let e = end_job(&base, "the-token", "j1", FAST, 2, FAST)
                .await
                .unwrap_err();
            let m = format!("{e:#}");
            assert!(!m.contains("hunter2"), "{m}");
            assert!(!m.contains("alice"), "{m}");
            assert!(!m.contains("the-token"), "{m}");
            assert!(m.contains("/gateway/v1/jobs/j1"), "{m}");
        }
    }

    #[test]
    fn an_unusable_url_is_refused_without_naming_it() {
        for base in [
            "http://alice:hunter2@127.0.0.1:99999",
            "alice:hunter2",
            "http://alice:hunter2@",
            "htp:/alice:hunter2@h",
        ] {
            let m = format!("{:#}", job_url(base, "j1").unwrap_err());
            assert!(m.contains("[gateway].url"), "{m}");
            assert!(!m.contains("hunter2") && !m.contains("alice"), "{m}");
        }
    }

    #[tokio::test]
    async fn a_password_in_the_url_is_not_sent() {
        use axum::http::{HeaderMap, StatusCode};
        let app = axum::Router::new().route(
            "/gateway/v1/jobs/{job}",
            axum::routing::delete(|h: HeaderMap| async move {
                let v: Vec<_> = h.get_all("authorization").iter().collect();
                if v.len() == 1 && v[0] == "Bearer tok" {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::BAD_REQUEST
                }
            }),
        );
        let base = serve(app).await.replace("http://", "http://alice:pw@");
        let t = Duration::from_secs(20);
        assert_eq!(
            end_job(&base, "tok", "j1", t, 1, FAST).await.unwrap(),
            Ended::Freed
        );
    }

    #[tokio::test]
    async fn a_connection_failure_gives_its_cause() {
        // On Linux a socket bound but not listening refuses a connection and
        // keeps the port, so no other process can take it before the call
        // (AB-4042). macOS drops the SYN instead, so there the port is freed
        // and taken from a dropped listener, as before.
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = held.local_addr().unwrap().port();
        if cfg!(not(target_os = "linux")) {
            drop(held);
        }
        let e = end_job(
            &format!("http://127.0.0.1:{port}"),
            "t",
            "j1",
            FAST,
            1,
            FAST,
        )
        .await
        .unwrap_err();
        let m = format!("{e:#}").to_lowercase();
        assert!(m.contains("refused"), "{m}");
    }

    #[test]
    fn read_token_trims_and_refuses_empty() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t");
        std::fs::write(&p, "tok\n").unwrap();
        assert_eq!(read_token(&p).unwrap(), "tok");
        std::fs::write(&p, " \n").unwrap();
        assert!(read_token(&p).is_err());
    }
}
