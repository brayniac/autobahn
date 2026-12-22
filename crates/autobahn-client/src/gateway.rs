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

/// The URL of the job-end call for `job_id` at the gateway `base`.
pub fn job_url(base: &str, job_id: &str) -> Result<reqwest::Url> {
    let mut u = reqwest::Url::parse(base.trim())
        .with_context(|| format!("the gateway url {base:?} does not parse"))?;
    {
        let mut segs = u
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("the gateway url {base:?} cannot have a path"))?;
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
    let client = reqwest::Client::builder()
        .timeout(try_timeout)
        .connect_timeout(try_timeout)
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
            // reqwest's error text names the URL, which carries no token.
            Err(e) => last = format!("{e}"),
        }
    }
    bail!("DELETE {url} failed after {tries} tries: {last}")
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
