//! `autobahn-client service install` (docs/design.md, "The client service",
//! AB-51): the env file, the launchd agent and the systemd user unit.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// Run `service install` with a clean environment: `HOME` is `home`, the
/// token, the profile and a worker's variable are set, and `extra` adds or
/// replaces variables.
fn install(home: &Path, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let config = home.join("client.toml");
    if !config.exists() {
        std::fs::write(
            &config,
            "[workers.w]\nagent = \"pi\"\nbilling = \"local\"\nheadless = true\n\
             command = [\"true\"]\ntoken_env = \"W_TOKEN\"\nenv = [\"W_URL\", \"W_GONE\"]\n",
        )
        .unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args(["service", "install"])
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/opt/tools/bin:/usr/bin:/bin")
        .env("AUTOBAHN_TOKEN", "secret-token")
        .env("AUTOBAHN_CONFIG", &config)
        .env("AUTOBAHN_STATE_DIR", home.join("state/autobahn-work"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude-work"))
        .env("W_TOKEN", "worker-token")
        .env("W_URL", "http://lab")
        .env("UNRELATED", "x")
        .envs(extra.iter().copied())
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn print_writes_nothing_and_redacts_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let o = install(
        tmp.path(),
        &["--print", "--kind", "systemd", "--env", "EXTRA_KEY"],
        &[("EXTRA_KEY", "extra-secret")],
    );
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    // The profile's token, a worker's token_env, a worker's env value and
    // an --env value are redacted.
    for l in [
        "AUTOBAHN_TOKEN=<redacted>",
        "W_TOKEN=<redacted>",
        "W_URL=<redacted>",
        "EXTRA_KEY=<redacted>",
    ] {
        assert!(out.lines().any(|x| x == l), "{l} missing from\n{out}");
    }
    for secret in ["secret-token", "worker-token", "http://lab", "extra-secret"] {
        assert!(!out.contains(secret), "{secret} printed in\n{out}");
    }
    // Paths and the base environment are shown.
    assert!(
        out.lines()
            .any(|x| x == "PATH=/opt/tools/bin:/usr/bin:/bin"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "CLAUDE_CONFIG_DIR={}",
            tmp.path().join(".claude-work").display()
        )),
        "{out}"
    );
    assert!(out.contains("not set here, so not written"), "{out}");
    assert!(out.contains("W_GONE"), "{out}");
    assert!(!tmp.path().join("state").exists());
    assert!(!tmp.path().join(".config").exists());
}

#[test]
fn install_writes_a_private_env_file_and_a_systemd_unit() {
    let tmp = tempfile::tempdir().unwrap();
    let o = install(tmp.path(), &["--kind", "systemd", "--every", "30"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let env_file = tmp.path().join("state/autobahn-work/service/env");
    let mode = std::fs::metadata(&env_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let env = std::fs::read_to_string(&env_file).unwrap();
    for line in [
        "AUTOBAHN_TOKEN=secret-token",
        "PATH=/opt/tools/bin:/usr/bin:/bin",
        "W_TOKEN=worker-token",
        "W_URL=http://lab",
        &format!(
            "CLAUDE_CONFIG_DIR={}",
            tmp.path().join(".claude-work").display()
        ),
        &format!(
            "AUTOBAHN_STATE_DIR={}",
            tmp.path().join("state/autobahn-work").display()
        ),
    ] {
        assert!(env.lines().any(|l| l == line), "{line} missing from\n{env}");
    }
    assert!(!env.contains("UNRELATED"), "{env}");
    // The default name is the state directory's last path component.
    let unit = tmp
        .path()
        .join(".config/systemd/user/autobahn-client-autobahn-work.service");
    let u = std::fs::read_to_string(&unit).unwrap();
    assert!(
        u.contains(&format!(
            "service --env-file {} --every 30",
            env_file.display()
        )),
        "{u}"
    );
    for l in [
        "KillMode=process",
        "Restart=on-failure",
        "WantedBy=default.target",
        "LimitNOFILE=65536",
    ] {
        assert!(u.lines().any(|x| x == l), "{l} missing from\n{u}");
    }
    assert!(!u.contains("secret-token"), "{u}");
    // Installing again replaces both.
    let o = install(tmp.path(), &["--kind", "systemd"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!std::fs::read_to_string(&unit).unwrap().contains("--every"));
}

#[test]
fn install_writes_a_launchd_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let o = install(tmp.path(), &["--kind", "launchd", "--name", "work"], &[]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    let plist = tmp
        .path()
        .join("Library/LaunchAgents/autobahn.client.work.plist");
    let p = std::fs::read_to_string(&plist).unwrap();
    assert!(p.contains("<string>autobahn.client.work</string>"), "{p}");
    assert!(p.contains("<string>--env-file</string>"), "{p}");
    assert!(
        p.contains("<key>AbandonProcessGroup</key>\n  <true/>"),
        "{p}"
    );
    assert!(p.contains("<key>SuccessfulExit</key>\n    <false/>"), "{p}");
    assert!(p.contains("service/service.log"), "{p}");
    assert!(
        p.contains("<key>ProcessType</key>\n  <string>Interactive</string>"),
        "{p}"
    );
    assert!(
        p.contains("<key>NumberOfFiles</key>\n    <integer>65536</integer>"),
        "{p}"
    );
    assert!(!p.contains("secret-token"), "{p}");
    assert!(out.contains("launchctl bootstrap"), "{out}");
    if cfg!(target_os = "macos") {
        let lint = Command::new("plutil")
            .arg("-lint")
            .arg(&plist)
            .output()
            .unwrap();
        assert!(lint.status.success(), "{}", text(&lint));
    }
}

#[test]
fn install_refuses_a_unit_for_another_state_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let o = install(tmp.path(), &["--kind", "systemd"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    // Another state directory with the same last component.
    let other = tmp.path().join("elsewhere/autobahn-work");
    let other_s = other.display().to_string();
    let o = install(
        tmp.path(),
        &["--kind", "systemd"],
        &[("AUTOBAHN_STATE_DIR", &other_s)],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("--force"), "{}", text(&o));
    assert!(!other.join("service/env").exists());
    let o = install(
        tmp.path(),
        &["--kind", "systemd", "--force"],
        &[("AUTOBAHN_STATE_DIR", &other_s)],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert!(other.join("service/env").exists());
}

#[test]
fn install_refuses_without_a_token() {
    let tmp = tempfile::tempdir().unwrap();
    let o = install(
        tmp.path(),
        &["--kind", "systemd"],
        &[("AUTOBAHN_TOKEN", "")],
    );
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("AUTOBAHN_TOKEN"), "{}", text(&o));
    assert!(!tmp.path().join("state").exists());
}

#[test]
fn install_reads_the_token_from_stdin() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("client.toml");
    std::fs::write(&config, "").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args(["service", "install", "--kind", "systemd", "--token-stdin"])
        .env_clear()
        .env("HOME", tmp.path())
        .env("PATH", "/usr/bin:/bin")
        .env("AUTOBAHN_CONFIG", &config)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from-stdin\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let env =
        std::fs::read_to_string(tmp.path().join(".local/state/autobahn/service/env")).unwrap();
    assert!(
        env.lines().any(|l| l == "AUTOBAHN_TOKEN=from-stdin"),
        "{env}"
    );
    assert!(
        tmp.path()
            .join(".config/systemd/user/autobahn-client-autobahn.service")
            .exists()
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// Every role's token variable is written, so that the service can act for a
/// role job another client dispatched, and none is printed.
#[test]
fn install_writes_every_roles_token() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("client.toml"),
        "[roles.integrator]\ntoken_env = \"I_TOKEN\"\n[roles.auditor]\ntoken_env = \"A_TOKEN\"\n\
         [roles.planner]\n",
    )
    .unwrap();
    let vars = [
        ("I_TOKEN", "integrator-secret"),
        ("A_TOKEN", "auditor-secret"),
    ];
    let o = install(tmp.path(), &["--print", "--kind", "systemd"], &vars);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    for l in ["I_TOKEN=<redacted>", "A_TOKEN=<redacted>"] {
        assert!(out.lines().any(|x| x == l), "{l} missing from\n{out}");
    }
    assert!(!out.contains("-secret"), "{out}");
    let o = install(tmp.path(), &["--kind", "systemd"], &vars);
    assert!(o.status.success(), "{}", text(&o));
    let env = std::fs::read_to_string(tmp.path().join("state/autobahn-work/service/env")).unwrap();
    for l in ["I_TOKEN=integrator-secret", "A_TOKEN=auditor-secret"] {
        assert!(env.lines().any(|x| x == l), "{l} missing from\n{env}");
    }
}

/// AB-4316: every name `service install` captures is read from the
/// environment it runs in and written to the env file, so the service, and
/// what it starts, has it. `SYSTEMSLAB_URL` is read by no code of the
/// client: the SystemsLab CLI that experiment resume runs inherits it from
/// the service. The names are written out here, not taken from the list,
/// so a name dropped from `CAPTURED_ENV` or `BASE_ENV` fails.
#[test]
fn install_captures_every_listed_variable_from_its_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let base = [
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ];
    let captured = ["AUTOBAHN_URL", "AUTOBAHN_MACHINE", "SYSTEMSLAB_URL"];
    let values: Vec<(String, String)> = base
        .iter()
        .chain(&captured)
        .map(|k| {
            let v = match *k {
                "AUTOBAHN_URL" => "http://127.0.0.1:1".to_string(),
                "XDG_CONFIG_HOME" => tmp.path().join(".config").display().to_string(),
                _ => format!("v-{}", k.to_ascii_lowercase()),
            };
            (k.to_string(), v)
        })
        .collect();
    let extra: Vec<(&str, &str)> = values
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let o = install(tmp.path(), &["--kind", "systemd"], &extra);
    assert!(o.status.success(), "{}", text(&o));
    let env = std::fs::read_to_string(tmp.path().join("state/autobahn-work/service/env")).unwrap();
    for (k, v) in &values {
        let line = format!("{k}={v}");
        assert!(env.lines().any(|l| l == line), "{line} missing from\n{env}");
    }
    for k in ["AUTOBAHN_CONFIG", "AUTOBAHN_STATE_DIR", "HOME"] {
        assert!(
            env.lines().any(|l| l.starts_with(&format!("{k}="))),
            "{k} missing from\n{env}"
        );
    }
}
