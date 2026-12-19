//! A markdown digest of the papers the matcher flagged that no earlier
//! digest reported.
//!
//! A (paper, profile) pair is reported once as weak and once more if it
//! later becomes strong. The `digested` table records what was reported,
//! so a day the digest did not run is covered by the next one, and a profile
//! edit that judges old pairs again does not report them again at the same
//! or a weaker verdict.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{ToSql, params, params_from_iter};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::db::Db;
use crate::profile::is_name;
use crate::write::{self, DigestedRecordArgs, DigestedRow, MAX_DIGEST_ROWS, Target};

/// One flagged (paper, profile) pair with the paper's metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Flag {
    pub paper_id: String,
    pub profile: String,
    /// `strong` or `weak`.
    pub verdict: String,
    /// Problem and implementation names from the profile.
    pub matches: Vec<String>,
    /// One-sentence mechanism summary, or `None` for pre-v8 verdicts.
    pub mechanism: Option<String>,
    pub reason: String,
    /// Prompt hash of the winning judgement row.
    pub prompt: String,
    pub title: String,
    /// v1 posting time, RFC 3339.
    pub submitted: String,
    pub category: String,
    pub authors: String,
}

/// Flagged pairs from `model` that no digest has reported at this verdict
/// or a stronger one. Only each pair's most recent verdict from the model
/// counts, so a pair judged weak and later, after a profile edit, none is
/// not reported. Deleted papers are left out.
pub fn pending(db: &Db, model: &str) -> Result<Vec<Flag>> {
    pending_for_profiles(db, model, None)
}

/// As [`pending`], optionally scoped in SQL to `profiles` (`Some(&[])` returns
/// empty without querying).
pub(crate) fn pending_for_profiles(
    db: &Db,
    model: &str,
    profiles: Option<&[&str]>,
) -> Result<Vec<Flag>> {
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(model.to_string())];
    let profile_filter = match profiles {
        None => String::new(),
        Some([]) => return Ok(Vec::new()),
        Some(list) => {
            let placeholders = (0..list.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            for &name in list {
                args.push(Box::new(name.to_string()));
            }
            format!(" AND j.profile IN ({placeholders})")
        }
    };
    let sql = format!(
        "SELECT j.paper_id, j.profile, j.verdict, j.matches, j.mechanism, j.reason, j.prompt,
                coalesce(p.title, ''), coalesce(p.submitted, ''),
                coalesce(p.primary_category, ''), coalesce(p.authors, '')
         FROM judgements j JOIN papers p ON p.id = j.paper_id
         WHERE j.model = ?1 AND j.verdict IN ('strong', 'weak') AND p.deleted = 0{profile_filter}
           AND j.judged_at = (SELECT max(k.judged_at) FROM judgements k
                              WHERE k.paper_id = j.paper_id AND k.profile = j.profile
                                AND k.model = j.model)
           AND NOT EXISTS (SELECT 1 FROM digested d
                           WHERE d.paper_id = j.paper_id AND d.profile = j.profile
                             AND (d.verdict = 'strong' OR j.verdict = 'weak'))
         ORDER BY p.submitted DESC, j.paper_id, j.profile"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, String>(10)?,
        ))
    })?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        let (
            paper_id,
            profile,
            verdict,
            matches,
            mechanism,
            reason,
            prompt,
            title,
            submitted,
            category,
            authors,
        ) = row?;
        // Two prompts judged in the same second tie on judged_at; keep one.
        if !seen.insert((paper_id.clone(), profile.clone())) {
            continue;
        }
        let matches: Vec<String> = serde_json::from_str(&matches)
            .with_context(|| format!("matches of {paper_id} {profile}: {matches}"))?;
        out.push(Flag {
            paper_id,
            profile,
            verdict,
            matches,
            mechanism,
            reason,
            prompt,
            title,
            submitted,
            category,
            authors,
        });
    }
    Ok(out)
}

fn insert(conn: &rusqlite::Connection, flags: &[Flag], digest: &str) -> Result<()> {
    insert_rows(conn, &rows(flags), digest)
}

/// The `digested` rows of `flags`.
fn rows(flags: &[Flag]) -> Vec<DigestedRow> {
    flags
        .iter()
        .map(|f| DigestedRow {
            paper_id: f.paper_id.clone(),
            profile: f.profile.clone(),
            verdict: f.verdict.clone(),
        })
        .collect()
}

/// `digested.record` on `conn`, in the caller's transaction: record `rows`
/// as reported by the digest named `digest`. Writing the same rows again
/// stores the same values.
pub(crate) fn insert_rows(
    conn: &rusqlite::Connection,
    rows: &[DigestedRow],
    digest: &str,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO digested (paper_id, profile, verdict, digest) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (paper_id, profile) DO UPDATE SET
             verdict = excluded.verdict, digest = excluded.digest",
    )?;
    for r in rows {
        stmt.execute(params![r.paper_id, r.profile, r.verdict, digest])?;
    }
    Ok(())
}

/// Record `flags` as reported by the digest named `digest`, in one
/// transaction.
#[cfg(test)]
fn record(db: &mut Db, flags: &[Flag], digest: &str) -> Result<()> {
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    insert(&tx, flags, digest)?;
    tx.commit()?;
    Ok(())
}

/// Render the pending flags of `model`. With `out`, write the digest
/// there and record its pairs under the digest name `now`'s UTC date. With
/// `by_profile` as well, also write each profile's flags to
/// `<out's directory>/<profile>/<out's file name>`, for the profiles that
/// have flags. Without `out`, print the digest and record nothing. With
/// `skip_empty` and `out`, a digest with no flags writes no file and
/// records nothing. Returns the flags in the digest.
///
/// With [`Target::Direct`] the pairs are inserted in a transaction that
/// commits only after the files are written; if a profile name is not a
/// valid directory name, a write fails or the commit fails, the files this
/// run wrote, `out` included, are removed and nothing is recorded.
///
/// With [`Target::Serve`] (docs/design-serve-writes.md, "The digest's rows
/// and files"), a digest of more than [`MAX_DIGEST_ROWS`] pairs fails before
/// it writes a file, whether or not a `serve` listens. The files are
/// written, then the pairs are sent in one `digested.record`. A refusal
/// that wrote nothing removes the files; one after an attempt that may
/// have been written keeps them, and so does a
/// write whose retries ran out with such an attempt, since its rows may
/// still land: a flag reported twice is better than one recorded as
/// reported and in no file.
pub fn run(
    db: &mut Db,
    model: &str,
    out: Option<&Path>,
    by_profile: bool,
    skip_empty: bool,
    now: DateTime<Utc>,
    writes: &Target,
) -> Result<Vec<Flag>> {
    let flags = pending(db, model)?;
    if skip_empty && out.is_some() && flags.is_empty() {
        return Ok(flags);
    }
    let Some(path) = out else {
        use std::io::Write;
        let text = render(&flags, model, now, None);
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(text.as_bytes())?;
        stdout.flush()?;
        return Ok(flags);
    };
    if let Target::Serve(_) = writes {
        return run_through_serve(db, model, path, by_profile, now, writes, flags);
    }
    let text = render(&flags, model, now, None);
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    insert(&tx, &flags, &now.format("%Y-%m-%d").to_string())?;
    write_file(path, &text)?;
    let mut written = vec![path.to_path_buf()];
    let done = if by_profile {
        write_profiles(&flags, model, now, path, &mut written)
    } else {
        Ok(())
    }
    .and_then(|()| tx.commit().map_err(anyhow::Error::from));
    match done {
        Ok(()) => Ok(flags),
        Err(e) => Err(remove_written(&written, e)),
    }
}

/// [`run`] with `out` through `serve`: the files first, then the rows.
fn run_through_serve(
    db: &mut Db,
    model: &str,
    path: &Path,
    by_profile: bool,
    now: DateTime<Utc>,
    writes: &Target,
    flags: Vec<Flag>,
) -> Result<Vec<Flag>> {
    anyhow::ensure!(
        flags.len() <= MAX_DIGEST_ROWS,
        "{} flags to report, more than the {MAX_DIGEST_ROWS} that serve records in one \
         request; no file was written. Run this one digest with {}=direct",
        flags.len(),
        write::WRITES_ENV
    );
    let text = render(&flags, model, now, None);
    write_file(path, &text)?;
    let mut written = vec![path.to_path_buf()];
    if by_profile && let Err(e) = write_profiles(&flags, model, now, path, &mut written) {
        return Err(remove_written(&written, e));
    }
    if flags.is_empty() {
        return Ok(flags);
    }
    let args = DigestedRecordArgs {
        digest: now.format("%Y-%m-%d").to_string(),
        rows: rows(&flags),
    };
    let mut client = write::Client::new(writes.clone());
    let n = args.rows.len();
    let recorded = client.write(
        "digested.record",
        &args,
        None,
        || {
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            insert_rows(&tx, &args.rows, &args.digest)?;
            tx.commit()?;
            Ok(())
        },
        |r| match r["written"].as_u64() {
            Some(w) if w as usize == n => Ok(()),
            _ => anyhow::bail!("serve answered {r} for {n} rows"),
        },
    );
    tracing::info!("{}", client.summary());
    match recorded {
        Ok(()) => Ok(flags),
        Err(e) if client.may_have_written => {
            let kept: Vec<String> = written.iter().map(|p| p.display().to_string()).collect();
            Err(e.context(format!(
                "the digest's rows may still be recorded by serve, so its files are kept: {}. \
                 If the rows did not land, the next digest reports these flags again",
                kept.join(", ")
            )))
        }
        Err(e) => Err(remove_written(&written, e)),
    }
}

/// Remove the files a failed run wrote, newest first, so that a run killed
/// part way leaves the combined digest among the files left. Each file that
/// cannot be removed is named in the returned error.
fn remove_written(written: &[PathBuf], mut e: anyhow::Error) -> anyhow::Error {
    for p in written.iter().rev() {
        if let Err(r) = std::fs::remove_file(p) {
            e = e.context(format!("could not remove {}: {r}", p.display()));
        }
    }
    e
}

/// Write one digest per profile in `flags` to `<out's directory>/<profile>/
/// <out's file name>`, pushing each path to `written` once it exists.
fn write_profiles(
    flags: &[Flag],
    model: &str,
    now: DateTime<Utc>,
    out: &Path,
    written: &mut Vec<PathBuf>,
) -> Result<()> {
    let name = out
        .file_name()
        .with_context(|| format!("{} has no file name", out.display()))?;
    let dir = out.parent().unwrap_or(Path::new(""));
    let mut by: BTreeMap<&str, Vec<Flag>> = BTreeMap::new();
    for f in flags {
        by.entry(&f.profile).or_default().push(f.clone());
    }
    for (profile, list) in by {
        anyhow::ensure!(
            is_name(profile),
            "profile {profile:?} is not a valid name for a directory"
        );
        let path = dir.join(profile).join(name);
        write_file(&path, &render(&list, model, now, Some(profile)))?;
        written.push(path);
    }
    Ok(())
}

/// Backslash-escape markdown, HTML and `$` punctuation, and put the text
/// on one line.
fn md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        for c in word.chars() {
            if matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '$' | '~' | '&'
            ) {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out
}

/// The first three authors, then "et al." if there are more.
fn short_authors(authors: &str) -> String {
    let names: Vec<&str> = authors
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if names.len() > 3 {
        format!("{} et al.", names[..3].join(", "))
    } else {
        names.join(", ")
    }
}

/// `s` as a markdown code span.
fn code(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.contains('`') {
        format!("`` {s} ``")
    } else {
        format!("`{s}`")
    }
}

fn day(rfc3339: &str) -> &str {
    rfc3339.get(..10).unwrap_or(rfc3339)
}

fn link(id: &str) -> String {
    format!("[{id}](https://arxiv.org/abs/{id})")
}

fn matched(f: &Flag) -> String {
    if f.matches.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = f.matches.iter().map(|m| md(m)).collect();
        format!(" ({})", names.join("; "))
    }
}

/// Render the digest. Papers with a strong verdict for any profile come
/// first, one entry per paper listing every pair of it in `flags`. The
/// other papers follow grouped by profile, then by the first problem or
/// implementation their verdict names. Newest submissions first throughout.
pub fn render(flags: &[Flag], model: &str, now: DateTime<Utc>, profile: Option<&str>) -> String {
    let mut s = String::new();
    let _ = write!(s, "# Papers flagged {}", now.format("%Y-%m-%d"));
    if let Some(p) = profile {
        let _ = write!(s, " for {}", md(p));
    }
    s.push_str("\n\n");
    if flags.is_empty() {
        let _ = writeln!(
            s,
            "No flagged papers from {} since the last digest.",
            code(model)
        );
        return s;
    }
    let strong_papers: HashSet<&str> = flags
        .iter()
        .filter(|f| f.verdict == "strong")
        .map(|f| f.paper_id.as_str())
        .collect();
    let strong = flags.iter().filter(|f| f.verdict == "strong").count();
    let papers: HashSet<&str> = flags.iter().map(|f| f.paper_id.as_str()).collect();
    let _ = writeln!(
        s,
        "{strong} strong and {} weak verdicts from {} on {} papers, \
         each not reported at that verdict by an earlier digest.",
        flags.len() - strong,
        code(model),
        papers.len()
    );

    if !strong_papers.is_empty() {
        let _ = writeln!(s, "\n## Strong");
        // `flags` is ordered newest first; keep the first position of each paper.
        let mut order: Vec<&str> = Vec::new();
        let mut by_paper: HashMap<&str, Vec<&Flag>> = HashMap::new();
        for f in flags {
            if strong_papers.contains(f.paper_id.as_str()) {
                let pairs = by_paper.entry(&f.paper_id).or_default();
                if pairs.is_empty() {
                    order.push(&f.paper_id);
                }
                pairs.push(f);
            }
        }
        for id in order {
            let pairs = &by_paper[id];
            let p = pairs[0];
            let _ = writeln!(s, "\n### {}\n", md(&p.title));
            let _ = writeln!(
                s,
                "{} · {} · submitted {} · {}\n",
                link(id),
                md(&p.category),
                day(&p.submitted),
                md(&short_authors(&p.authors))
            );
            for f in pairs {
                let _ = writeln!(
                    s,
                    "- {}, {}{}: {}",
                    md(&f.profile),
                    f.verdict,
                    matched(f),
                    md(&f.reason)
                );
            }
        }
    }

    let mut weak: BTreeMap<&str, BTreeMap<&str, Vec<&Flag>>> = BTreeMap::new();
    for f in flags {
        if strong_papers.contains(f.paper_id.as_str()) {
            continue;
        }
        let problem = f.matches.first().map_or("", String::as_str);
        weak.entry(&f.profile)
            .or_default()
            .entry(problem)
            .or_default()
            .push(f);
    }
    if !weak.is_empty() {
        let _ = writeln!(s, "\n## Weak");
        for (profile, problems) in weak {
            let _ = writeln!(s, "\n### {}", md(profile));
            for (problem, list) in problems {
                let heading = if problem.is_empty() {
                    "No problem named".to_string()
                } else {
                    md(problem)
                };
                let _ = writeln!(s, "\n#### {heading}\n");
                for f in list {
                    let _ = writeln!(
                        s,
                        "- {} {}, submitted {}: {}",
                        link(&f.paper_id),
                        md(&f.title),
                        day(&f.submitted),
                        md(&f.reason)
                    );
                }
            }
        }
    }
    s
}

/// Write `text` to `path` through a temporary file beside it, so a reader
/// never sees a partial digest. Fails if `path` exists: the pairs an
/// earlier digest reported are recorded and would not be reported again.
pub fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".part.{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    // A hard link, unlike a rename, fails when the target exists.
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    linked.with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper(db: &Db, id: &str, submitted: &str, title: &str) {
        db.conn
            .execute(
                "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                                     harvested_at)
                 VALUES (?1, '2026-12-01', ?2, 'cs.DC', ?3, 'A One, B Two, C Three, D Four', 'x')",
                params![id, submitted, title],
            )
            .unwrap();
    }

    fn judged(db: &Db, id: &str, profile: &str, prompt: &str, verdict: &str, at: &str) {
        db.conn
            .execute(
                "INSERT INTO judgements VALUES (?1, ?2, 'm', ?3, ?4, '[\"P1\"]', 'because', 1.0, ?5, NULL)",
                params![id, profile, prompt, verdict, at],
            )
            .unwrap();
    }

    fn ids(flags: &[Flag]) -> Vec<(String, String, String)> {
        flags
            .iter()
            .map(|f| (f.paper_id.clone(), f.profile.clone(), f.verdict.clone()))
            .collect()
    }

    fn t(s: &str) -> (String, String, String) {
        let v: Vec<&str> = s.split(' ').collect();
        (v[0].into(), v[1].into(), v[2].into())
    }

    #[test]
    fn pending_returns_mechanism_and_prompt_and_scopes_to_profiles() {
        let db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        paper(&db, "2", "2026-12-03T00:00:00Z", "Two");
        db.conn
            .execute(
                "INSERT INTO judgements VALUES ('1', 'alpha', 'm', 'prompt-a', 'strong', '[\"P1\"]',
                                                'reason-a', 1.0, '2026-12-04T00:00:00Z', 'mech-a')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO judgements VALUES ('2', 'beta', 'm', 'prompt-b', 'weak', '[]',
                                                'reason-b', 1.0, '2026-12-04T00:00:00Z', NULL)",
                [],
            )
            .unwrap();

        let all = pending(&db, "m").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].paper_id, "2");
        assert_eq!(all[0].mechanism, None);
        assert_eq!(all[0].prompt, "prompt-b");
        assert_eq!(all[1].paper_id, "1");
        assert_eq!(all[1].mechanism.as_deref(), Some("mech-a"));
        assert_eq!(all[1].prompt, "prompt-a");

        let only_alpha = pending_for_profiles(&db, "m", Some(&["alpha"])).unwrap();
        assert_eq!(ids(&only_alpha), vec![t("1 alpha strong")]);
        assert_eq!(only_alpha[0].mechanism.as_deref(), Some("mech-a"));
        assert_eq!(only_alpha[0].prompt, "prompt-a");

        assert!(
            pending_for_profiles(&db, "m", Some(&[]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reports_each_pair_once_and_again_when_it_becomes_strong() {
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        paper(&db, "2", "2026-12-03T00:00:00Z", "Two");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        judged(&db, "2", "a", "h1", "none", "2026-12-04T00:00:00Z");
        judged(&db, "2", "b", "h1", "strong", "2026-12-04T00:00:00Z");
        let first = pending(&db, "m").unwrap();
        assert_eq!(
            ids(&first),
            vec![t("2 b strong"), t("1 a weak")],
            "newest first"
        );
        record(&mut db, &first, "d1").unwrap();
        assert!(pending(&db, "m").unwrap().is_empty(), "nothing new");

        // A profile edit judges the pairs again: 1/a weak again is not new,
        // 1/a strong is.
        judged(&db, "1", "a", "h2", "strong", "2026-12-05T00:00:00Z");
        judged(&db, "2", "b", "h2", "weak", "2026-12-05T00:00:00Z");
        assert_eq!(ids(&pending(&db, "m").unwrap()), vec![t("1 a strong")]);
    }

    #[test]
    fn a_reported_weak_pair_is_not_reported_again_as_weak() {
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        let f = pending(&db, "m").unwrap();
        record(&mut db, &f, "d1").unwrap();
        judged(&db, "1", "a", "h2", "weak", "2026-12-05T00:00:00Z");
        assert!(pending(&db, "m").unwrap().is_empty());
    }

    #[test]
    fn only_the_latest_verdict_of_a_pair_counts() {
        let db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        judged(&db, "1", "a", "h2", "none", "2026-12-05T00:00:00Z");
        assert!(pending(&db, "m").unwrap().is_empty());
    }

    #[test]
    fn two_verdicts_in_the_same_second_give_one_flag() {
        let db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        judged(&db, "1", "a", "h2", "weak", "2026-12-04T00:00:00Z");
        assert_eq!(ids(&pending(&db, "m").unwrap()), vec![t("1 a weak")]);
    }

    #[test]
    fn other_models_and_deleted_papers_are_left_out() {
        let db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        paper(&db, "2", "2026-12-02T00:00:00Z", "Two");
        db.conn
            .execute("UPDATE papers SET deleted = 1 WHERE id = '2'", [])
            .unwrap();
        judged(&db, "2", "a", "h1", "strong", "2026-12-04T00:00:00Z");
        db.conn
            .execute(
                "INSERT INTO judgements VALUES ('1', 'a', 'other', 'h1', 'strong', '[]', 'r', 1.0,
                                                '2026-12-04T00:00:00Z', NULL)",
                [],
            )
            .unwrap();
        assert!(pending(&db, "m").unwrap().is_empty());
    }

    #[test]
    fn run_records_only_after_the_digest_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        let now = Utc::now();
        let digested = |db: &Db| -> i64 {
            db.conn
                .query_row("SELECT count(*) FROM digested", [], |r| r.get(0))
                .unwrap()
        };

        let taken = dir.path().join("taken.md");
        std::fs::write(&taken, "earlier").unwrap();
        assert!(
            run(
                &mut db,
                "m",
                Some(&taken),
                false,
                false,
                now,
                &Target::Direct
            )
            .is_err()
        );
        assert_eq!(digested(&db), 0, "a failed write records nothing");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "earlier");

        let f = run(&mut db, "m", None, false, false, now, &Target::Direct).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(digested(&db), 0, "printing records nothing");

        let out = dir.path().join("d.md");
        let f = run(&mut db, "m", Some(&out), false, false, now, &Target::Direct).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(digested(&db), 1);
        assert!(std::fs::read_to_string(&out).unwrap().contains("One"));
        let again = dir.path().join("again.md");
        assert!(
            run(
                &mut db,
                "m",
                Some(&again),
                false,
                false,
                now,
                &Target::Direct
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn skip_empty_writes_and_records_nothing_without_flags() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let empty = dir.path().join("empty.md");
        assert!(
            run(&mut db, "m", Some(&empty), true, true, now, &Target::Direct)
                .unwrap()
                .is_empty()
        );
        assert!(!empty.exists(), "no flags, no file");
        assert!(
            !dir.path().read_dir().unwrap().any(|_| true),
            "no profile files either"
        );

        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        let out = dir.path().join("d.md");
        assert_eq!(
            run(&mut db, "m", Some(&out), true, true, now, &Target::Direct)
                .unwrap()
                .len(),
            1
        );
        assert!(std::fs::read_to_string(&out).unwrap().contains("One"));
        let recorded: i64 = db
            .conn
            .query_row("SELECT count(*) FROM digested", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            recorded, 1,
            "a digest with flags is written and recorded as usual"
        );
    }

    #[test]
    fn by_profile_writes_each_profile_its_own_flags() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "Alpha paper");
        paper(&db, "2", "2026-12-02T00:00:00Z", "Beta paper");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        judged(&db, "2", "b-c", "h1", "strong", "2026-12-04T00:00:00Z");
        let now = Utc::now();
        let digested = |db: &Db| -> i64 {
            db.conn
                .query_row("SELECT count(*) FROM digested", [], |r| r.get(0))
                .unwrap()
        };

        // A profile file that already exists fails the run: the combined
        // file and the other profile's file are removed and nothing is
        // recorded.
        let out = dir.path().join("d.md");
        std::fs::create_dir_all(dir.path().join("b-c")).unwrap();
        std::fs::write(dir.path().join("b-c/d.md"), "earlier").unwrap();
        assert!(run(&mut db, "m", Some(&out), true, false, now, &Target::Direct).is_err());
        assert_eq!(digested(&db), 0);
        assert!(!out.exists());
        assert!(!dir.path().join("a/d.md").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b-c/d.md")).unwrap(),
            "earlier"
        );

        let out = dir.path().join("e.md");
        run(&mut db, "m", Some(&out), true, false, now, &Target::Direct).unwrap();
        assert_eq!(digested(&db), 2);
        let all = std::fs::read_to_string(&out).unwrap();
        assert!(all.contains("Alpha paper") && all.contains("Beta paper"));
        let a = std::fs::read_to_string(dir.path().join("a/e.md")).unwrap();
        assert!(a.starts_with(&format!(
            "# Papers flagged {} for a\n",
            now.format("%Y-%m-%d")
        )));
        assert!(
            a.contains("Alpha paper") && !a.contains("Beta paper"),
            "{a}"
        );
        let bc = std::fs::read_to_string(dir.path().join("b-c/e.md")).unwrap();
        assert!(
            bc.contains("Beta paper") && !bc.contains("Alpha paper"),
            "{bc}"
        );
    }

    #[test]
    fn a_failed_commit_removes_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        // A deferred foreign key checked only at COMMIT makes the commit fail.
        db.conn
            .execute_batch(
                "CREATE TABLE parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE child (p INTEGER REFERENCES parent (id)
                     DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER fail_commit AFTER INSERT ON digested
                 BEGIN INSERT INTO child VALUES (1); END;",
            )
            .unwrap();
        for by_profile in [false, true] {
            let out = dir.path().join("d.md");
            assert!(
                run(
                    &mut db,
                    "m",
                    Some(&out),
                    by_profile,
                    false,
                    Utc::now(),
                    &Target::Direct
                )
                .is_err()
            );
            assert!(!out.exists(), "by_profile {by_profile}");
            assert!(!dir.path().join("a/d.md").exists());
        }
    }

    #[test]
    fn remove_written_names_each_file_it_could_not_remove() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.md");
        std::fs::write(&there, "x").unwrap();
        let stuck = dir.path().join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        let e = remove_written(
            &[there.clone(), stuck.clone()],
            anyhow::anyhow!("write failed"),
        );
        assert!(!there.exists());
        let msg = format!("{e:#}");
        assert!(msg.contains("write failed"), "{msg}");
        assert!(
            msg.contains(&format!("could not remove {}", stuck.display())),
            "{msg}"
        );
        assert!(
            !msg.contains(&format!("could not remove {}", there.display())),
            "{msg}"
        );
    }

    #[test]
    fn by_profile_refuses_a_profile_name_that_is_not_a_directory_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "../x", "h1", "weak", "2026-12-04T00:00:00Z");
        let out = dir.path().join("sub/d.md");
        assert!(
            run(
                &mut db,
                "m",
                Some(&out),
                true,
                false,
                Utc::now(),
                &Target::Direct
            )
            .is_err()
        );
        assert!(!out.exists());
        assert!(!dir.path().join("x").exists());
    }

    /// `profile::check` refuses a profile named `flag`, but a database can
    /// hold judgements under that name. It is a valid directory name, so the
    /// digest is written and recorded.
    #[test]
    fn by_profile_writes_judgements_of_a_profile_named_flag() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Db::open_in_memory().unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(
            &db,
            "1",
            crate::profile::RESERVED_NAME,
            "h1",
            "weak",
            "2026-12-04T00:00:00Z",
        );
        let out = dir.path().join("d.md");
        run(
            &mut db,
            "m",
            Some(&out),
            true,
            false,
            Utc::now(),
            &Target::Direct,
        )
        .unwrap();
        assert!(out.exists());
        let own = dir.path().join("flag/d.md");
        assert!(std::fs::read_to_string(own).unwrap().contains("One"));
        assert!(pending(&db, "m").unwrap().is_empty(), "recorded");
    }

    /// A database file with one weak flag, in a directory with a short
    /// path (a socket path is limited to 104 bytes on macOS).
    fn flagged_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix("rd")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("r.db");
        let db = Db::open(&path).unwrap();
        paper(&db, "1", "2026-12-02T00:00:00Z", "One");
        judged(&db, "1", "a", "h1", "weak", "2026-12-04T00:00:00Z");
        (dir, path)
    }

    fn digested(path: &Path) -> i64 {
        Db::open(path)
            .unwrap()
            .conn
            .query_row("SELECT count(*) FROM digested", [], |r| r.get(0))
            .unwrap()
    }

    /// A listener on `path` whose `digested.record` calls `hook` before it
    /// commits, with the hook's call count.
    fn listener(
        path: &Path,
        hook: impl Fn(usize) -> rusqlite::Result<()> + Send + Sync + 'static,
    ) -> (
        write::Listener,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let hook: write::Hook = Arc::new(move |op| {
            if op != "digested.record" {
                return Ok(());
            }
            hook(counted.fetch_add(1, Ordering::SeqCst))
        });
        let l = write::Listener::start_with(
            path,
            write::Settings {
                before_commit: Some(hook),
                ..write::Settings::default()
            },
        )
        .unwrap()
        .unwrap();
        (l, calls)
    }

    fn sqlite(code: std::os::raw::c_int) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some("refused by the test".into()),
        )
    }

    fn through(l: &write::Listener, retry: write::Retry) -> Target {
        Target::Serve(write::Serve {
            socket: l.socket().to_path_buf(),
            retry,
        })
    }

    fn retry(reply_ms: u64, first_wait_ms: u64, retry_for_ms: u64) -> write::Retry {
        write::Retry {
            retry_for: std::time::Duration::from_millis(retry_for_ms),
            reply_timeout: std::time::Duration::from_millis(reply_ms),
            first_wait: std::time::Duration::from_millis(first_wait_ms),
            max_wait: std::time::Duration::from_millis(first_wait_ms * 4),
        }
    }

    /// Through serve the files are written, then the rows; `ok` keeps both.
    #[test]
    fn a_digest_through_serve_writes_its_files_then_its_rows() {
        let (dir, path) = flagged_db();
        let (l, calls) = listener(&path, |_| Ok(()));
        let out = dir.path().join("out/d.md");
        let writes = through(&l, retry(20_000, 50, 20_000));
        let f = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            true,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap();
        assert_eq!(f.len(), 1);
        assert!(out.exists() && dir.path().join("out/a/d.md").exists());
        assert_eq!(digested(&path), 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A refusal that wrote nothing (`invalid`) removes the files. Red with
    /// the files kept on every error.
    #[test]
    fn a_digest_refused_invalid_removes_its_files() {
        let (dir, path) = flagged_db();
        let (l, _) = listener(&path, |_| Err(sqlite(rusqlite::ffi::SQLITE_CONSTRAINT)));
        let out = dir.path().join("d.md");
        let writes = through(&l, retry(20_000, 50, 20_000));
        let e = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            true,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("(invalid)"), "{e:#}");
        assert!(!out.exists() && !dir.path().join("a/d.md").exists());
        assert_eq!(digested(&path), 0);
    }

    /// A write held past every attempt's reply timeout: the outcome is
    /// unknown, so the files are kept and the command fails; the rows land
    /// once the write is let go. Red with the files removed on every error.
    #[test]
    fn a_digest_whose_write_times_out_keeps_its_files() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (dir, path) = flagged_db();
        let release = Arc::new(AtomicBool::new(false));
        let held = release.clone();
        let (l, _) = listener(&path, move |_| {
            while !held.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(())
        });
        let out = dir.path().join("d.md");
        let writes = through(&l, retry(300, 50, 1_500));
        let e = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            false,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("files are kept"), "{e:#}");
        assert!(out.exists());
        release.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while digested(&path) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the held write never landed"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A reply that says nothing about the rows, after the whole request was
    /// sent: the rows may be recorded, so the files are kept. Red with
    /// either reply taken as a refusal.
    #[test]
    fn a_reply_that_cannot_be_read_keeps_the_files() {
        use std::io::{BufRead, BufReader, Write};
        for reply in ["garbage\n", "{\"ok\":true}\n"] {
            let (dir, path) = flagged_db();
            let socket = dir.path().join("s");
            let l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let fake = std::thread::spawn(move || {
                let (mut c, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&c).read_line(&mut line).unwrap();
                c.write_all(reply.as_bytes()).unwrap();
            });
            let out = dir.path().join("d.md");
            let writes = Target::Serve(write::Serve {
                socket,
                retry: retry(20_000, 50, 1_000),
            });
            let e = run(
                &mut Db::open(&path).unwrap(),
                "m",
                Some(&out),
                false,
                false,
                Utc::now(),
                &writes,
            )
            .unwrap_err();
            fake.join().unwrap();
            assert!(format!("{e:#}").contains("files are kept"), "{e:#}");
            assert!(out.exists(), "{reply}");
        }
    }

    /// The first attempt times out, then no `serve` listens and the direct
    /// write fails on the lock the first still holds: its rows land later,
    /// so the files are kept. Red with the direct write's failure taken as
    /// the whole outcome.
    #[test]
    fn a_direct_write_that_fails_after_a_timed_out_attempt_keeps_the_files() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (dir, path) = flagged_db();
        let release = Arc::new(AtomicBool::new(false));
        let held = release.clone();
        let socket = write::socket_path(&path).unwrap();
        let (l, _) = listener(&path, move |_| {
            std::fs::remove_file(&socket).unwrap();
            while !held.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(())
        });
        let out = dir.path().join("d.md");
        let writes = through(&l, retry(1_000, 50, 20_000));
        let mut db = Db::open(&path).unwrap();
        db.conn
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        let e = run(&mut db, "m", Some(&out), false, false, Utc::now(), &writes).unwrap_err();
        release.store(true, Ordering::SeqCst);
        let e = format!("{e:#}");
        assert!(
            e.contains("no serve listening") && e.contains("files are kept"),
            "{e}"
        );
        assert!(out.exists());
    }

    /// The first attempt times out and the retry is refused `invalid`: the
    /// first may still have been written, so the files are kept. Red with
    /// the unknown outcome of an earlier attempt forgotten.
    #[test]
    fn a_refusal_after_a_timed_out_attempt_keeps_the_files() {
        let (dir, path) = flagged_db();
        let (l, calls) = listener(&path, |n| {
            if n == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1000));
            }
            Err(sqlite(rusqlite::ffi::SQLITE_CONSTRAINT))
        });
        let out = dir.path().join("d.md");
        // Attempt 1 times out at 0.3 s; serve refuses it at about 1 s; the
        // retry starts at about 2.3 s and is refused at once.
        let writes = through(&l, retry(300, 2_000, 2_500));
        let e = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            false,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("(invalid)") && e.contains("files are kept"),
            "{e}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(out.exists());
        assert_eq!(digested(&path), 0);
    }

    /// Every attempt refused `database` until the retries run out: nothing
    /// was recorded, which is a definite refusal, so the files are removed
    /// and the command fails. Red with retries used up taken as an unknown
    /// outcome.
    #[test]
    fn a_digest_refused_database_until_its_retries_run_out_removes_its_files() {
        let (dir, path) = flagged_db();
        let (l, calls) = listener(&path, |_| Err(sqlite(rusqlite::ffi::SQLITE_BUSY)));
        let out = dir.path().join("d.md");
        let writes = through(&l, retry(20_000, 50, 1_000));
        let t = std::time::Instant::now();
        let e = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            false,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap_err();
        assert!(t.elapsed() >= std::time::Duration::from_millis(1000));
        assert!(format!("{e:#}").contains("(database)"), "{e:#}");
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 1);
        assert!(!out.exists());
        assert_eq!(digested(&path), 0);
    }

    /// A digest of more than 20,000 pairs through serve fails before it
    /// writes a file, and says to run it with `RESEARCHER_WRITES=direct`.
    /// Red with the check moved after the files are written.
    #[test]
    fn a_digest_over_the_row_limit_writes_no_file() {
        let (dir, path) = flagged_db();
        {
            let mut db = Db::open(&path).unwrap();
            let tx = db.conn.transaction().unwrap();
            for i in 0..MAX_DIGEST_ROWS {
                let id = format!("2612.{i:05}");
                tx.execute(
                    "INSERT INTO papers (id, datestamp, submitted, primary_category, title,
                                         authors, harvested_at)
                     VALUES (?1, '2026-12-01', '2026-12-02T00:00:00Z', 'cs.DC', 'P', 'A', 'x')",
                    params![id],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO judgements VALUES (?1, 'a', 'm', 'h1', 'weak', '[]', 'r', 1.0,
                                                    '2026-12-04T00:00:00Z', NULL)",
                    params![id],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let (l, calls) = listener(&path, |_| Ok(()));
        let out = dir.path().join("d.md");
        let writes = through(&l, retry(20_000, 50, 20_000));
        let e = run(
            &mut Db::open(&path).unwrap(),
            "m",
            Some(&out),
            true,
            false,
            Utc::now(),
            &writes,
        )
        .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("20001 flags") && e.contains("RESEARCHER_WRITES=direct"),
            "{e}"
        );
        assert!(!out.exists());
        assert!(!dir.path().join("a").exists());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn render_puts_strong_papers_first_and_groups_weak_ones() {
        let flag = |id: &str, profile: &str, verdict: &str, problem: &str, title: &str| Flag {
            paper_id: id.into(),
            profile: profile.into(),
            verdict: verdict.into(),
            matches: if problem.is_empty() {
                vec![]
            } else {
                vec![problem.into()]
            },
            mechanism: None,
            reason: "a\nreason".into(),
            prompt: "h1".into(),
            title: title.into(),
            submitted: "2026-12-05T10:00:00Z".into(),
            category: "cs.DC".into(),
            authors: "A One, B Two, C Three, D Four".into(),
        };
        let flags = vec![
            flag("3", "caching", "weak", "Eviction", "Weak paper"),
            flag("2", "caching", "weak", "", "Strong paper"),
            flag("2", "llm", "strong", "Decode", "Strong paper"),
            flag("1", "llm", "weak", "Decode", "1. CENT$: *cost* &amp; Q&A"),
        ];
        let now = DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let s = render(&flags, "Org/M", now, None);
        let expected = "\
# Papers flagged 2026-12-09

1 strong and 3 weak verdicts from `Org/M` on 3 papers, each not reported at that verdict by an earlier digest.

## Strong

### Strong paper

[2](https://arxiv.org/abs/2) · cs.DC · submitted 2026-12-05 · A One, B Two, C Three et al.

- caching, weak: a reason
- llm, strong (Decode): a reason

## Weak

### caching

#### Eviction

- [3](https://arxiv.org/abs/3) Weak paper, submitted 2026-12-05: a reason

### llm

#### Decode

- [1](https://arxiv.org/abs/1) 1. CENT\\$: \\*cost\\* \\&amp; Q\\&A, submitted 2026-12-05: a reason
";
        assert_eq!(s, expected);
    }

    #[test]
    fn render_says_when_nothing_is_new() {
        let now = DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            render(&[], "m", now, None),
            "# Papers flagged 2026-12-09\n\nNo flagged papers from `m` since the last digest.\n"
        );
    }

    #[test]
    fn write_file_creates_the_directory_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("digest/2026-12-09.md");
        write_file(&path, "x").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");

        let err = write_file(&path, "y").unwrap_err();
        assert!(format!("{err:#}").contains("exists"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "x",
            "not overwritten"
        );
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no temporary file left: {names:?}");
    }
}
