//! `match labels --from-feedback` through the binary: the lines it writes,
//! and `match eval --labels` reading them back. See docs/design-feedback.md,
//! "Using the answers".

use researcher::db::Db;
use researcher::judge;
use rusqlite::{Connection, params};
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

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

/// The command's stdout, or its failure with the output attached.
fn out(o: &Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

/// A directory with the repository's example `valuecache` profile in it.
fn profiles(dir: &Path) -> PathBuf {
    let p = dir.join("profiles");
    std::fs::create_dir(&p).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
        p.join("valuecache.toml"),
    )
    .unwrap();
    p
}

/// A `feedback` row, as `match feedback` writes it.
fn answered(db: &Path, paper_id: &str, profile: &str, answer: &str, at: &str) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, answered_at)
             VALUES (?1, ?2, 'lead/agent', ?3, ?4)",
            params![paper_id, profile, answer, at],
        )
        .unwrap();
}

/// A stored verdict for a pair, under that profile's current prompt.
fn judged(db: &Path, paper_id: &str, profile: &str, model: &str, prompt: &str, verdict: &str) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches,
                                      reason, secs, judged_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '[]', 'because', 1.0, '2026-12-10T00:00:00Z')",
            params![paper_id, profile, model, prompt, verdict],
        )
        .unwrap();
}

/// The leads' answers become a labels file `match eval` reads: one line per
/// answered pair, from the latest answer that is not `none`, no line for a
/// pair no lead answered, and no line for a profile with no profile file,
/// which `match eval` refuses.
#[test]
fn answers_become_labels_that_match_eval_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let profiles = profiles(&root);
    let db_path = root.join("researcher.db");
    Db::open(&db_path).unwrap();
    // Answered not relevant, and left alone since.
    answered(
        &db_path,
        "2612.00001",
        "valuecache",
        "not-relevant",
        "2026-12-08T09:00:00Z",
    );
    // Answered relevant, and a later task that answered nothing (`none`)
    // does not take the answer away.
    answered(
        &db_path,
        "2612.00002",
        "valuecache",
        "relevant",
        "2026-12-08T09:00:00Z",
    );
    answered(
        &db_path,
        "2612.00002",
        "valuecache",
        "none",
        "2026-12-09T09:00:00Z",
    );
    // A pair no lead answered.
    answered(
        &db_path,
        "2612.00003",
        "valuecache",
        "none",
        "2026-12-08T09:00:00Z",
    );
    // An answer of a profile whose file has since been removed.
    answered(
        &db_path,
        "2612.00004",
        "gone",
        "relevant",
        "2026-12-08T09:00:00Z",
    );
    // The verdicts `match eval` measures: 2612.00001 a false strong and
    // 2612.00002 a miss, so the counts are not all zero.
    let hash = judge::load_prompts(&profiles, &[]).unwrap()[0].hash.clone();
    judged(&db_path, "2612.00001", "valuecache", "m", &hash, "strong");
    judged(&db_path, "2612.00002", "valuecache", "m", &hash, "none");

    let labels = root.join("labels.txt");
    let write = |extra: &[&str]| {
        run(
            &root,
            &[
                "--db",
                db_path.to_str().unwrap(),
                "--profiles",
                profiles.to_str().unwrap(),
                "match",
                "labels",
            ]
            .into_iter()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>(),
        )
    };
    let o = write(&["--from-feedback", "--out", labels.to_str().unwrap()]);
    out(&o);
    assert_eq!(
        std::fs::read_to_string(&labels).unwrap(),
        "# <paper id> <profile> <yes|no>\n2612.00001 valuecache no\n2612.00002 valuecache yes\n"
    );
    let err = stderr(&o);
    assert!(err.contains("2 labels in"), "{err}");
    assert!(err.contains("match eval --labels"), "{err}");
    assert!(
        err.contains("left out 1 answer") && err.contains("gone"),
        "{err}"
    );

    // Writing again refuses an existing file (as `match digest --out` does)
    // and leaves its contents intact.
    let before = std::fs::read_to_string(&labels).unwrap();
    let o = write(&["--from-feedback", "--out", labels.to_str().unwrap()]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("exists"), "{}", stderr(&o));
    assert_eq!(std::fs::read_to_string(&labels).unwrap(), before);

    // Without --out the same lines go to stdout, for a shell to redirect.
    assert_eq!(
        out(&write(&["--from-feedback"])),
        "# <paper id> <profile> <yes|no>\n2612.00001 valuecache no\n2612.00002 valuecache yes\n"
    );

    // `match eval` reads the file: 2612.00001 is a false strong and
    // 2612.00002 a relevant paper the judge missed.
    let text = out(&run(
        &root,
        &[
            "--db",
            db_path.to_str().unwrap(),
            "--profiles",
            profiles.to_str().unwrap(),
            "match",
            "eval",
            "--model",
            "m",
            "--labels",
            labels.to_str().unwrap(),
        ],
    ));
    assert!(
        text.contains("model m, 2 labels, 0 not judged")
            && text.contains("relevant (1):     0 strong, 0 weak, 1 none")
            && text.contains("not relevant (1): 1 strong, 0 weak, 0 none")
            && text.contains("missed:       2612.00002 valuecache")
            && text.contains("false strong: 2612.00001 valuecache"),
        "{text}"
    );

    // A label naming a profile with no profile file is an error for
    // `match eval`, which is why the command left that answer out.
    let by_hand = root.join("by-hand.txt");
    std::fs::write(&by_hand, "2612.00004 gone yes\n").unwrap();
    let o = run(
        &root,
        &[
            "--db",
            db_path.to_str().unwrap(),
            "--profiles",
            profiles.to_str().unwrap(),
            "match",
            "eval",
            "--model",
            "m",
            "--labels",
            by_hand.to_str().unwrap(),
        ],
    );
    assert!(!o.status.success());
    assert!(
        stderr(&o).contains("no profile named \"gone\""),
        "{}",
        stderr(&o)
    );
}

/// The source is named, and the profiles directory has a profile in it:
/// neither a missing source nor the wrong directory writes an empty file.
#[test]
fn labels_need_a_source_and_a_profiles_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let profiles = profiles(&root);
    let db_path = root.join("researcher.db");
    Db::open(&db_path).unwrap();
    answered(
        &db_path,
        "2612.00001",
        "valuecache",
        "relevant",
        "2026-12-08T09:00:00Z",
    );
    let at = |dir: &Path, extra: &[&str]| {
        run(
            &root,
            &[
                "--db",
                db_path.to_str().unwrap(),
                "--profiles",
                dir.to_str().unwrap(),
                "match",
                "labels",
            ]
            .into_iter()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>(),
        )
    };

    let o = at(&profiles, &[]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("--from-feedback"), "{}", stderr(&o));

    let empty = root.join("none");
    std::fs::create_dir(&empty).unwrap();
    let o = at(&empty, &["--from-feedback"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("no profiles in"), "{}", stderr(&o));

    // And the answer is there to write once both are named.
    assert_eq!(
        out(&at(&profiles, &["--from-feedback"])),
        "# <paper id> <profile> <yes|no>\n2612.00001 valuecache yes\n"
    );
}

/// The answer's time decides, not the order the rows were written in, and a
/// pair whose rows are all `none` gets no line.
#[test]
fn the_answer_time_decides_not_the_row_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let profiles = profiles(&root);
    let db_path = root.join("researcher.db");
    Db::open(&db_path).unwrap();
    answered(
        &db_path,
        "2612.00001",
        "valuecache",
        "not-relevant",
        "2026-12-10T09:00:00Z",
    );
    answered(
        &db_path,
        "2612.00001",
        "valuecache",
        "relevant",
        "2026-12-08T09:00:00Z",
    );
    answered(
        &db_path,
        "2612.00002",
        "valuecache",
        "none",
        "2026-12-11T09:00:00Z",
    );
    answered(
        &db_path,
        "2612.00002",
        "valuecache",
        "relevant",
        "2026-12-09T09:00:00Z",
    );
    answered(
        &db_path,
        "2612.00003",
        "valuecache",
        "none",
        "2026-12-11T09:00:00Z",
    );

    let o = run(
        &root,
        &[
            "--db",
            db_path.to_str().unwrap(),
            "--profiles",
            profiles.to_str().unwrap(),
            "match",
            "labels",
            "--from-feedback",
        ],
    );
    assert_eq!(
        out(&o),
        "# <paper id> <profile> <yes|no>\n2612.00001 valuecache no\n2612.00002 valuecache yes\n"
    );
}
