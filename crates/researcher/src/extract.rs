//! Extract text from mirrored PDFs with poppler's `pdftotext`.
//!
//! The text of `<root>/<pdf path>` is written to `<root>/text/<pdf path>.txt`
//! as `pdftotext` prints it: UTF-8, in reading order, one form feed after
//! each page, words broken across lines left hyphenated. Consumers clean it
//! up; the file keeps what the tool gave. Each attempt gets a row in
//! `texts`, keyed by the PDF's version and recording its generation, so a
//! PDF is tried once unless `--retry` asks again or fetch stores a new
//! generation.

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::params;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::db::Db;
use crate::mirror::{check_marker, remove_sidecar};

/// Text below this many non-whitespace characters per page marks a PDF
/// as `empty`: expected for a scan or for glyphs drawn without a character
/// map. The text is still written.
pub const MIN_CHARS_PER_PAGE: usize = 200;

/// A run whose first this-many results are all failures stops and exits
/// with an error: the tool or the share is more likely broken than the PDFs.
/// PDFs that failed before do not count, so PDFs that always fail cannot
/// stop every `--retry` run.
const MIN_TO_JUDGE_TOOL: usize = 20;

/// Longest stderr kept in `texts.error`.
const MAX_ERROR: usize = 500;

#[derive(Debug, Clone)]
pub struct ExtractPlan {
    pub root: PathBuf,
    /// The `pdftotext` to run.
    pub pdftotext: PathBuf,
    pub jobs: usize,
    pub limit: Option<usize>,
    /// Kill `pdftotext` after this long and record the PDF as failed.
    pub timeout: Duration,
    /// Try again the PDFs recorded as `failed` or `empty`.
    pub retry: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExtractReport {
    pub ok: usize,
    pub empty: usize,
    pub failed: usize,
    /// Bytes of text written.
    pub bytes: u64,
}

/// What one extraction produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok { bytes: u64, pages: u32 },
    Empty { bytes: u64, pages: u32 },
    Failed { error: String },
}

/// The `pdftotext -v` line naming the version, e.g. `pdftotext version
/// 26.12.0`. Recorded with each row.
pub fn extractor_version(pdftotext: &Path) -> Result<String> {
    let out = Command::new(pdftotext)
        .arg("-v")
        .output()
        .with_context(|| format!("running {} -v", pdftotext.display()))?;
    // pdftotext prints its version on stderr.
    let text =
        String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.starts_with("pdftotext version"))
        .map(str::to_string)
        .with_context(|| format!("{} -v printed no version: {text:?}", pdftotext.display()))
}

/// Where the text of the PDF at `pdf_path` (relative to the root) goes,
/// relative to the root.
pub fn text_path(pdf_path: &str) -> String {
    format!("text/{pdf_path}.txt")
}

/// Count pages (form feeds) and decide whether `text` is usable.
fn classify(text: &str) -> (u32, bool) {
    let pages = text.matches('\u{c}').count().max(1) as u32;
    let chars = text.chars().filter(|c| !c.is_whitespace()).count();
    (pages, chars >= MIN_CHARS_PER_PAGE * pages as usize)
}

/// Run `pdftotext` on `<root>/<pdf_path>` and store the text.
pub fn extract_one(plan: &ExtractPlan, pdf_path: &str) -> Result<Outcome> {
    let pdf = plan.root.join(pdf_path);
    let dest = plan.root.join(text_path(pdf_path));
    let mut part = dest.as_os_str().to_owned();
    part.push(format!(".part.{}", std::process::id()));
    let part = PathBuf::from(part);
    if let Some(dir) = dest.parent()
        && !dir.is_dir()
    {
        check_marker(&plan.root)?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // `text/arxiv/pdf/<YYMM>` below the root, at most four folders.
        for d in dir.ancestors().take(4) {
            remove_sidecar(d);
        }
    }
    let mut child = Command::new(&plan.pdftotext)
        .args(["-enc", "UTF-8"])
        .arg(&pdf)
        .arg(&part)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", plan.pdftotext.display()))?;
    // Read stderr on its own thread so a chatty run cannot block on a full
    // pipe while this one waits.
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr, &mut buf);
        buf
    });
    let started = Instant::now();
    // Poll from 1 ms, doubling to 20 ms: most PDFs take tens of
    // milliseconds, so a fixed 20 ms poll would add 10 ms to each.
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= plan.timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    // A failure also removes text from an earlier extraction of this
    // version, so every file under text/ matches its PDF.
    let fail = |error: String| {
        for p in [&part, &dest] {
            let _ = std::fs::remove_file(p);
            remove_sidecar(p);
        }
        Ok(Outcome::Failed { error })
    };
    let Some(status) = status else {
        // Not joining the reader: a grandchild could still hold the pipe
        // open. The thread ends when the pipe closes.
        return fail(format!("timed out after {} s", plan.timeout.as_secs()));
    };
    let stderr = String::from_utf8_lossy(&reader.join().unwrap_or_default()).to_string();
    if !status.success() {
        let mut error = format!("pdftotext exited with {status}: {}", stderr.trim());
        error.truncate(error.floor_char_boundary(MAX_ERROR));
        return fail(error);
    }
    let bytes = match std::fs::read(&part) {
        Ok(b) => b,
        Err(e) => return fail(format!("reading the output: {e}")),
    };
    let text = String::from_utf8_lossy(&bytes);
    let (pages, usable) = classify(&text);
    if let Err(e) = std::fs::rename(&part, &dest) {
        let _ = std::fs::remove_file(&part);
        remove_sidecar(&part);
        return Err(e).with_context(|| format!("renaming {} into place", part.display()));
    }
    remove_sidecar(&dest);
    let bytes = bytes.len() as u64;
    Ok(if usable {
        Outcome::Ok { bytes, pages }
    } else {
        Outcome::Empty { bytes, pages }
    })
}

/// A mirrored PDF to extract.
#[derive(Debug, Clone)]
struct Job {
    paper_id: String,
    version: u32,
    generation: i64,
    path: String,
    /// Recorded `failed` for this generation (a `--retry`).
    failed_before: bool,
}

/// The newest stored version of each paper joined with its extraction of
/// the same generation, if any. A PDF fetch stored again in a new
/// generation has no matching `texts` row.
const NEWEST_WITH_TEXT: &str =
    "WITH newest AS (SELECT paper_id, max(version) AS v FROM pdfs GROUP BY paper_id)
     SELECT f.paper_id, f.version, f.generation, f.path, t.status, t.bytes
     FROM newest n
     JOIN pdfs f ON f.paper_id = n.paper_id AND f.version = n.v
     LEFT JOIN papers p ON p.id = f.paper_id
     LEFT JOIN texts t ON t.paper_id = f.paper_id AND t.version = f.version
                      AND t.generation = f.generation";

/// Mirrored PDFs to extract: the newest stored version of each paper with
/// no extraction of its generation (or, with `retry`, one that is not
/// `ok`), newest submissions first.
fn todo(db: &Db, retry: bool) -> Result<Vec<Job>> {
    let filter = if retry {
        "t.status IS NULL OR t.status <> 'ok'"
    } else {
        "t.status IS NULL"
    };
    let sql = format!("{NEWEST_WITH_TEXT} WHERE {filter} ORDER BY p.submitted DESC, f.paper_id");
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(Job {
            paper_id: r.get(0)?,
            version: r.get(1)?,
            generation: r.get(2)?,
            path: r.get(3)?,
            failed_before: r.get::<_, Option<String>>(4)?.as_deref() == Some("failed"),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn record(db: &Db, job: &Job, outcome: &Outcome, extractor: &str) -> Result<()> {
    record_text(
        db,
        &job.paper_id,
        job.version,
        job.generation,
        &job.path,
        outcome,
        extractor,
    )
}

/// Record the extraction of the PDF version stored at `pdf_path` (relative
/// to the root) in `texts`, replacing an earlier row for that version.
pub(crate) fn record_text(
    db: &Db,
    paper_id: &str,
    version: u32,
    generation: i64,
    pdf_path: &str,
    outcome: &Outcome,
    extractor: &str,
) -> Result<()> {
    let (status, path, bytes, pages, error) = match outcome {
        Outcome::Ok { bytes, pages } => (
            "ok",
            Some(text_path(pdf_path)),
            Some(*bytes as i64),
            Some(*pages),
            None,
        ),
        Outcome::Empty { bytes, pages } => (
            "empty",
            Some(text_path(pdf_path)),
            Some(*bytes as i64),
            Some(*pages),
            None,
        ),
        Outcome::Failed { error } => ("failed", None, None, None, Some(error.as_str())),
    };
    db.conn.execute(
        "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages, error,
                            extractor, extracted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (paper_id, version) DO UPDATE SET generation = excluded.generation,
             status = excluded.status, path = excluded.path, bytes = excluded.bytes,
             pages = excluded.pages, error = excluded.error, extractor = excluded.extractor,
             extracted_at = excluded.extracted_at",
        params![
            paper_id,
            version,
            generation,
            status,
            path,
            bytes,
            pages,
            error,
            extractor,
            Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ],
    )?;
    Ok(())
}

/// Extract the text of every mirrored PDF that has none yet, `plan.jobs`
/// at a time.
pub fn run_extract(db: &mut Db, plan: &ExtractPlan) -> Result<ExtractReport> {
    check_marker(&plan.root)?;
    let extractor = extractor_version(&plan.pdftotext)?;
    let mut todo = todo(db, plan.retry)?;
    if let Some(limit) = plan.limit {
        todo.truncate(limit);
    }
    let total = todo.len();
    info!(pdfs = total, extractor = %extractor, "extracting");
    let mut report = ExtractReport::default();
    let queue = Mutex::new(todo.into_iter());
    let stop = AtomicBool::new(false);
    // Bounded, so after a stop at most `jobs` finished results wait here
    // beyond the one each worker holds, even while `record` waits on the
    // database lock.
    let (tx, rx) = mpsc::sync_channel::<(Job, Result<Outcome>)>(plan.jobs.max(1));
    let started = Instant::now();
    let mut tool_broken = false;
    let (mut fresh_done, mut fresh_failed) = (0, 0);
    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..plan.jobs.max(1) {
            let tx = tx.clone();
            let (queue, stop) = (&queue, &stop);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some(job) = queue.lock().unwrap().next() else {
                        break;
                    };
                    let outcome = extract_one(plan, &job.path);
                    if tx.send((job, outcome)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut done = 0;
        for (job, outcome) in rx {
            done += 1;
            // An error here is about the mirror (the share, the marker), not
            // the PDF: stop rather than record every PDF as failed.
            let outcome = match outcome {
                Ok(o) => o,
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    return Err(e.context(format!("extracting {}", job.path)));
                }
            };
            let path = &job.path;
            match &outcome {
                Outcome::Ok { bytes, .. } => {
                    report.ok += 1;
                    report.bytes += bytes;
                    debug!(path = %path, bytes, "extracted");
                }
                Outcome::Empty { bytes, pages } => {
                    report.empty += 1;
                    report.bytes += bytes;
                    info!(path = %path, pages, "little or no text layer");
                }
                Outcome::Failed { error } => {
                    report.failed += 1;
                    warn!(path = %path, error = %error, "extraction failed");
                }
            }
            record(db, &job, &outcome, &extractor)?;
            if !job.failed_before {
                fresh_done += 1;
                fresh_failed += usize::from(matches!(outcome, Outcome::Failed { .. }));
            }
            if fresh_done == MIN_TO_JUDGE_TOOL && fresh_failed == fresh_done && !tool_broken {
                warn!(done, "stopping: every extraction so far failed");
                tool_broken = true;
                stop.store(true, Ordering::Relaxed);
            }
            if done % 100 == 0 {
                info!(
                    done,
                    total,
                    per_s = format!("{:.1}", done as f64 / started.elapsed().as_secs_f64()),
                    "progress"
                );
            }
        }
        Ok(())
    })?;
    if tool_broken {
        bail!(
            "the first {MIN_TO_JUDGE_TOOL} extractions all failed (not counting PDFs that failed before); is {} working, and can it \
             read the PDFs and write under {}?",
            plan.pdftotext.display(),
            plan.root.join("text").display()
        );
    }
    Ok(report)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TextStatus {
    pub ok: usize,
    pub ok_bytes: u64,
    pub empty: usize,
    pub failed: usize,
    /// Newest stored versions with no extraction of their generation yet.
    pub pending: usize,
}

/// Counts over the newest stored version of each mirrored paper, so
/// ok + empty + failed + pending is the number of papers mirrored.
pub fn text_status(db: &Db) -> Result<TextStatus> {
    let mut s = TextStatus::default();
    let mut stmt = db.conn.prepare(&format!(
        "SELECT status, count(*), coalesce(sum(bytes), 0)
         FROM ({NEWEST_WITH_TEXT}) GROUP BY status"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (status, n, bytes) = row?;
        let n = n as usize;
        match status.as_deref() {
            None => s.pending = n,
            Some("ok") => {
                s.ok = n;
                s.ok_bytes = bytes as u64;
            }
            Some("empty") => s.empty = n,
            Some(_) => s.failed += n,
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::MARKER;
    use std::os::unix::fs::PermissionsExt;

    /// How long a test waits for the fake extractor. A fake that must
    /// succeed spawns one shell per PDF; 30 s leaves room for a loaded
    /// single-board computer.
    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    /// The short timeout `records_ok_empty_failed_and_timed_out` sets for
    /// the one PDF that must time out. The fake sleeps 30 s, sixty times
    /// this, so the outcome does not depend on the host's speed.
    const TIMED_OUT_TEST_TIMEOUT: Duration = Duration::from_millis(500);

    /// A stand-in for pdftotext that acts on the start of the PDF's file
    /// name: `ok-` writes two pages of text, `empty-` writes only form
    /// feeds, `fail-` exits 1, `slow-` sleeps past any test timeout in a
    /// child process that
    /// keeps stderr open after the shell is killed.
    const FAKE: &str = r#"#!/bin/sh
if [ "$1" = "-v" ]; then echo "pdftotext version 0.0-test" >&2; exit 0; fi
name=$(basename "$3"); out="$4"
case "$name" in
  ok-*) i=0; : > "$out"; while [ $i -lt 2 ]; do
          printf 'Some words on a page of a paper, repeated. %.0s' $(seq 20) >> "$out"
          printf '\f' >> "$out"; i=$((i+1)); done ;;
  empty-*) printf '\f\f\f' > "$out" ;;
  fail-*) echo "Syntax Error: Couldn't find trailer dictionary" >&2; exit 1 ;;
  slow-*) sleep 30 ;;
esac
"#;

    fn setup() -> (tempfile::TempDir, ExtractPlan, Db) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(MARKER), b"").unwrap();
        let fake = root.path().join("fake-pdftotext");
        std::fs::write(&fake, FAKE).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plan = ExtractPlan {
            root: root.path().to_path_buf(),
            pdftotext: fake,
            jobs: 2,
            limit: None,
            timeout: TEST_TIMEOUT,
            retry: false,
        };
        (root, plan, Db::open_in_memory().unwrap())
    }

    /// Record a mirrored PDF and put a placeholder file at its path.
    fn add_pdf(db: &Db, root: &Path, paper_id: &str, version: u32, path: &str) {
        db.conn
            .execute(
                "INSERT INTO pdfs (paper_id, version, path, size, md5, generation, fetched_at)
                 VALUES (?1, ?2, ?3, 1, NULL, 1, 'x')",
                params![paper_id, version, path],
            )
            .unwrap();
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"%PDF").unwrap();
    }

    fn status_of(db: &Db, paper_id: &str) -> (String, Option<String>, Option<i64>, Option<String>) {
        db.conn
            .query_row(
                "SELECT status, path, pages, error FROM texts WHERE paper_id = ?1",
                params![paper_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn records_ok_empty_failed_and_timed_out() {
        let (root, mut plan, mut db) = setup();
        let r = root.path();
        add_pdf(
            &db,
            r,
            "2611.00001",
            1,
            "arxiv/pdf/2611/ok-2611.00001v1.pdf",
        );
        add_pdf(
            &db,
            r,
            "2611.00002",
            1,
            "arxiv/pdf/2611/empty-2611.00002v1.pdf",
        );
        add_pdf(
            &db,
            r,
            "2611.00003",
            1,
            "arxiv/pdf/2611/fail-2611.00003v1.pdf",
        );
        let report = run_extract(&mut db, &plan).unwrap();
        assert_eq!((report.ok, report.empty, report.failed), (1, 1, 1));

        let (s, path, pages, _) = status_of(&db, "2611.00001");
        assert_eq!((s.as_str(), pages), ("ok", Some(2)));
        let path = path.unwrap();
        assert_eq!(path, "text/arxiv/pdf/2611/ok-2611.00001v1.pdf.txt");
        let text = std::fs::read_to_string(r.join(&path)).unwrap();
        assert_eq!(text.matches('\u{c}').count(), 2);
        assert_eq!(
            report.bytes,
            text.len() as u64 + 3,
            "ok text plus the empty one"
        );

        let (s, path, pages, _) = status_of(&db, "2611.00002");
        let empty_path = "text/arxiv/pdf/2611/empty-2611.00002v1.pdf.txt";
        assert_eq!(
            (s.as_str(), path.as_deref(), pages),
            ("empty", Some(empty_path), Some(3))
        );
        assert_eq!(std::fs::read(r.join(empty_path)).unwrap(), b"\x0c\x0c\x0c");

        let (s, _, _, error) = status_of(&db, "2611.00003");
        assert_eq!(s, "failed");
        assert!(error.unwrap().contains("trailer dictionary"));

        // Only the PDF that must time out is run under a short timeout, so
        // no case above depends on a fake finishing quickly.
        add_pdf(
            &db,
            r,
            "2611.00004",
            1,
            "arxiv/pdf/2611/slow-2611.00004v1.pdf",
        );
        plan.timeout = TIMED_OUT_TEST_TIMEOUT;
        let report = run_extract(&mut db, &plan).unwrap();
        assert_eq!(
            (report.ok, report.empty, report.failed),
            (0, 0, 1),
            "only the slow one"
        );
        let (s, _, _, error) = status_of(&db, "2611.00004");
        assert_eq!(s, "failed");
        assert!(error.unwrap().contains("timed out"));

        // No temporary files left.
        let dir = r.join("text/arxiv/pdf/2611");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let mut names = names;
        names.sort();
        assert_eq!(
            names,
            ["empty-2611.00002v1.pdf.txt", "ok-2611.00001v1.pdf.txt"],
            "{names:?}"
        );

        let st = text_status(&db).unwrap();
        assert_eq!((st.ok, st.empty, st.failed, st.pending), (1, 1, 2, 0));
        let extractor: String = db
            .conn
            .query_row("SELECT DISTINCT extractor FROM texts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(extractor, "pdftotext version 0.0-test");
    }

    #[test]
    fn tries_each_newest_version_once_unless_retried() {
        let (root, mut plan, mut db) = setup();
        let r = root.path();
        // Two versions stored; only the newest is extracted.
        add_pdf(
            &db,
            r,
            "2611.00001",
            1,
            "arxiv/pdf/2611/ok-2611.00001v1.pdf",
        );
        add_pdf(
            &db,
            r,
            "2611.00001",
            2,
            "arxiv/pdf/2611/ok-2611.00001v2.pdf",
        );
        add_pdf(
            &db,
            r,
            "2611.00003",
            1,
            "arxiv/pdf/2611/fail-2611.00003v1.pdf",
        );
        let first = run_extract(&mut db, &plan).unwrap();
        assert_eq!((first.ok, first.failed), (1, 1));
        let v: u32 = db
            .conn
            .query_row(
                "SELECT version FROM texts WHERE paper_id = '2611.00001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, 2);

        let again = run_extract(&mut db, &plan).unwrap();
        assert_eq!(again, ExtractReport::default(), "nothing left to try");

        plan.retry = true;
        let retried = run_extract(&mut db, &plan).unwrap();
        assert_eq!((retried.ok, retried.failed), (0, 1), "only the failed one");
    }

    #[test]
    fn a_new_version_or_generation_is_extracted_and_counted_once() {
        let (root, plan, mut db) = setup();
        let r = root.path();
        add_pdf(
            &db,
            r,
            "2611.00001",
            1,
            "arxiv/pdf/2611/fail-2611.00001v1.pdf",
        );
        add_pdf(
            &db,
            r,
            "2611.00002",
            1,
            "arxiv/pdf/2611/ok-2611.00002v1.pdf",
        );
        run_extract(&mut db, &plan).unwrap();
        let st = text_status(&db).unwrap();
        assert_eq!((st.ok, st.failed, st.pending), (1, 1, 0));

        // A v2 arrives for the failed paper: its v1 row stops counting.
        add_pdf(
            &db,
            r,
            "2611.00001",
            2,
            "arxiv/pdf/2611/ok-2611.00001v2.pdf",
        );
        let st = text_status(&db).unwrap();
        assert_eq!((st.ok, st.failed, st.pending), (1, 0, 1));
        // The other paper's PDF is fetched again in a new generation.
        db.conn
            .execute(
                "UPDATE pdfs SET generation = 2 WHERE paper_id = '2611.00002'",
                [],
            )
            .unwrap();
        let st = text_status(&db).unwrap();
        assert_eq!((st.ok, st.failed, st.pending), (0, 0, 2));

        let again = run_extract(&mut db, &plan).unwrap();
        assert_eq!(again.ok, 2);
        let st = text_status(&db).unwrap();
        assert_eq!((st.ok, st.failed, st.pending), (2, 0, 0));
        let g: i64 = db
            .conn
            .query_row(
                "SELECT generation FROM texts WHERE paper_id = '2611.00002'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(g, 2);
    }

    #[test]
    fn a_run_that_fails_on_every_pdf_is_an_error() {
        let (root, plan, mut db) = setup();
        for i in 0..3 * MIN_TO_JUDGE_TOOL {
            let id = format!("2611.{i:05}");
            add_pdf(
                &db,
                root.path(),
                &id,
                1,
                &format!("arxiv/pdf/2611/fail-{id}v1.pdf"),
            );
        }
        let e = run_extract(&mut db, &plan).unwrap_err();
        assert!(e.to_string().contains("extractions all failed"), "{e}");
        // It stops early and records the failures it saw: at most one
        // result in progress per worker and one queued per worker arrive
        // after the stop.
        let st = text_status(&db).unwrap();
        let max = MIN_TO_JUDGE_TOOL + 2 * plan.jobs;
        assert!((MIN_TO_JUDGE_TOOL..=max).contains(&st.failed), "{st:?}");
        assert_eq!(st.failed + st.pending, 3 * MIN_TO_JUDGE_TOOL);
    }

    #[test]
    fn retry_gets_past_pdfs_that_always_fail() {
        let (root, mut plan, mut db) = setup();
        let r = root.path();
        // Submitted newest first, so the failing PDFs lead the queue.
        for i in 0..2 * MIN_TO_JUDGE_TOOL {
            let id = format!("2611.{i:05}");
            add_pdf(&db, r, &id, 1, &format!("arxiv/pdf/2611/fail-{id}v1.pdf"));
        }
        let late = "2611.99999";
        add_pdf(
            &db,
            r,
            late,
            1,
            &format!("arxiv/pdf/2611/empty-{late}v1.pdf"),
        );
        db.conn
            .execute(
                "INSERT INTO papers (id, datestamp, submitted, latest_version, harvested_at)
                 SELECT paper_id, 'x', CASE WHEN paper_id = ?1 THEN '2000' ELSE '2026' END,
                        'v1', 'x' FROM pdfs",
                params![late],
            )
            .unwrap();
        // Every PDF was tried before and failed.
        db.conn
            .execute(
                "INSERT INTO texts (paper_id, version, generation, status, error, extractor,
                                    extracted_at)
                 SELECT paper_id, version, generation, 'failed', 'e', 'x', 'x' FROM pdfs",
                [],
            )
            .unwrap();
        // A retry does not judge the tool by them, and reaches the PDF at
        // the end of the queue.
        plan.retry = true;
        run_extract(&mut db, &plan).unwrap();
        assert_eq!(status_of(&db, late).0, "empty");
    }

    #[test]
    fn a_failure_removes_earlier_text_of_the_same_version() {
        let (root, plan, mut db) = setup();
        let r = root.path();
        add_pdf(
            &db,
            r,
            "2611.00001",
            1,
            "arxiv/pdf/2611/fail-2611.00001v1.pdf",
        );
        // Text from an extraction of an earlier generation.
        let stale = r.join("text/arxiv/pdf/2611/fail-2611.00001v1.pdf.txt");
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "old").unwrap();
        run_extract(&mut db, &plan).unwrap();
        assert_eq!(status_of(&db, "2611.00001").0, "failed");
        assert!(!stale.exists(), "earlier text left in place");
    }

    #[test]
    fn a_retry_with_a_broken_tool_stops_and_keeps_empty_texts() {
        let (root, mut plan, mut db) = setup();
        let r = root.path();
        let broken = r.join("broken-pdftotext");
        std::fs::write(
            &broken,
            "#!/bin/sh\n[ \"$1\" = -v ] && { echo 'pdftotext version 0.0-test' >&2; exit 0; }\nexit 134\n",
        )
        .unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
        let n = 3 * MIN_TO_JUDGE_TOOL;
        for i in 0..n {
            let id = format!("2611.{i:05}");
            let pdf = format!("arxiv/pdf/2611/empty-{id}v1.pdf");
            add_pdf(&db, r, &id, 1, &pdf);
            let text = r.join(text_path(&pdf));
            std::fs::create_dir_all(text.parent().unwrap()).unwrap();
            std::fs::write(&text, "\x0c").unwrap();
        }
        db.conn
            .execute(
                "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages,
                                    extractor, extracted_at)
                 SELECT paper_id, version, generation, 'empty', 'text/' || path || '.txt', 1, 1,
                        'x', 'x' FROM pdfs",
                [],
            )
            .unwrap();
        plan.pdftotext = broken;
        plan.retry = true;
        assert!(run_extract(&mut db, &plan).is_err());
        let st = text_status(&db).unwrap();
        assert!(st.empty >= n - MIN_TO_JUDGE_TOOL - 2 * plan.jobs, "{st:?}");
        let files = std::fs::read_dir(r.join("text/arxiv/pdf/2611"))
            .unwrap()
            .count();
        assert_eq!(files, st.empty, "a file for each empty row");
    }

    #[test]
    fn refuses_a_root_without_the_marker() {
        let (root, plan, mut db) = setup();
        add_pdf(
            &db,
            root.path(),
            "2611.00001",
            1,
            "arxiv/pdf/2611/ok-2611.00001v1.pdf",
        );
        std::fs::remove_file(root.path().join(MARKER)).unwrap();
        let e = run_extract(&mut db, &plan).unwrap_err();
        assert!(e.to_string().contains(MARKER), "{e}");
        assert!(!root.path().join("text").exists());
    }

    #[test]
    fn classifies_by_characters_per_page() {
        let page = |n: usize| "x".repeat(n) + "\u{c}";
        assert_eq!(classify(&page(MIN_CHARS_PER_PAGE)), (1, true));
        assert_eq!(classify(&page(MIN_CHARS_PER_PAGE - 1)), (1, false));
        assert_eq!(classify(&(page(500) + &page(0))), (2, true));
        assert_eq!(classify(&(page(100) + &page(100) + &page(100))), (3, false));
        // Whitespace does not count; text with no form feed is one page.
        assert_eq!(classify(&" \n\t".repeat(1000)), (1, false));
    }

    /// The real pdftotext on a hand-written two-page PDF. Skipped when
    /// pdftotext is not installed.
    #[test]
    fn real_pdftotext_on_the_fixture() {
        let Ok(version) = extractor_version(Path::new("pdftotext")) else {
            eprintln!("pdftotext not installed; skipping");
            return;
        };
        assert!(version.starts_with("pdftotext version"));
        let (root, mut plan, mut db) = setup();
        plan.pdftotext = PathBuf::from("pdftotext");
        plan.timeout = Duration::from_secs(60);
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdftotext/two-pages.pdf");
        add_pdf(
            &db,
            root.path(),
            "2611.00001",
            1,
            "arxiv/pdf/2611/2611.00001v1.pdf",
        );
        std::fs::copy(
            &fixture,
            root.path().join("arxiv/pdf/2611/2611.00001v1.pdf"),
        )
        .unwrap();
        let r = run_extract(&mut db, &plan).unwrap();
        assert_eq!(r.ok, 1);
        let text =
            std::fs::read_to_string(root.path().join("text/arxiv/pdf/2611/2611.00001v1.pdf.txt"))
                .unwrap();
        assert!(text.starts_with("This is page one"), "{text:.80}");
        assert_eq!(text.matches('\u{c}').count(), 2);
    }
}
