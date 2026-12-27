//! The client's capability registration (design section 7): its id, the
//! tags and facts it registers, and which headless workers run without
//! `[isolation]` (section 2, "Who can reach the socket").

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::config::Config;

/// `<state_dir>/client-id`.
pub const CLIENT_ID_FILE: &str = "client-id";

/// The client's registry id, made and kept on first use.
pub fn client_id(state_dir: &Path) -> Result<String> {
    let p = state_dir.join(CLIENT_ID_FILE);
    if let Ok(t) = std::fs::read_to_string(&p) {
        let t = t.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    let id = new_uuid();
    super::state::write_text(&p, &format!("{id}\n"))
        .with_context(|| format!("writing {}", p.display()))?;
    Ok(id)
}

/// A random (version 4) UUID.
pub fn new_uuid() -> String {
    let mut b = [0u8; 16];
    // SAFETY: getentropy writes `b.len()` (at most 256) bytes into `b`.
    let ok = unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) } == 0;
    if !ok {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            ^ u128::from(std::process::id());
        b = n.to_ne_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// The workers `list_workers` reports as allowed headless on this client.
pub fn headless_workers(cfg: &Config) -> Vec<(&str, &crate::config::WorkerConfig)> {
    cfg.workers
        .iter()
        .filter(|(n, w)| w.check(n, cfg.allow_api_billing).is_ok())
        .map(|(n, w)| (n.as_str(), w))
        .collect()
}

/// Whether the platform has a worker sandbox at all.
pub fn platform_sandbox() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

/// The headless workers whose jobs on `project` would run without the
/// sandbox. A worker `[isolation]` refuses (a codex worker with isolation
/// on) never runs, so it is not one of them.
pub fn unsandboxed_workers(cfg: &Config, project: &str) -> Vec<String> {
    headless_workers(cfg)
        .into_iter()
        .filter(|(n, w)| {
            !platform_sandbox() || matches!(cfg.isolation.for_job(n, &w.agent, project), Ok(None))
        })
        .map(|(n, _)| n.to_string())
        .collect()
}

/// Why `[leads]` may not launch for `project`, if it may not: a headless
/// worker without isolation and no `allow_unsandboxed_workers`.
pub fn unsandboxed_refusal(cfg: &Config, project: &str) -> Option<String> {
    if cfg.leads.allow_unsandboxed_workers {
        return None;
    }
    let w = unsandboxed_workers(cfg, project);
    (!w.is_empty()).then(|| {
        format!(
            "headless worker(s) {} run without [isolation] for {project}, so a job could reach \
             the leads' tmux socket and type into the lead; turn [isolation] on for them, or set \
             [leads] allow_unsandboxed_workers = true to accept it",
            w.join(", ")
        )
    })
}

/// The capability tags of this client under `cfg`.
pub fn tags(cfg: &Config) -> Vec<String> {
    let mut t = Vec::new();
    match std::env::consts::OS {
        "macos" => t.push("os:macos".to_string()),
        os => t.push(format!("os:{os}")),
    }
    t.push(format!("arch:{}", std::env::consts::ARCH));
    for (n, w) in headless_workers(cfg) {
        t.push(format!("worker:{n}"));
        if platform_sandbox() && matches!(cfg.isolation.for_job(n, &w.agent, ""), Ok(Some(_))) {
            t.push(format!("isolated:{n}"));
        }
    }
    for l in &cfg.leads.labels {
        t.push(format!("label:{l}"));
    }
    t.sort();
    t.dedup();
    t
}

/// Cores and memory, for display only.
pub fn facts() -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    if let Ok(n) = std::thread::available_parallelism() {
        m.insert("cores".into(), Value::from(n.get() as u64));
    }
    if let Some(b) = memory_bytes() {
        m.insert("mem_gb".into(), Value::from(b >> 30));
    }
    m
}

#[cfg(target_os = "linux")]
fn memory_bytes() -> Option<u64> {
    let t = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = t.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

#[cfg(target_os = "macos")]
fn memory_bytes() -> Option<u64> {
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: hw.memsize is a u64; `v` and `len` describe its buffer.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0).then_some(v)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    const WORKERS: &str = r#"
        [workers.claude]
        agent = "claude-code"
        model = "m"
        billing = "subscription"
        headless = true
        command = ["claude", "-p", "{prompt}"]

        [workers.human]
        agent = "claude-code"
        model = "m"
        billing = "subscription"
        headless = false
        command = ["claude"]
    "#;

    #[test]
    fn the_id_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let a = client_id(tmp.path()).unwrap();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert_eq!(client_id(tmp.path()).unwrap(), a);
    }

    #[test]
    fn tags_name_headless_workers_isolation_and_labels() {
        let c = cfg(&format!(
            "{WORKERS}\n[leads]\nlabels = [\"gpu\"]\n[isolation]\nenabled = true\n"
        ));
        let t = tags(&c);
        assert!(t.contains(&"worker:claude".to_string()), "{t:?}");
        assert!(!t.iter().any(|x| x.ends_with(":human")), "{t:?}");
        assert!(t.contains(&"label:gpu".to_string()));
        assert!(t.iter().any(|x| x.starts_with("os:")));
        assert!(t.iter().any(|x| x.starts_with("arch:")));
        if platform_sandbox() {
            assert!(t.contains(&"isolated:claude".to_string()));
        }
        assert!(facts().contains_key("cores"));
    }

    #[test]
    fn unsandboxed_workers_refuse_leads_unless_allowed() {
        let off = cfg(WORKERS);
        let r = unsandboxed_refusal(&off, "AB").unwrap();
        assert!(
            r.contains("claude") && r.contains("allow_unsandboxed_workers"),
            "{r}"
        );
        let allowed = cfg(&format!(
            "{WORKERS}\n[leads]\nallow_unsandboxed_workers = true\n"
        ));
        assert!(unsandboxed_refusal(&allowed, "AB").is_none());
        let isolated = cfg(&format!("{WORKERS}\n[isolation]\nenabled = true\n"));
        assert_eq!(
            unsandboxed_refusal(&isolated, "AB").is_none(),
            platform_sandbox()
        );
        // A project-level switch that turns isolation off for one project.
        let one_off = cfg(&format!(
            "{WORKERS}\n[isolation]\nenabled = true\n[isolation.projects.AB]\nenabled = false\n"
        ));
        assert!(unsandboxed_refusal(&one_off, "AB").is_some());
        assert_eq!(
            unsandboxed_refusal(&one_off, "WEB").is_none(),
            platform_sandbox()
        );
        // No headless worker: nothing can reach the socket.
        assert!(unsandboxed_refusal(&Config::default(), "AB").is_none());
    }
}
