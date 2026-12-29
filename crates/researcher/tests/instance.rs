//! `--instance` through the binary: paths from config.toml, flags that
//! override them, the stream source, and the behaviour with no instance.

use chrono::{NaiveDate, Utc};
use researcher::db::Db;
use researcher::oai::Record;
use researcher::stream::Server;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Run the binary in `cwd` with none of its environment variables set.
fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(cwd)
        .args(args)
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .env_remove("RESEARCHER_LLM_MODEL")
        .env_remove("RESEARCHER_LLM_URL")
        .env_remove("RESEARCHER_LLM_TOKEN")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone())
        .unwrap()
        .trim()
        .to_string()
}

fn repo_profile() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml")
}

/// An instance directory with config.toml naming non-default paths, and a
/// profile in its profiles directory.
fn instance(extra: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "db = \"state/papers.db\"\nprofiles = \"interests\"\ndigest = \"reports\"\n{extra}"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::create_dir_all(root.join("interests")).unwrap();
    std::fs::copy(repo_profile(), root.join("interests/valuecache.toml")).unwrap();
    (dir, root)
}

#[test]
fn instance_paths_come_from_config_and_flags_override_them() {
    let (_dir, root) = instance("[judge]\nmodel = \"m\"\n");
    let elsewhere = tempfile::tempdir().unwrap();
    let cwd = elsewhere.path();
    let inst = root.to_str().unwrap();

    let get = |extra: &[&str], key: &str| {
        let mut args = vec!["--instance", inst];
        args.extend_from_slice(extra);
        args.extend(["instance", "get", key]);
        stdout(&run(cwd, &args))
    };
    assert_eq!(
        get(&[], "db"),
        root.join("state/papers.db").display().to_string()
    );
    assert_eq!(
        get(&[], "profiles"),
        root.join("interests").display().to_string()
    );
    assert_eq!(
        get(&[], "digest"),
        root.join("reports").display().to_string()
    );
    assert_eq!(get(&[], "logs"), root.join("logs").display().to_string());
    assert_eq!(get(&[], "source"), "oai");
    assert_eq!(get(&["--db", "/tmp/x.db"], "db"), "/tmp/x.db");
    assert_eq!(get(&["--profiles", "p"], "profiles"), "p");
    assert_eq!(get(&["--digest-dir", "d"], "digest"), "d");

    // profile check reads the instance's profiles directory.
    let out = stdout(&run(cwd, &["--instance", inst, "profile", "check"]));
    assert!(
        out.starts_with(&root.join("interests/valuecache.toml").display().to_string()),
        "{out}"
    );
    // --profiles overrides it: an empty directory has no profiles.
    let empty = cwd.join("none");
    std::fs::create_dir(&empty).unwrap();
    let o = run(
        cwd,
        &[
            "--instance",
            inst,
            "--profiles",
            empty.to_str().unwrap(),
            "profile",
            "check",
        ],
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("none in"));

    // A command that opens the database opens the instance's, and takes
    // the model from config.toml.
    let o = run(cwd, &["--instance", inst, "match", "digest"]);
    stdout(&o);
    assert!(root.join("state/papers.db").exists());
    assert!(!cwd.join("researcher.db").exists());
    // --db overrides it.
    let other = cwd.join("other.db");
    stdout(&run(
        cwd,
        &[
            "--instance",
            inst,
            "--db",
            other.to_str().unwrap(),
            "match",
            "digest",
        ],
    ));
    assert!(other.exists());

    // The environment variable names the instance too.
    let o = Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(cwd)
        .args(["instance", "get", "digest"])
        .env("RESEARCHER_INSTANCE", inst)
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap();
    assert_eq!(stdout(&o), root.join("reports").display().to_string());
}

#[test]
fn without_an_instance_paths_are_relative_to_the_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    assert_eq!(
        stdout(&run(cwd, &["instance", "get", "db"])),
        "researcher.db"
    );
    assert_eq!(
        stdout(&run(cwd, &["instance", "get", "profiles"])),
        "profiles"
    );
    assert_eq!(stdout(&run(cwd, &["instance", "get", "source"])), "oai");
    assert!(!run(cwd, &["instance", "get", "digest"]).status.success());

    // No profiles/ here: profile check fails naming it.
    let o = run(cwd, &["profile", "check"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("reading profiles"));
    std::fs::create_dir(cwd.join("profiles")).unwrap();
    std::fs::copy(repo_profile(), cwd.join("profiles/valuecache.toml")).unwrap();
    let out = stdout(&run(cwd, &["profile", "check"]));
    assert!(out.starts_with("profiles/valuecache.toml"), "{out}");

    // The database is researcher.db in the current directory, and match
    // commands still need --model.
    let o = run(cwd, &["match", "digest"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no model"));
    stdout(&run(cwd, &["match", "digest", "--model", "m"]));
    assert!(cwd.join("researcher.db").exists());
}

#[test]
fn an_instance_with_from_pulls_the_stream_on_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let pp = dir.path().join("producer.db");
    {
        let mut db = Db::open(&pp).unwrap();
        let records: Vec<Record> = (0..5)
            .map(|i| Record {
                id: format!("2612.0000{i}"),
                datestamp: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
                sets: vec![],
                metadata: None,
            })
            .collect();
        db.upsert_records(&records, Utc::now()).unwrap();
    }
    let server = Server::start(&pp, "127.0.0.1:0").unwrap();
    let (_inst, root) = instance(&format!("from = \"http://{}\"\n", server.addr()));
    let inst = root.to_str().unwrap();
    let cwd = dir.path();
    assert_eq!(
        stdout(&run(
            cwd,
            &["--instance", inst, "instance", "get", "source"]
        )),
        format!("http://{}", server.addr())
    );
    let out = stdout(&run(cwd, &["--instance", inst, "fetch"]));
    assert!(out.starts_with("pulled 5 papers"), "{out}");
    let n: i64 = rusqlite::Connection::open(root.join("state/papers.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM papers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 5);
    // stats needs the harvest log, which a pull does not copy.
    let o = run(cwd, &["--instance", inst, "stats"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains(&format!("filled by pulls from http://{}", server.addr()))
            && err.contains("run stats on the producer"),
        "{err}"
    );
    // A date --from does not apply to a pull.
    let o = run(cwd, &["--instance", inst, "fetch", "--from", "2026-12-01"]);
    assert!(!o.status.success());
    server.stop();
}

/// With no URL anywhere, the judge targets the gateway, and without a token
/// it fails before any request (the database here is empty, so a broken
/// check would succeed with nothing judged rather than send a request).
#[test]
fn the_default_url_is_the_gateway_and_needs_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir(cwd.join("profiles")).unwrap();
    std::fs::copy(repo_profile(), cwd.join("profiles/valuecache.toml")).unwrap();
    let o = run(cwd, &["match", "judge", "--model", "m"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("http://127.0.0.1:8090/v1"), "{err}");
    assert!(err.contains("requires a token"), "{err}");

    // An instance with a URL of its own is not held to it.
    let (_dir, root) = instance("[judge]\nurl = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n");
    stdout(&run(
        cwd,
        &["--instance", root.to_str().unwrap(), "match", "judge"],
    ));
}

/// A model server that answers every request with a `none` verdict.
fn none_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
            let verdict = r#"{"mechanism":"m","verdict":"none","matches":[],"reason":"r"}"#;
            let body = serde_json::json!({
                "choices": [{"finish_reason": "stop", "message": {"content": verdict}}]
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

/// `[judge] profile_categories` in config.toml reaches the judge: the paper
/// outside the profile's categories is judged only without it, and only with
/// it does the run warn about the profile's categories no paper has.
#[test]
fn match_judge_reads_profile_categories_from_the_config() {
    let url = none_server();
    for (setting, judged) in [("", 2), ("profile_categories = true\n", 1)] {
        let (_dir, root) = instance(&format!(
            "[judge]\nurl = \"{url}\"\nmodel = \"m\"\n{setting}"
        ));
        let path = root.join("state/papers.db");
        drop(Db::open(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        for (id, category) in [("2611.00001", "cs.DB"), ("2611.00002", "math.CO")] {
            conn.execute(
                "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                     VALUES (?1, 'x', '2026-11-10T00:00:00Z', 'T', 'A.', 'x')",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO paper_categories (paper_id, category, is_primary)
                     VALUES (?1, ?2, 1)",
                [id, category],
            )
            .unwrap();
        }
        drop(conn);
        let args = [
            "--instance",
            root.to_str().unwrap(),
            "match",
            "judge",
            "--since",
            "2026-11-01",
            "--until",
            "2026-12-01",
        ];
        let o = run(&root, &args);
        let warned = String::from_utf8_lossy(&o.stderr)
            .contains("no paper in the database has this category");
        assert_eq!(warned, !setting.is_empty(), "{setting:?}");
        let out = stdout(&o);
        let last = out.lines().last().unwrap_or_default();
        assert!(
            last.starts_with(&format!(
                "judge summary: {judged} attempted, {judged} judged "
            )),
            "{setting:?}: {out}"
        );
    }
}

/// `load_prompts` runs `profile check` on every profile it loads, so
/// `match judge` and `match eval` refuse a profile that fails the check
/// before any request and before any label file is read. No server is
/// needed: the URL is never reached.
#[test]
fn match_judge_and_match_eval_refuse_a_profile_that_fails_profile_check() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::create_dir(cwd.join("profiles")).unwrap();
    let valuecache = std::fs::read_to_string(repo_profile()).unwrap();
    let flag = valuecache.replacen("name = \"valuecache\"\n", "name = \"flag\"\n", 1);
    assert!(flag.contains("name = \"flag\"\n"));
    std::fs::write(cwd.join("profiles/flag.toml"), flag).unwrap();
    std::fs::write(cwd.join("labels.txt"), "2612.00001 flag yes\n").unwrap();

    let url = "http://127.0.0.1:1/v1";
    for args in [
        vec![
            "match",
            "judge",
            "--url",
            url,
            "--model",
            "m",
            "--since",
            "2026-12-01",
            "--until",
            "2026-12-02",
        ],
        vec![
            "match",
            "eval",
            "--url",
            url,
            "--model",
            "m",
            "--labels",
            "labels.txt",
        ],
    ] {
        let o = run(cwd, &args);
        assert_eq!(
            o.status.code(),
            Some(1),
            "{} succeeded: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr)
        );
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("\"flag\" is reserved"), "{args:?}: {err}");
        assert!(err.contains("fails profile check"), "{args:?}: {err}");
    }
}

/// The producer database is created again: same URL, a new producer id. The
/// pull fails and names both ids, and `fetch --from <URL> --restart` then
/// pulls every row from seq 0.
#[test]
fn fetch_restart_pulls_every_row_after_the_producer_is_created_again() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let pp = cwd.join("producer.db");
    let producer = |path: &Path, ids: usize| {
        let mut db = Db::open(path).unwrap();
        let records: Vec<Record> = (0..ids)
            .map(|i| Record {
                id: format!("2612.{i:05}"),
                datestamp: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
                sets: vec![],
                metadata: None,
            })
            .collect();
        db.upsert_records(&records, Utc::now()).unwrap();
    };
    producer(&pp, 5);
    let server = Server::start(&pp, "127.0.0.1:0").unwrap();
    let addr = server.addr().to_string();
    let url = format!("http://{addr}");
    let (_inst, root) = instance("");
    let inst = root.to_str().unwrap();
    let fetch = |extra: &[&str]| run(cwd, &[&["--instance", inst, "fetch"][..], extra].concat());

    // The first pull stores a cursor for this producer's id.
    let out = stdout(&fetch(&["--from", &url]));
    assert!(out.starts_with("pulled 5 papers"), "{out}");
    let db = root.join("state/papers.db");
    let cursor = |path: &Path| -> (i64, String) {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row("SELECT after, producer FROM stream_cursors", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
    };
    let before = cursor(&db);

    // The producer is created again, with more rows, and served from the
    // same address: its id is new and its seqs restart at 1.
    server.stop();
    std::fs::remove_file(&pp).unwrap();
    producer(&pp, 8);
    // tiny_http's accept thread drops the old listener shortly after `stop`
    // returns, so the address can still be in use. Retry for about 5 s.
    let mut tries = 0;
    let server = loop {
        match Server::start(&pp, &addr) {
            Ok(server) => break server,
            Err(e) if tries < 200 && format!("{e:#}").contains("Address already in use") => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => panic!("rebinding {addr}: {e:#}"),
        }
    };
    assert_eq!(format!("http://{}", server.addr()), url);

    let o = fetch(&["--from", &url]);
    assert!(
        !o.status.success(),
        "the producer id changed and fetch succeeded"
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("was created again"), "{err}");
    assert_eq!(cursor(&db), before, "the failed fetch moved the cursor");

    // --restart forgets the cursor and pulls every row of the new producer.
    let o = fetch(&["--from", &url, "--restart"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("forgot the cursor"), "{err}");
    let out = stdout(&o);
    assert!(out.starts_with("pulled 8 papers"), "{out}");
    let after: i64 = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row("SELECT count(*) FROM papers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, 8);
    assert_ne!(cursor(&db).1, before.1);
    server.stop();
}

/// Copy the example profiles into `<checkout>/profiles`, laid out as the
/// profiles repository is: a README and the terms list beside profiles/.
fn profiles_checkout(checkout: &Path) {
    std::fs::create_dir_all(checkout.join("profiles")).unwrap();
    std::fs::create_dir_all(checkout.join("check")).unwrap();
    std::fs::write(checkout.join("README.md"), "# profiles\n").unwrap();
    std::fs::write(checkout.join("check/terms.txt"), "example\n").unwrap();
    for name in ["netstack", "valuecache"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("profiles/examples/{name}.toml")),
            checkout.join(format!("profiles/{name}.toml")),
        )
        .unwrap();
    }
}

/// An instance whose config.toml points `profiles` at the profiles/
/// directory of a separate checkout, as a packaged instance does: the
/// binary reads its profiles from there and from nowhere else, the
/// project keys come from them, and the files beside profiles/ in the
/// checkout are not read as profiles.
#[test]
fn profiles_come_from_the_configured_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    profiles_checkout(&root.join("profiles-repo"));
    std::fs::write(
        root.join("config.toml"),
        "profiles = \"profiles-repo/profiles\"\n\n[judge]\nmodel = \"m\"\n",
    )
    .unwrap();
    // A profiles/ directory in the instance and in the working directory,
    // which the configured key must win over.
    std::fs::create_dir(root.join("profiles")).unwrap();
    std::fs::write(root.join("profiles/stray.toml"), "not a profile").unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let cwd = elsewhere.path();
    std::fs::create_dir(cwd.join("profiles")).unwrap();
    std::fs::write(cwd.join("profiles/stray.toml"), "not a profile").unwrap();
    let inst = root.to_str().unwrap();
    let want = root.join("profiles-repo/profiles");

    assert_eq!(
        stdout(&run(
            cwd,
            &["--instance", inst, "instance", "get", "profiles"]
        )),
        want.display().to_string()
    );
    let out = stdout(&run(cwd, &["--instance", inst, "profile", "check"]));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].starts_with(&want.join("netstack.toml").display().to_string()),
        "{out}"
    );
    assert!(
        lines[1].starts_with(&want.join("valuecache.toml").display().to_string()),
        "{out}"
    );

    let settings =
        researcher::instance::resolve(Some(&root), researcher::instance::Overrides::default())
            .unwrap();
    assert_eq!(settings.profiles, want);
    let projects = researcher::judge::profile_projects(&settings.profiles).unwrap();
    assert_eq!(
        projects.into_iter().collect::<Vec<_>>(),
        [("netstack".to_string(), "NET".to_string())]
    );
    let prompts = researcher::judge::load_prompts(&settings.profiles, &[]).unwrap();
    assert_eq!(prompts.len(), 2);
}

#[test]
fn instance_with_rss_source_prints_rss_on_get_source() {
    let (_dir, root) = instance("source = \"rss\"\n");
    let inst = root.to_str().unwrap();
    assert_eq!(
        stdout(&run(
            &root,
            &["--instance", inst, "instance", "get", "source"]
        )),
        "rss"
    );
}

#[test]
fn instance_with_atom_source_prints_atom_on_get_source() {
    let (_dir, root) = instance("source = \"atom\"\n");
    let inst = root.to_str().unwrap();
    assert_eq!(
        stdout(&run(
            &root,
            &["--instance", inst, "instance", "get", "source"]
        )),
        "atom"
    );
}

/// Every profile in a real profiles checkout passes `profile check` with
/// this build. The checkout is not in this repository, so the test is
/// ignored by default; run it with
///
/// ```sh
/// RESEARCHER_PROFILES_CHECKOUT=<checkout> cargo test --test instance -- --ignored
/// ```
#[test]
#[ignore = "needs RESEARCHER_PROFILES_CHECKOUT, a checkout of the profiles repository"]
fn a_profiles_checkout_passes_profile_check() {
    let checkout = std::env::var("RESEARCHER_PROFILES_CHECKOUT")
        .expect("set RESEARCHER_PROFILES_CHECKOUT to a checkout of the profiles repository");
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(
        root.join("config.toml"),
        format!(
            "profiles = \"{}\"\n",
            Path::new(&checkout).join("profiles").display()
        ),
    )
    .unwrap();
    let out = stdout(&run(
        &root,
        &["--instance", root.to_str().unwrap(), "profile", "check"],
    ));
    assert!(!out.is_empty());
    eprintln!("{out}");
}
