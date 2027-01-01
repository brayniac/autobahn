//! The PDF mirror: index the GCS bucket, report what is wanted, download it.
//!
//! A paper is wanted when it is not deleted and is listed (primary or
//! cross-list) in one of the mirror's categories. The mirror keeps the newest
//! version the bucket has of each wanted paper; a version it stored earlier
//! is kept when a newer one is fetched.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as Days, NaiveDate, Utc};
use md5::{Digest, Md5};
use rusqlite::{params, params_from_iter};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::sleep;
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::db::Db;
use crate::gcs::{
    self, LIST_FIELDS, LIST_PAGE_SIZE, Object, month_prefix, parse_object_name, parse_version,
};

/// Categories mirrored by default.
pub const DEFAULT_CATEGORIES: &[&str] = &[
    "cs.AI", "cs.AR", "cs.CL", "cs.CR", "cs.DB", "cs.DC", "cs.DS", "cs.LG", "cs.NI", "cs.OS",
    "cs.PF",
];

/// File that must exist in the mirror root before `fetch` writes there. If
/// the network share is not mounted, the root is an empty local directory
/// or no directory at all, without it, and `fetch` refuses instead of
/// filling the local disk. It is checked at the start of a run and before
/// each new folder is created.
pub const MARKER: &str = ".researcher-mirror";

/// A month folder listed less than this long after the month ended is
/// listed again by `index` once the listing is `relist_days` old: its papers'
/// first versions may still be arriving.
const MONTH_SETTLES: Days = Days::days(60);

/// Longest time from a version's posting to its object's creation in the
/// bucket, with margin. In the 2611 folder on 2026-12-08, revisions took at
/// most 16.6 days (median 6.1).
const REVISION_LAG: Days = Days::days(45);

/// Consecutive failed downloads after which `fetch` stops.
const MAX_CONSECUTIVE_FAILURES: usize = 20;

/// Hold an exclusive lock on `<db>.<what>-lock` for the life of the
/// returned file. `mirror index` and `mirror fetch` share the lock
/// `mirror`, so two runs on one database do not download the same papers
/// or interleave listings; `mirror extract` takes `extract`, so it can run
/// beside a mirror fetch. The metadata `fetch` takes `fetch` and `match
/// judge` takes `judge`. The lock file sits beside the database, not on
/// the share: whether NFSv3 locks work there is not known. A lock another
/// run holds is an error.
pub fn lock_runs(db_path: &Path, what: &str) -> Result<File> {
    match try_lock_runs(db_path, what)? {
        Some(file) => Ok(file),
        None => bail!(
            "another {what} run is using this database ({} is locked)",
            lock_path(db_path, what)?.display()
        ),
    }
}

/// [`lock_runs`], waiting up to `wait` for a lock another run holds: the
/// lock is tried every second, or every `wait / 10` if that is shorter, and
/// once more as `wait` ends. `match digest` waits this way, since a backfill
/// digest and the daily one can meet and each holds the lock for seconds
/// (docs/design-serve-writes.md, "Running at once"). Past `wait` it fails
/// with [`lock_runs`]'s error.
pub fn lock_runs_waiting(db_path: &Path, what: &str, wait: Duration) -> Result<File> {
    let path = lock_path(db_path, what)?;
    let file = open_lock(&path)?;
    let every = Duration::from_secs(1)
        .min(wait / 10)
        .max(Duration::from_millis(1));
    let start = std::time::Instant::now();
    loop {
        if lock_taken(file.try_lock(), &path)? {
            return Ok(file);
        }
        let Some(left) = wait.checked_sub(start.elapsed()).filter(|l| !l.is_zero()) else {
            bail!(
                "another {what} run is using this database ({} is locked; waited {} s)",
                path.display(),
                wait.as_secs()
            );
        };
        sleep(every.min(left));
    }
}

/// [`lock_runs`] with a shared lock: shared holders do not exclude each
/// other, and exclude an exclusive holder. A `match judge` with claims
/// takes `judge` this way (docs/design-serve-writes.md, "No `serve`
/// listening").
pub fn lock_runs_shared(db_path: &Path, what: &str) -> Result<File> {
    let path = lock_path(db_path, what)?;
    let file = open_lock(&path)?;
    if lock_taken(file.try_lock_shared(), &path)? {
        return Ok(file);
    }
    bail!(
        "another {what} run is using this database ({} is locked)",
        path.display()
    )
}

/// [`lock_runs`], with a lock another run holds returned as `None` instead
/// of an error. Every other failure, such as a lock file that cannot be
/// opened, is an error.
pub fn try_lock_runs(db_path: &Path, what: &str) -> Result<Option<File>> {
    let path = lock_path(db_path, what)?;
    let file = open_lock(&path)?;
    Ok(lock_taken(file.try_lock(), &path)?.then_some(file))
}

fn open_lock(path: &Path) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Whether `File::try_lock` on `path` took the lock. `false` means another
/// run holds it; any other failure is an error.
fn lock_taken(result: Result<(), TryLockError>, path: &Path) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// `<db>.<what>-lock`, with the database's path resolved.
pub fn lock_path(db_path: &Path, what: &str) -> Result<PathBuf> {
    // One lock however the database is named (a symlink, a relative path).
    let db_path = std::fs::canonicalize(db_path)
        .with_context(|| format!("resolving {}", db_path.display()))?;
    let mut path = db_path.into_os_string();
    path.push(format!(".{what}-lock"));
    Ok(PathBuf::from(path))
}

/// What a download did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Downloaded {
    /// Stored at its final name, length and MD5 checked.
    Stored,
    /// The bucket answered 404.
    Missing,
    /// The bucket has another generation of the object than was listed.
    Changed { generation: i64 },
}

/// HTTP access to the bucket, with retries on 5xx, 429 and network errors.
pub struct Bucket {
    client: reqwest::blocking::Client,
    list_url: String,
    download_url: String,
    max_retries: u32,
    retry_base: Duration,
}

impl Bucket {
    pub fn new(list_url: &str, download_url: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(900))
            .build()?;
        Ok(Self {
            client,
            list_url: list_url.to_string(),
            download_url: download_url.to_string(),
            max_retries: 5,
            retry_base: Duration::from_secs(5),
        })
    }

    /// Tries per request (at least 1); 5 by default.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries.max(1);
        self
    }

    pub fn with_retry_base(mut self, retry_base: Duration) -> Self {
        self.retry_base = retry_base;
        self
    }

    /// Send `request` until it gets a response that is not 5xx or 429.
    fn send(
        &self,
        request: impl Fn() -> reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::Response> {
        let mut last = String::new();
        for attempt in 1..=self.max_retries {
            match request().send() {
                Ok(resp)
                    if resp.status().is_server_error()
                        || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS =>
                {
                    last = format!("HTTP {} from {}", resp.status(), resp.url());
                }
                Ok(resp) => return Ok(resp),
                Err(e) => last = e.to_string(),
            }
            if attempt < self.max_retries {
                let wait = self.retry_base * attempt;
                warn!(attempt, error = %last, wait_secs = wait.as_secs(), "retrying");
                sleep(wait);
            }
        }
        bail!(
            "giving up after {} attempts; last error: {last}",
            self.max_retries
        )
    }

    /// Every object under `prefix`, following page tokens to the last page.
    pub fn list(&self, prefix: &str) -> Result<Vec<Object>> {
        let mut objects = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let resp = self.send(|| {
                let mut q = vec![
                    ("prefix", prefix.to_string()),
                    ("maxResults", LIST_PAGE_SIZE.to_string()),
                    ("fields", LIST_FIELDS.to_string()),
                ];
                if let Some(t) = &token {
                    q.push(("pageToken", t.clone()));
                }
                self.client.get(&self.list_url).query(&q)
            })?;
            let status = resp.status();
            let body = resp.text()?;
            if !status.is_success() {
                bail!("HTTP {status} listing {prefix}: {}", body.trim());
            }
            let page = gcs::parse_list(&body).with_context(|| format!("listing {prefix}"))?;
            objects.extend(page.objects);
            match page.next_page_token {
                Some(t) => token = Some(t),
                None => return Ok(objects),
            }
        }
    }

    /// Download `obj` to its place under `root` ([`relative_path`]), through
    /// that path + `.part.<pid>`. The file is renamed into place only when
    /// its length and MD5 match the listing. The process id keeps runs on
    /// different databases, which the lock does not cover, from writing one
    /// file; a crashed run can leave its `.part.<pid>` file behind.
    pub fn download(&self, obj: &Object, root: &Path) -> Result<Downloaded> {
        let url = format!("{}{}", self.download_url, obj.name);
        let dest = root.join(relative_path(&obj.name));
        let mut part = dest.as_os_str().to_owned();
        part.push(format!(".part.{}", std::process::id()));
        let part = PathBuf::from(part);
        if let Some(dir) = dest.parent()
            && !dir.is_dir()
        {
            check_marker(root)?;
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            // The folders `arxiv/pdf/<YYMM>` below the root, at most three.
            for d in dir.ancestors().take(3) {
                remove_sidecar(d);
            }
        }
        let mut last = String::new();
        for attempt in 1..=self.max_retries {
            let resp = self.send(|| self.client.get(&url))?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(Downloaded::Missing);
            }
            if !resp.status().is_success() {
                bail!("HTTP {} from {url}", resp.status());
            }
            let generation = resp
                .headers()
                .get("x-goog-generation")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<i64>().ok());
            if let Some(g) = generation
                && g != obj.generation
            {
                return Ok(Downloaded::Changed { generation: g });
            }
            match copy_checked(resp, &part, obj) {
                Ok(()) => {
                    std::fs::rename(&part, &dest)
                        .with_context(|| format!("renaming {} into place", part.display()))?;
                    remove_sidecar(&dest);
                    return Ok(Downloaded::Stored);
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&part);
                    last = format!("{e:#}");
                    if attempt < self.max_retries {
                        let wait = self.retry_base * attempt;
                        warn!(attempt, object = %obj.name, error = %last, "download failed; retrying");
                        sleep(wait);
                    }
                }
            }
        }
        bail!(
            "{}: giving up after {} attempts; last error: {last}",
            obj.name,
            self.max_retries
        )
    }
}

pub(crate) fn check_marker(root: &Path) -> Result<()> {
    if !root.join(MARKER).is_file() {
        bail!(
            "{} has no {MARKER} file. If the mirror share is mounted there, create it with \
             `touch {}`; if it is not mounted, mount it first.",
            root.display(),
            root.join(MARKER).display()
        );
    }
    Ok(())
}

/// Remove the AppleDouble file (`._<name>`) beside `path`, if there is one.
///
/// macOS sets `com.apple.provenance` on every file and folder a process
/// creates, and the attribute cannot be removed. Over NFSv3, which has no
/// extended attributes, the macOS client stores it in a 4 KB `._<name>`
/// file beside each one. Deleting that file loses only the attribute, and
/// reading the file does not bring it back.
#[cfg(target_os = "macos")]
pub(crate) fn remove_sidecar(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let mut sidecar = std::ffi::OsString::from("._");
    sidecar.push(name);
    match std::fs::remove_file(dir.join(&sidecar)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            warn!(path = %dir.join(&sidecar).display(), error = %e, "removing AppleDouble file")
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn remove_sidecar(_path: &Path) {}

/// Write `body` to `path`, checking its length and MD5 against `obj`.
fn copy_checked(mut body: impl Read, path: &Path, obj: &Object) -> Result<()> {
    let mut file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut len = 0u64;
    loop {
        let n = body.read(&mut buf).context("reading the response body")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .with_context(|| format!("writing {}", path.display()))?;
        len += n as u64;
    }
    if len != obj.size {
        bail!("got {len} bytes, listing says {}", obj.size);
    }
    if let Some(want) = obj.md5 {
        let got: [u8; 16] = hasher.finalize().into();
        if got != want {
            bail!("MD5 does not match the listing");
        }
    }
    file.sync_all()
        .with_context(|| format!("syncing {}", path.display()))?;
    Ok(())
}

/// A wanted paper and the newest version the bucket has of it.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub paper_id: String,
    /// Newest version in the metadata, e.g. 3 for `v3`. None if the metadata
    /// has no version.
    pub latest_version: Option<u32>,
    pub submitted: Option<String>,
    /// When the newest version in the metadata was posted.
    pub latest_posted: Option<DateTime<Utc>>,
    /// The newest listed object of the paper.
    pub object: Option<Object>,
    /// Whether the mirror holds that object.
    pub fetched: bool,
}

fn wanted(db: &Db, categories: &[String]) -> Result<Vec<Wanted>> {
    if categories.is_empty() {
        bail!("no mirror categories");
    }
    let marks = vec!["?"; categories.len()].join(", ");
    let sql = format!(
        "WITH w AS (
             SELECT DISTINCT p.id, p.latest_version, p.submitted, p.latest_posted
             FROM papers p JOIN paper_categories c ON c.paper_id = p.id
             WHERE p.deleted = 0 AND c.category IN ({marks})),
         g AS (SELECT paper_id, max(version) AS v FROM gcs_objects GROUP BY paper_id)
         SELECT w.id, w.latest_version, w.submitted,
                o.name, o.size, o.md5, o.generation, f.paper_id IS NOT NULL,
                w.latest_posted
         FROM w
         LEFT JOIN g ON g.paper_id = w.id
         LEFT JOIN gcs_objects o ON o.paper_id = g.paper_id AND o.version = g.v
         LEFT JOIN pdfs f ON f.paper_id = o.paper_id AND f.version = o.version
                         AND f.generation = o.generation
         ORDER BY w.submitted DESC, w.id"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(categories), |r| {
        let name: Option<String> = r.get(3)?;
        let md5: Option<Vec<u8>> = r.get(5)?;
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            name.map(|name| -> rusqlite::Result<Object> {
                Ok(Object {
                    name,
                    size: r.get::<_, i64>(4)? as u64,
                    md5: md5.and_then(|m| m.try_into().ok()),
                    generation: r.get(6)?,
                })
            }),
            r.get::<_, bool>(7)?,
            r.get::<_, Option<String>>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (paper_id, latest, submitted, object, fetched, posted) = row?;
        out.push(Wanted {
            latest_posted: posted
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc)),
            latest_version: latest.as_deref().and_then(|v| parse_version(v).ok()),
            paper_id,
            submitted,
            object: object.transpose()?,
            fetched,
        });
    }
    Ok(out)
}

fn listed_prefixes(db: &Db) -> Result<HashMap<String, DateTime<Utc>>> {
    let mut stmt = db
        .conn
        .prepare("SELECT prefix, listed_at FROM gcs_prefixes")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.map(|r| {
        let (p, t) = r?;
        Ok((p, DateTime::parse_from_rfc3339(&t)?.with_timezone(&Utc)))
    })
    .collect()
}

/// The bucket folder prefix of one paper's versions, `<folder><stem>v`.
pub(crate) fn paper_prefix(paper_id: &str) -> Option<String> {
    gcs::object_name(paper_id, 1).and_then(|n| n.strip_suffix("1.pdf").map(str::to_string))
}

/// The smallest string greater than every string starting with `prefix`
/// (its last character, ASCII in every prefix used here, plus one).
fn prefix_end(prefix: &str) -> String {
    let mut bytes = prefix.as_bytes().to_vec();
    if let Some(last) = bytes.last_mut() {
        *last += 1;
    }
    String::from_utf8(bytes).expect("ASCII prefix")
}

/// Store a complete listing of `prefix`: upsert its objects and delete the
/// stored objects under `prefix` that the listing no longer has. Objects
/// that are not paper PDFs are counted and left out.
pub(crate) fn store_listing(
    db: &mut Db,
    prefix: &str,
    objects: &[Object],
    now: DateTime<Utc>,
) -> Result<usize> {
    let now = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut other = 0;
    {
        let mut put = tx.prepare_cached(
            "INSERT INTO gcs_objects (paper_id, version, name, size, md5, generation, listed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (paper_id, version) DO UPDATE SET name = excluded.name,
                 size = excluded.size, md5 = excluded.md5, generation = excluded.generation,
                 listed_at = excluded.listed_at",
        )?;
        for o in objects {
            let Some((paper_id, version)) = parse_object_name(&o.name) else {
                other += 1;
                continue;
            };
            put.execute(params![
                paper_id,
                version,
                o.name,
                o.size as i64,
                o.md5.map(|m| m.to_vec()),
                o.generation,
                now
            ])?;
        }
        tx.execute(
            "CREATE TEMP TABLE IF NOT EXISTS listing (name TEXT PRIMARY KEY)",
            [],
        )?;
        tx.execute("DELETE FROM temp.listing", [])?;
        let mut keep = tx.prepare_cached("INSERT OR IGNORE INTO temp.listing VALUES (?1)")?;
        for o in objects {
            keep.execute(params![o.name])?;
        }
        tx.execute(
            "DELETE FROM gcs_objects WHERE name >= ?1 AND name < ?2
                 AND name NOT IN (SELECT name FROM temp.listing)",
            params![prefix, prefix_end(prefix)],
        )?;
        tx.execute(
            "INSERT INTO gcs_prefixes (prefix, objects, listed_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (prefix) DO UPDATE SET objects = excluded.objects,
                 listed_at = excluded.listed_at",
            params![prefix, objects.len() as i64, now],
        )?;
    }
    tx.commit()?;
    Ok(other)
}

/// The day after the last day of the month a bucket folder is named for
/// (`arxiv/arxiv/pdf/2611/` gives 2026-12-01).
fn month_end(prefix: &str) -> Option<NaiveDate> {
    let yymm = prefix.trim_end_matches('/').rsplit('/').next()?;
    if yymm.len() != 4 {
        return None;
    }
    let yy: i32 = yymm[..2].parse().ok()?;
    let mm: u32 = yymm[2..].parse().ok()?;
    // arXiv began in 1991; old-style ids run 9108 to 0703.
    let year = if yy >= 91 { 1900 + yy } else { 2000 + yy };
    NaiveDate::from_ymd_opt(year, mm, 1)?;
    if mm == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, mm + 1, 1)
    }
}

#[derive(Debug, Clone)]
pub struct IndexPlan {
    pub categories: Vec<String>,
    /// A prefix listed less than this many days ago is not listed again.
    pub relist_days: i64,
    /// List every month folder of a wanted paper again, however recent.
    pub all: bool,
}

#[derive(Debug, Default)]
pub struct IndexReport {
    pub months_listed: usize,
    pub papers_listed: usize,
    pub objects: usize,
    /// Objects under a listed prefix that are not paper PDFs.
    pub other_objects: usize,
    pub failed: usize,
}

/// Bring `gcs_objects` up to date for the wanted papers.
///
/// First, each month folder holding a wanted paper is listed whole if it
/// has never been listed, if `all` is set, or if its last listing is at
/// least `relist_days` old and was made less than [`MONTH_SETTLES`] after
/// the month ended. Then a wanted paper in a settled month whose metadata
/// names a newer version than any listed object has its own versions
/// listed, if that version was posted after the later of the month's last
/// listing and the paper's own last listing, less [`REVISION_LAG`] (the
/// bucket may not have had it then), and the paper's versions were not
/// listed in the last `relist_days`. A version the bucket never receives is
/// looked for until a listing made [`REVISION_LAG`] after its posting. A
/// paper in a month that is not settled waits for the month's next listing.
pub fn run_index(db: &mut Db, bucket: &Bucket, plan: &IndexPlan) -> Result<IndexReport> {
    let mut report = IndexReport::default();
    let papers = wanted(db, &plan.categories)?;
    let initial_wanted = papers.len() as i64;
    let initial_fetched = papers.iter().filter(|w| w.fetched).count() as i64;
    let run_id = crate::runs::start(
        db,
        "mirror",
        Some(initial_fetched),
        Some(initial_wanted),
        None,
        Utc::now(),
    )?;
    let res: Result<(i64, i64)> = (|| {
        let listed = listed_prefixes(db)?;
        let now = Utc::now();
        let stale = |prefix: &str| -> bool {
            listed
                .get(prefix)
                .is_none_or(|t| now - *t >= Days::days(plan.relist_days))
        };

        let months: BTreeSet<String> = papers
            .iter()
            .filter_map(|w| month_prefix(&w.paper_id))
            .collect();
        let due: Vec<&String> = months
            .iter()
            .filter(|m| {
                let Some(last) = listed.get(*m) else {
                    return true;
                };
                if plan.all {
                    return true;
                }
                let settled =
                    month_end(m).is_some_and(|end| last.date_naive() >= end + MONTH_SETTLES);
                !settled && stale(m)
            })
            .collect();
        info!(
            months = months.len(),
            due = due.len(),
            wanted = papers.len(),
            "listing month folders"
        );
        for prefix in due {
            match bucket.list(prefix) {
                Ok(objects) => {
                    let other = store_listing(db, prefix, &objects, Utc::now())?;
                    info!(prefix = %prefix, objects = objects.len(), "listed");
                    report.months_listed += 1;
                    report.objects += objects.len();
                    report.other_objects += other;
                    crate::runs::update_progress(db, run_id, None, None, Utc::now())?;
                }
                Err(e) => {
                    warn!(prefix = %prefix, error = %format!("{e:#}"), "listing failed");
                    report.failed += 1;
                }
            }
        }

        // Revisions not yet seen in a listing. Re-read: the month pass changed
        // gcs_objects and gcs_prefixes.
        let papers = wanted(db, &plan.categories)?;
        let listed = listed_prefixes(db)?;
        let stale = |prefix: &str| -> bool {
            listed
                .get(prefix)
                .is_none_or(|t| now - *t >= Days::days(plan.relist_days))
        };
        for w in &papers {
            let Some(month) = month_prefix(&w.paper_id) else {
                continue;
            };
            let Some(month_listed) = listed.get(&month) else {
                continue;
            };
            let settled = month_end(&month)
                .is_some_and(|end| month_listed.date_naive() >= end + MONTH_SETTLES);
            if !settled {
                continue;
            }
            // `<folder><stem>v`: every version of this paper and nothing else.
            let Some(prefix) = paper_prefix(&w.paper_id) else {
                continue;
            };
            let last = listed
                .get(&prefix)
                .map_or(*month_listed, |t| (*t).max(*month_listed));
            if w.latest_posted
                .is_none_or(|posted| posted < last - REVISION_LAG)
            {
                continue;
            }
            let Some(latest) = w.latest_version else {
                continue;
            };
            let have = w
                .object
                .as_ref()
                .and_then(|o| parse_object_name(&o.name))
                .map_or(0, |(_, v)| v);
            if have >= latest {
                continue;
            }
            if !stale(&prefix) {
                continue;
            }
            match bucket.list(&prefix) {
                Ok(objects) => {
                    debug!(prefix = %prefix, objects = objects.len(), "listed paper");
                    let other = store_listing(db, &prefix, &objects, Utc::now())?;
                    report.papers_listed += 1;
                    report.objects += objects.len();
                    report.other_objects += other;
                }
                Err(e) => {
                    warn!(prefix = %prefix, error = %format!("{e:#}"), "listing failed");
                    report.failed += 1;
                }
            }
        }
        let final_wanted = papers.len() as i64;
        let final_fetched = papers.iter().filter(|w| w.fetched).count() as i64;
        Ok((final_fetched, final_wanted))
    })();
    match res {
        Ok((final_fetched, final_wanted)) => {
            let status = if report.failed > 0 { "failed" } else { "ok" };
            crate::runs::finish(
                db,
                run_id,
                Some(final_fetched),
                Some(final_wanted),
                status,
                Utc::now(),
            )?;
            Ok(report)
        }
        Err(e) => {
            let _ = crate::runs::finish(db, run_id, None, None, "failed", Utc::now());
            Err(e)
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub wanted: usize,
    /// Wanted papers with a listed object.
    pub in_bucket: usize,
    /// Size of the newest listed object of each of those.
    pub bucket_bytes: u64,
    /// Wanted papers whose month folder has been listed, with no object.
    pub not_in_bucket: usize,
    /// Wanted papers whose month folder has not been listed.
    pub not_listed: usize,
    /// Wanted papers whose metadata names a newer version than the newest
    /// listed object.
    pub newer_version_pending: usize,
    /// Wanted papers whose newest listed object the mirror holds.
    pub fetched: usize,
    pub fetched_bytes: u64,
}

pub fn status(db: &Db, categories: &[String]) -> Result<Status> {
    let papers = wanted(db, categories)?;
    let listed = listed_prefixes(db)?;
    let mut s = Status {
        wanted: papers.len(),
        ..Status::default()
    };
    for w in &papers {
        match &w.object {
            Some(o) => {
                s.in_bucket += 1;
                s.bucket_bytes += o.size;
                if w.fetched {
                    s.fetched += 1;
                    s.fetched_bytes += o.size;
                }
                let have = parse_object_name(&o.name).map_or(0, |(_, v)| v);
                if w.latest_version.is_some_and(|l| l > have) {
                    s.newer_version_pending += 1;
                }
            }
            None => match month_prefix(&w.paper_id) {
                Some(m) if listed.contains_key(&m) => s.not_in_bucket += 1,
                _ => s.not_listed += 1,
            },
        }
    }
    Ok(s)
}

#[derive(Debug, Clone)]
pub struct FetchPlan {
    pub root: PathBuf,
    pub categories: Vec<String>,
    pub jobs: usize,
    /// Stop after this many downloads.
    pub limit: Option<usize>,
    /// Skip objects larger than this many bytes.
    pub max_size: Option<u64>,
}

#[derive(Debug, Default)]
pub struct FetchReport {
    pub fetched: usize,
    pub bytes: u64,
    /// 404 answers, one per download: a paper retried in the second round
    /// can count twice.
    pub missing: usize,
    /// Objects the bucket had in another generation than listed; the paper
    /// was listed again and the new generation tried.
    pub changed: usize,
    pub failed: usize,
    /// Skipped for `max_size`.
    pub too_large: usize,
    /// Whether the run stopped after MAX_CONSECUTIVE_FAILURES.
    pub stopped: bool,
}

/// Where an object is stored, relative to the mirror root: its name
/// without the leading `arxiv/` (`arxiv/pdf/2611/2611.00001v1.pdf`,
/// `cs/pdf/0701/0701001v1.pdf`).
pub fn relative_path(name: &str) -> &str {
    name.strip_prefix("arxiv/").unwrap_or(name)
}

/// Download the newest listed version of every wanted paper the mirror
/// does not hold, newest submissions first, `plan.jobs` at a time.
///
/// When the bucket answers 404 or has another generation of an object,
/// the paper's versions are listed again (which drops objects the bucket
/// no longer has), and after the first round the newest listed version of
/// each such paper is tried once more. 404s and failures count towards
/// the [`MAX_CONSECUTIVE_FAILURES`] stop; a changed generation does not.
pub fn run_fetch(db: &mut Db, bucket: &Bucket, plan: &FetchPlan) -> Result<FetchReport> {
    check_marker(&plan.root)?;
    let mut report = FetchReport::default();
    let all_wanted = wanted(db, &plan.categories)?;
    let total_wanted = all_wanted.len() as i64;
    let initial_fetched = all_wanted.iter().filter(|w| w.fetched).count() as i64;
    let run_id = crate::runs::start(
        db,
        "mirror",
        Some(initial_fetched),
        Some(total_wanted),
        None,
        Utc::now(),
    )?;
    let res: Result<()> = (|| {
        let mut todo = Vec::new();
        for w in all_wanted {
            let Some(o) = w.object else { continue };
            if w.fetched {
                continue;
            }
            if plan.max_size.is_some_and(|m| o.size > m) {
                report.too_large += 1;
                continue;
            }
            todo.push((w.paper_id, o));
        }
        if let Some(limit) = plan.limit {
            todo.truncate(limit);
        }
        info!(
            papers = todo.len(),
            bytes = todo.iter().map(|(_, o)| o.size).sum::<u64>(),
            too_large = report.too_large,
            "fetching"
        );
        let relisted = fetch_round(
            db,
            bucket,
            plan,
            todo,
            &mut report,
            true,
            run_id,
            initial_fetched,
        )?;
        if report.stopped || relisted.is_empty() {
            return Ok(());
        }
        // The newest listed version of each relisted paper, if the mirror does
        // not hold it.
        let ids: HashSet<String> = relisted.into_iter().collect();
        let retry: Vec<(String, Object)> = wanted(db, &plan.categories)?
            .into_iter()
            .filter(|w| ids.contains(&w.paper_id) && !w.fetched)
            .filter_map(|w| w.object.map(|o| (w.paper_id, o)))
            .filter(|(_, o)| plan.max_size.is_none_or(|m| o.size <= m))
            .collect();
        info!(papers = retry.len(), "retrying relisted papers");
        fetch_round(
            db,
            bucket,
            plan,
            retry,
            &mut report,
            false,
            run_id,
            initial_fetched,
        )?;
        Ok(())
    })();
    let final_done = initial_fetched + report.fetched as i64;
    match res {
        Ok(()) => {
            let status = if report.stopped {
                "stopped"
            } else if report.failed > 0 {
                "failed"
            } else {
                "ok"
            };
            crate::runs::finish(
                db,
                run_id,
                Some(final_done),
                Some(total_wanted),
                status,
                Utc::now(),
            )?;
            Ok(report)
        }
        Err(e) => {
            let _ = crate::runs::finish(
                db,
                run_id,
                Some(final_done),
                Some(total_wanted),
                "failed",
                Utc::now(),
            );
            Err(e)
        }
    }
}

/// Download `todo`; return the papers listed again because an object was
/// missing or changed (only when `relist` is set).
#[allow(clippy::too_many_arguments)]
fn fetch_round(
    db: &mut Db,
    bucket: &Bucket,
    plan: &FetchPlan,
    todo: Vec<(String, Object)>,
    report: &mut FetchReport,
    relist: bool,
    run_id: i64,
    initial_fetched: i64,
) -> Result<Vec<String>> {
    let total = todo.len();
    let queue = Mutex::new(todo.into_iter());
    let stop = AtomicBool::new(false);
    // Bounded, so workers stay at most a few downloads ahead of the results
    // handled here (each 404 costs a listing), and a stop takes effect.
    let (tx, rx) = mpsc::sync_channel::<(String, Object, Result<Downloaded>)>(plan.jobs.max(1));
    let started = std::time::Instant::now();
    let mut relisted = Vec::new();
    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..plan.jobs.max(1) {
            let tx = tx.clone();
            let (queue, stop, root) = (&queue, &stop, &plan.root);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some((paper_id, obj)) = queue.lock().unwrap().next() else {
                        break;
                    };
                    let result = bucket.download(&obj, root);
                    if tx.send((paper_id, obj, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let mut consecutive = 0;
        let mut done = 0;
        for (paper_id, obj, result) in rx {
            done += 1;
            let mut failed = false;
            match result {
                Ok(Downloaded::Stored) => {
                    record_pdf(db, &paper_id, &obj, Utc::now())?;
                    report.fetched += 1;
                    report.bytes += obj.size;
                    debug!(object = %obj.name, bytes = obj.size, "stored");
                }
                Ok(outcome @ (Downloaded::Missing | Downloaded::Changed { .. })) => {
                    match outcome {
                        Downloaded::Changed { generation } => {
                            warn!(object = %obj.name, listed = obj.generation, now = generation,
                                  "object changed since it was listed");
                            report.changed += 1;
                        }
                        _ => {
                            warn!(object = %obj.name, "listed object is gone from the bucket (404)");
                            report.missing += 1;
                            failed = true;
                        }
                    }
                    if relist && let Some(prefix) = paper_prefix(&paper_id) {
                        match bucket.list(&prefix) {
                            Ok(objects) => {
                                store_listing(db, &prefix, &objects, Utc::now())?;
                                relisted.push(paper_id);
                            }
                            Err(e) => {
                                warn!(prefix = %prefix, error = %format!("{e:#}"), "listing failed")
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(object = %obj.name, error = %format!("{e:#}"), "download failed");
                    report.failed += 1;
                    failed = true;
                }
            }
            if failed {
                consecutive += 1;
                if consecutive >= MAX_CONSECUTIVE_FAILURES && !report.stopped {
                    warn!(consecutive, "stopping after consecutive failures");
                    report.stopped = true;
                    stop.store(true, Ordering::Relaxed);
                }
            } else {
                consecutive = 0;
            }
            if done % 100 == 0 {
                crate::runs::update_progress(
                    db,
                    run_id,
                    Some(initial_fetched + report.fetched as i64),
                    None,
                    Utc::now(),
                )?;
                let secs = started.elapsed().as_secs_f64().max(1e-3);
                info!(
                    done,
                    total,
                    fetched_bytes = report.bytes,
                    mb_per_s = format!("{:.1}", report.bytes as f64 / 1e6 / secs),
                    "progress"
                );
            }
        }
        Ok(())
    })?;
    Ok(relisted)
}

pub(crate) fn record_pdf(db: &Db, paper_id: &str, obj: &Object, now: DateTime<Utc>) -> Result<()> {
    let (_, version) = parse_object_name(&obj.name)
        .with_context(|| format!("{} is not a paper PDF name", obj.name))?;
    db.conn.execute(
        "INSERT INTO pdfs (paper_id, version, path, size, md5, generation, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (paper_id, version) DO UPDATE SET path = excluded.path,
             size = excluded.size, md5 = excluded.md5, generation = excluded.generation,
             fetched_at = excluded.fetched_at",
        params![
            paper_id,
            version,
            relative_path(&obj.name),
            obj.size as i64,
            obj.md5.map(|m| m.to_vec()),
            obj.generation,
            now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ],
    )?;
    Ok(())
}

/// Papers the mirror holds at least one version of.
pub fn fetched_ids(db: &Db) -> Result<HashSet<String>> {
    let mut stmt = db.conn.prepare("SELECT paper_id FROM pdfs")?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A response the fake bucket gives: status, extra headers, body.
    type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);

    /// A fake bucket. A listing is routed by (prefix, pageToken), a download
    /// by object name. Returns the base URL and the request targets seen.
    fn serve(
        lists: HashMap<(String, Option<String>), String>,
        objects: HashMap<String, Reply>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                seen2.lock().unwrap().push(target.clone());
                let url = reqwest::Url::parse(&format!("http://x{target}")).unwrap();
                let (status, headers, body): Reply = if url.path() == "/o" {
                    let q: HashMap<_, _> = url.query_pairs().into_owned().collect();
                    let key = (q["prefix"].clone(), q.get("pageToken").cloned());
                    match lists.get(&key) {
                        Some(b) => (200, vec![], b.clone().into_bytes()),
                        None => (200, vec![], b"{}".to_vec()),
                    }
                } else {
                    let name = url.path().trim_start_matches("/d/");
                    objects.get(name).cloned().unwrap_or((
                        404,
                        vec![],
                        b"<Error>NoSuchKey</Error>".to_vec(),
                    ))
                };
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn bucket(base: &str) -> Bucket {
        Bucket::new(&format!("{base}/o"), &format!("{base}/d/"))
            .unwrap()
            .with_retry_base(Duration::from_millis(1))
    }

    fn md5_b64(body: &[u8]) -> String {
        use base64::Engine;
        let d: [u8; 16] = Md5::digest(body).into();
        base64::engine::general_purpose::STANDARD.encode(d)
    }

    fn item(name: &str, body: &[u8], generation: i64) -> String {
        format!(
            r#"{{"name":"{name}","size":"{}","md5Hash":"{}","generation":"{generation}"}}"#,
            body.len(),
            md5_b64(body)
        )
    }

    fn page(items: &[String], token: Option<&str>) -> String {
        let token = token.map_or(String::new(), |t| format!(r#","nextPageToken":"{t}""#));
        format!(r#"{{"items":[{}]{token}}}"#, items.join(","))
    }

    /// Papers: A 2611.00001 v1 and B 2611.00002 v2 in cs.DC, C cs/0701001
    /// v1 in cs.OS, D 2611.00003 v1 in math.CO only (not wanted).
    fn seeded_db() -> Db {
        let db = Db::open_in_memory().unwrap();
        for (id, v, cat, sub) in [
            ("2611.00001", "v1", "cs.DC", "2026-11-01T00:00:00Z"),
            ("2611.00002", "v2", "cs.DC", "2026-11-02T00:00:00Z"),
            ("cs/0701001", "v1", "cs.OS", "2007-01-01T00:00:00Z"),
            ("2611.00003", "v1", "math.CO", "2026-11-03T00:00:00Z"),
        ] {
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, latest_version, harvested_at)
                     VALUES (?1, '2026-12-01', ?2, ?3, '2026-12-01T00:00:00Z')",
                    params![id, sub, v],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO paper_categories VALUES (?1, ?2, 1)",
                    params![id, cat],
                )
                .unwrap();
        }
        db
    }

    const A: &[u8] = b"%PDF A";
    const B1: &[u8] = b"%PDF B version 1";
    const C: &[u8] = b"%PDF C old style";
    const D: &[u8] = b"%PDF D";

    /// Listings for the seeded papers. The 2611 folder comes in two pages
    /// and holds one object that is not a paper PDF; B's v2 is not in the
    /// bucket yet.
    fn listings() -> HashMap<(String, Option<String>), String> {
        let mut l = HashMap::new();
        let m = "arxiv/arxiv/pdf/2611/".to_string();
        l.insert(
            (m.clone(), None),
            page(
                &[
                    item("arxiv/arxiv/pdf/2611/2611.00001v1.pdf", A, 11),
                    item("arxiv/arxiv/pdf/2611/2611.00002v1.pdf", B1, 21),
                ],
                Some("t1"),
            ),
        );
        l.insert(
            (m, Some("t1".into())),
            page(
                &[
                    item("arxiv/arxiv/pdf/2611/2611.00003v1.pdf", D, 31),
                    item("arxiv/arxiv/pdf/2611/index.txt", b"x", 41),
                ],
                None,
            ),
        );
        l.insert(
            ("arxiv/cs/pdf/0701/".into(), None),
            page(&[item("arxiv/cs/pdf/0701/0701001v1.pdf", C, 51)], None),
        );
        l.insert(
            ("arxiv/arxiv/pdf/2611/2611.00002v".into(), None),
            page(
                &[item("arxiv/arxiv/pdf/2611/2611.00002v1.pdf", B1, 21)],
                None,
            ),
        );
        l
    }

    fn cats() -> Vec<String> {
        vec!["cs.DC".into(), "cs.OS".into()]
    }

    fn index_plan(all: bool) -> IndexPlan {
        IndexPlan {
            categories: cats(),
            relist_days: 6,
            all,
        }
    }

    #[test]
    fn index_lists_wanted_months() {
        let mut db = seeded_db();
        // B's v2 was posted yesterday.
        db.conn
            .execute(
                "UPDATE papers SET latest_posted = ?1 WHERE id = '2611.00002'",
                params![(Utc::now() - Days::days(1)).to_rfc3339()],
            )
            .unwrap();
        let (base, seen) = serve(listings(), HashMap::new());
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!(r.months_listed, 2);
        // B's metadata says v2 and the listing has only v1, but 2611 is not
        // settled, so B waits for the month's next listing.
        assert_eq!(r.papers_listed, 0);
        assert_eq!(r.other_objects, 1);
        assert_eq!(r.failed, 0);
        // Two pages of 2611, one of 0701.
        assert_eq!(seen.lock().unwrap().len(), 3);

        let s = status(&db, &cats()).unwrap();
        assert_eq!(
            s,
            Status {
                wanted: 3,
                in_bucket: 3,
                bucket_bytes: (A.len() + B1.len() + C.len()) as u64,
                not_in_bucket: 0,
                not_listed: 0,
                newer_version_pending: 1,
                fetched: 0,
                fetched_bytes: 0,
            }
        );

        // Just listed: a second run lists nothing.
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!((r.months_listed, r.papers_listed), (0, 0));
        assert_eq!(seen.lock().unwrap().len(), 3);

        // --all lists the months again.
        let r = run_index(&mut db, &bucket(&base), &index_plan(true)).unwrap();
        assert_eq!((r.months_listed, r.papers_listed), (2, 0));
    }

    #[test]
    fn index_lists_recent_revisions_in_settled_months() {
        let mut db = seeded_db();
        // C was revised 30 days ago (longer than the bucket's measured lag
        // of 16.6 days); E, in the same month, in 2010.
        db.conn
            .execute(
                "UPDATE papers SET latest_version = 'v2', latest_posted = ?1 WHERE id = 'cs/0701001'",
                params![(Utc::now() - Days::days(30)).to_rfc3339()],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO papers (id, datestamp, submitted, latest_version, latest_posted, harvested_at)
                 VALUES ('cs/0701002', '2010-01-01', '2007-01-02T00:00:00Z', 'v2',
                         '2010-01-01T00:00:00Z', 'x')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO paper_categories VALUES ('cs/0701002', 'cs.OS', 1)",
                [],
            )
            .unwrap();
        let (base, seen) = serve(listings(), HashMap::new());
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        // 0701 is settled once listed now; C's v2 is recent, E's is not.
        assert_eq!((r.months_listed, r.papers_listed), (2, 1));
        let targets = seen.lock().unwrap().clone();
        assert!(
            targets.iter().any(|t| t.contains("0701001v")),
            "{targets:?}"
        );
        assert!(
            !targets.iter().any(|t| t.contains("0701002v")),
            "{targets:?}"
        );
        // Listed just now: not again on the next run.
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!(r.papers_listed, 0);

        // C's listing is stale again but was made 16 days after its v2 was
        // posted (less than 45): C is looked for again.
        let set_listed = |db: &Db, days_ago: i64| {
            db.conn
                .execute(
                    "UPDATE gcs_prefixes SET listed_at = ?1 WHERE prefix = 'arxiv/cs/pdf/0701/0701001v'",
                    params![(Utc::now() - Days::days(days_ago)).to_rfc3339()],
                )
                .unwrap();
        };
        set_listed(&db, 14);
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!(r.papers_listed, 1);
        // A listing made 46 days after the posting still lacked v2: the
        // bucket is taken never to have received it, and C is not listed
        // again.
        db.conn
            .execute(
                "UPDATE papers SET latest_posted = ?1 WHERE id = 'cs/0701001'",
                params![(Utc::now() - Days::days(60)).to_rfc3339()],
            )
            .unwrap();
        set_listed(&db, 14);
        db.conn
            .execute(
                "UPDATE gcs_prefixes SET listed_at = ?1 WHERE prefix = 'arxiv/cs/pdf/0701/'",
                params![(Utc::now() - Days::days(100)).to_rfc3339()],
            )
            .unwrap();
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!(r.papers_listed, 0);
    }

    #[test]
    fn index_relists_only_unsettled_stale_months() {
        let mut db = seeded_db();
        let (base, seen) = serve(listings(), HashMap::new());
        run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        // Age every listing by 7 days: 2611 is not settled (listed within 60
        // days of its end), 0701 is.
        db.conn
            .execute(
                "UPDATE gcs_prefixes SET listed_at = ?1",
                params![(Utc::now() - Days::days(7)).to_rfc3339()],
            )
            .unwrap();
        // Mark 0701's listing as made long after the month ended.
        db.conn
            .execute(
                "UPDATE gcs_prefixes SET listed_at = '2008-01-01T00:00:00Z'
                 WHERE prefix = 'arxiv/cs/pdf/0701/'",
                [],
            )
            .unwrap();
        let before = seen.lock().unwrap().len();
        let r = run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        assert_eq!(r.months_listed, 1, "only 2611");
        assert_eq!(r.papers_listed, 0, "B waits for 2611's listing");
        let after: Vec<String> = seen.lock().unwrap()[before..].to_vec();
        assert!(after.iter().all(|t| !t.contains("0701")), "{after:?}");
    }

    fn marked_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MARKER), b"").unwrap();
        dir
    }

    fn fetch_plan(root: &Path) -> FetchPlan {
        FetchPlan {
            root: root.to_path_buf(),
            categories: cats(),
            jobs: 2,
            limit: None,
            max_size: None,
        }
    }

    fn ok(body: &[u8], generation: i64) -> Reply {
        (
            200,
            vec![("x-goog-generation", generation.to_string())],
            body.to_vec(),
        )
    }

    #[test]
    fn fetch_refuses_a_root_without_the_marker() {
        let mut db = seeded_db();
        let (base, seen) = serve(listings(), HashMap::new());
        let dir = tempfile::tempdir().unwrap();
        let e = run_fetch(&mut db, &bucket(&base), &fetch_plan(dir.path())).unwrap_err();
        assert!(e.to_string().contains(MARKER), "{e}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn fetch_stores_verified_files_and_skips_bad_ones() {
        let mut db = seeded_db();
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        // B: the body does not match the listed MD5 (same length).
        objects.insert(
            "arxiv/arxiv/pdf/2611/2611.00002v1.pdf".into(),
            ok(b"%PDF B version X", 21),
        );
        // C: gone from the bucket (no route, so 404).
        let (base, _) = serve(listings(), objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        let r = run_fetch(&mut db, &b, &fetch_plan(root.path())).unwrap();
        assert_eq!((r.fetched, r.failed, r.missing), (1, 1, 1));
        assert_eq!(r.bytes, A.len() as u64);

        let a = root.path().join("arxiv/pdf/2611/2611.00001v1.pdf");
        assert_eq!(std::fs::read(&a).unwrap(), A);
        let b_path = root.path().join("arxiv/pdf/2611/2611.00002v1.pdf");
        assert!(!b_path.exists());
        let mut part = b_path.into_os_string();
        part.push(format!(".part.{}", std::process::id()));
        assert!(
            !Path::new(&part).exists(),
            "a failed download leaves no .part"
        );
        assert_eq!(
            fetched_ids(&db).unwrap(),
            HashSet::from(["2611.00001".to_string()])
        );
        let s = status(&db, &cats()).unwrap();
        assert_eq!((s.fetched, s.fetched_bytes), (1, A.len() as u64));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fetch_removes_appledouble_files() {
        let mut db = seeded_db();
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        let (base, _) = serve(listings(), objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        // A sidecar the NFS client left beside the top folder `fetch` creates.
        std::fs::write(root.path().join("._arxiv"), b"x").unwrap();
        let mut plan = fetch_plan(root.path());
        plan.limit = Some(3);
        run_fetch(&mut db, &b, &plan).unwrap();
        assert!(
            root.path()
                .join("arxiv/pdf/2611/2611.00001v1.pdf")
                .is_file()
        );
        assert!(
            !root.path().join("._arxiv").exists(),
            "folder sidecar removed"
        );

        // A sidecar beside a PDF goes when the PDF is renamed into place.
        let sidecar = root.path().join("arxiv/pdf/2611/._2611.00001v1.pdf");
        std::fs::write(&sidecar, b"x").unwrap();
        db.conn.execute("DELETE FROM pdfs", []).unwrap();
        run_fetch(&mut db, &b, &plan).unwrap();
        assert!(!sidecar.exists(), "file sidecar removed");
    }

    #[test]
    fn fetch_skips_what_it_holds_and_what_is_too_large() {
        let mut db = seeded_db();
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        objects.insert("arxiv/arxiv/pdf/2611/2611.00002v1.pdf".into(), ok(B1, 21));
        objects.insert("arxiv/cs/pdf/0701/0701001v1.pdf".into(), ok(C, 51));
        let (base, seen) = serve(listings(), objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        // A is 6 bytes, B1 and C 16: a 10-byte limit fetches only A.
        let mut plan = fetch_plan(root.path());
        plan.max_size = Some(10);
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert_eq!((r.fetched, r.too_large), (1, 2));
        plan.max_size = None;
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert_eq!((r.fetched, r.failed), (2, 0));
        assert!(root.path().join("cs/pdf/0701/0701001v1.pdf").is_file());
        let n = seen.lock().unwrap().len();
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert_eq!(r.fetched, 0);
        assert_eq!(seen.lock().unwrap().len(), n, "nothing left to request");
    }

    #[test]
    fn fetch_checks_length_when_the_listing_has_no_md5() {
        let mut db = seeded_db();
        let mut lists = HashMap::new();
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".to_string(), None),
            page(
                &[format!(
                    r#"{{"name":"arxiv/arxiv/pdf/2611/2611.00001v1.pdf","size":"{}","generation":"11"}}"#,
                    A.len() + 1
                )],
                None,
            ),
        );
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        let (base, _) = serve(lists, objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        let r = run_fetch(&mut db, &b, &fetch_plan(root.path())).unwrap();
        assert_eq!((r.fetched, r.failed), (0, 1));
        assert!(!root.path().join("arxiv/pdf/2611/2611.00001v1.pdf").exists());
    }

    #[test]
    fn fetch_relists_an_object_replaced_since_listing() {
        let mut db = seeded_db();
        let mut lists = listings();
        // A's object was replaced (generation 11 -> 99) after the month was
        // listed; listing A's versions again shows the new generation.
        lists.insert(
            ("arxiv/arxiv/pdf/2611/2611.00001v".into(), None),
            page(
                &[item("arxiv/arxiv/pdf/2611/2611.00001v1.pdf", A, 99)],
                None,
            ),
        );
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 99));
        objects.insert("arxiv/arxiv/pdf/2611/2611.00002v1.pdf".into(), ok(B1, 21));
        objects.insert("arxiv/cs/pdf/0701/0701001v1.pdf".into(), ok(C, 51));
        let (base, _) = serve(listings(), HashMap::new());
        // Index against the old listing, fetch against the changed bucket.
        run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        let (base, _) = serve(lists, objects);
        let root = marked_root();
        let r = run_fetch(&mut db, &bucket(&base), &fetch_plan(root.path())).unwrap();
        assert_eq!((r.fetched, r.changed, r.failed), (3, 1, 0));
        let generation: i64 = db
            .conn
            .query_row(
                "SELECT generation FROM pdfs WHERE paper_id = '2611.00001'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(generation, 99);
    }

    #[test]
    fn fetch_falls_back_when_the_newest_version_is_gone() {
        let mut db = seeded_db();
        let b2: &[u8] = b"%PDF B version 2";
        let mut lists = listings();
        // The month listing has B v1 and v2; v2 is then deleted from the bucket.
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".into(), None),
            page(
                &[
                    item("arxiv/arxiv/pdf/2611/2611.00001v1.pdf", A, 11),
                    item("arxiv/arxiv/pdf/2611/2611.00002v1.pdf", B1, 21),
                    item("arxiv/arxiv/pdf/2611/2611.00002v2.pdf", b2, 22),
                ],
                None,
            ),
        );
        let (base, _) = serve(lists, HashMap::new());
        run_index(&mut db, &bucket(&base), &index_plan(false)).unwrap();
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        objects.insert("arxiv/arxiv/pdf/2611/2611.00002v1.pdf".into(), ok(B1, 21));
        objects.insert("arxiv/cs/pdf/0701/0701001v1.pdf".into(), ok(C, 51));
        // listings() lists B's versions as v1 only.
        let (base, _) = serve(listings(), objects);
        let root = marked_root();
        let r = run_fetch(&mut db, &bucket(&base), &fetch_plan(root.path())).unwrap();
        assert_eq!((r.fetched, r.missing, r.failed), (3, 1, 0));
        assert!(
            root.path()
                .join("arxiv/pdf/2611/2611.00002v1.pdf")
                .is_file()
        );
        let v2: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM gcs_objects WHERE name LIKE '%2611.00002v2.pdf'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v2, 0, "the relisting dropped the deleted object");
        // The month's other objects are untouched by the paper's relisting.
        let month: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM gcs_objects WHERE name LIKE 'arxiv/arxiv/pdf/2611/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(month, 2);
    }

    #[test]
    fn a_listing_drops_objects_the_bucket_no_longer_has() {
        let mut db = seeded_db();
        let o = |name: &str| Object {
            name: name.to_string(),
            size: 1,
            md5: None,
            generation: 1,
        };
        let m = "arxiv/arxiv/pdf/2611/";
        store_listing(
            &mut db,
            m,
            &[
                o("arxiv/arxiv/pdf/2611/2611.00001v1.pdf"),
                o("arxiv/arxiv/pdf/2611/2611.00002v1.pdf"),
            ],
            Utc::now(),
        )
        .unwrap();
        store_listing(
            &mut db,
            "arxiv/arxiv/pdf/2612/",
            &[o("arxiv/arxiv/pdf/2612/2612.00001v1.pdf")],
            Utc::now(),
        )
        .unwrap();
        store_listing(
            &mut db,
            m,
            &[o("arxiv/arxiv/pdf/2611/2611.00002v1.pdf")],
            Utc::now(),
        )
        .unwrap();
        let mut stmt = db
            .conn
            .prepare("SELECT name FROM gcs_objects ORDER BY name")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            names,
            [
                "arxiv/arxiv/pdf/2611/2611.00002v1.pdf",
                "arxiv/arxiv/pdf/2612/2612.00001v1.pdf"
            ]
        );
        assert_eq!(prefix_end("arxiv/arxiv/pdf/2611/"), "arxiv/arxiv/pdf/26110");
        assert_eq!(
            prefix_end("arxiv/arxiv/pdf/2611/2611.00002v"),
            "arxiv/arxiv/pdf/2611/2611.00002w"
        );
    }

    #[test]
    fn one_mirror_run_per_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("r.db");
        std::fs::write(&db, b"").unwrap();
        let first = lock_runs(&db, "mirror").unwrap();
        let e = lock_runs(&db, "mirror").unwrap_err();
        let lock = std::fs::canonicalize(&db).unwrap();
        assert_eq!(
            e.to_string(),
            format!(
                "another mirror run is using this database ({}.mirror-lock is locked)",
                lock.display()
            )
        );
        assert!(try_lock_runs(&db, "mirror").unwrap().is_none());
        // Another lock name is independent.
        let _extract = lock_runs(&db, "extract").unwrap();
        let e = lock_runs(&db, "extract").unwrap_err();
        assert!(e.to_string().starts_with("another extract run"), "{e}");
        // The same database through a symlink takes the same lock.
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&db, &link).unwrap();
        assert!(lock_runs(&link, "mirror").is_err());
        drop(first);
        // Released on drop. Retried briefly: a child process another test
        // is starting holds a copy of every open file until its exec, and
        // with it the lock.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while lock_runs(&link, "mirror").is_err() {
            assert!(std::time::Instant::now() < deadline, "lock not released");
            sleep(Duration::from_millis(10));
        }
    }

    /// A digest waits for another digest run's lock: it gets the lock once
    /// the other drops it, and fails with the usual error once the wait has
    /// passed. Red with `lock_runs_waiting` not waiting (the first thread
    /// fails at once) or stopping before the wait ends.
    #[test]
    fn a_digest_waits_for_the_digest_lock() {
        use std::time::Instant;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("r.db");
        std::fs::write(&db, b"").unwrap();
        let first = lock_runs(&db, "digest").unwrap();
        let waiter = {
            let db = db.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                let lock = lock_runs_waiting(&db, "digest", Duration::from_secs(10));
                (lock.map(drop), t.elapsed())
            })
        };
        sleep(Duration::from_millis(500));
        drop(first);
        let (got, waited) = waiter.join().unwrap();
        got.unwrap();
        assert!(waited >= Duration::from_millis(450), "{waited:?}");

        // Retried briefly, as in the test above.
        let _held = lock_runs_waiting(&db, "digest", Duration::from_secs(10)).unwrap();
        let wait = Duration::from_millis(1500);
        let t = Instant::now();
        let e = lock_runs_waiting(&db, "digest", wait).unwrap_err();
        let took = t.elapsed();
        assert!(took >= wait, "gave up after {took:?}");
        assert!(took < wait + Duration::from_secs(2), "{took:?}");
        assert!(
            e.to_string()
                .starts_with("another digest run is using this database"),
            "{e}"
        );
    }

    #[test]
    fn shared_judge_locks_exclude_only_an_exclusive_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("r.db");
        std::fs::write(&db, b"").unwrap();
        let a = lock_runs_shared(&db, "judge").unwrap();
        let b = lock_runs_shared(&db, "judge").unwrap();
        let e = lock_runs(&db, "judge").unwrap_err();
        assert!(e.to_string().starts_with("another judge run"), "{e}");
        drop((a, b));
        // Retried briefly, as in `one_mirror_run_per_database`.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let _exclusive = loop {
            match lock_runs(&db, "judge") {
                Ok(f) => break f,
                Err(e) => assert!(std::time::Instant::now() < deadline, "{e}"),
            }
            sleep(Duration::from_millis(10));
        };
        let e = lock_runs_shared(&db, "judge").unwrap_err();
        assert!(
            e.to_string()
                .starts_with("another judge run is using this database"),
            "{e}"
        );
    }

    #[test]
    fn a_lock_file_that_cannot_be_opened_is_not_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("r.db");
        std::fs::write(&db, b"").unwrap();
        std::fs::create_dir(lock_path(&db, "post").unwrap()).unwrap();
        let e = try_lock_runs(&db, "post").unwrap_err();
        assert!(e.to_string().starts_with("opening "), "{e}");
    }

    #[test]
    fn a_lock_error_is_not_a_held_lock() {
        let failed = Err(TryLockError::Error(std::io::Error::other("x")));
        let e = lock_taken(failed, Path::new("r.db.post-lock")).unwrap_err();
        assert_eq!(format!("{e:#}"), "locking r.db.post-lock: x");
    }

    #[test]
    fn download_checks_the_marker_before_creating_a_folder() {
        let mut objects = HashMap::new();
        objects.insert("arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(), ok(A, 11));
        let (base, seen) = serve(HashMap::new(), objects);
        // The share went away mid-run: the root has no marker.
        let root = tempfile::tempdir().unwrap();
        let obj = Object {
            name: "arxiv/arxiv/pdf/2611/2611.00001v1.pdf".into(),
            size: A.len() as u64,
            md5: None,
            generation: 11,
        };
        let e = bucket(&base).download(&obj, root.path()).unwrap_err();
        assert!(e.to_string().contains(MARKER), "{e}");
        assert!(!root.path().join("arxiv").exists());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn changed_objects_do_not_stop_the_run() {
        let mut db = seeded_db();
        for i in 10..40 {
            let id = format!("2611.000{i}");
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, latest_version, harvested_at)
                     VALUES (?1, '2026-12-01', '2026-11-05T00:00:00Z', 'v1', 'x')",
                    params![id],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO paper_categories VALUES (?1, 'cs.DC', 1)",
                    params![id],
                )
                .unwrap();
        }
        let mut lists = HashMap::new();
        let items: Vec<String> = (10..40)
            .map(|i| item(&format!("arxiv/arxiv/pdf/2611/2611.000{i}v1.pdf"), A, i))
            .collect();
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".to_string(), None),
            page(&items, None),
        );
        // Every object has a new generation; relisting a paper finds nothing
        // (no route), so the second round has nothing to try.
        let mut objects = HashMap::new();
        for i in 10..40 {
            objects.insert(
                format!("arxiv/arxiv/pdf/2611/2611.000{i}v1.pdf"),
                ok(A, 1000 + i),
            );
        }
        let (base, _) = serve(lists, objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        let mut plan = fetch_plan(root.path());
        plan.jobs = 1;
        plan.categories = vec!["cs.DC".into()];
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert!(!r.stopped);
        assert_eq!(r.changed, 30);
    }

    #[test]
    fn fetch_stops_when_every_download_is_missing() {
        let mut db = seeded_db();
        for i in 10..40 {
            let id = format!("2611.000{i}");
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, latest_version, harvested_at)
                     VALUES (?1, '2026-12-01', '2026-11-05T00:00:00Z', 'v1', 'x')",
                    params![id],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO paper_categories VALUES (?1, 'cs.DC', 1)",
                    params![id],
                )
                .unwrap();
        }
        let mut lists = HashMap::new();
        let items: Vec<String> = (10..40)
            .map(|i| item(&format!("arxiv/arxiv/pdf/2611/2611.000{i}v1.pdf"), A, i))
            .collect();
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".to_string(), None),
            page(&items, None),
        );
        // A wrong download URL: every object 404s.
        let (base, _) = serve(lists, HashMap::new());
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        let mut plan = fetch_plan(root.path());
        plan.jobs = 1;
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert!(r.stopped);
        // At most one download in progress and one queued per worker
        // finish after the stop.
        assert!(
            (MAX_CONSECUTIVE_FAILURES..=MAX_CONSECUTIVE_FAILURES + 2 * plan.jobs)
                .contains(&r.missing),
            "missing {}",
            r.missing
        );
    }

    #[test]
    fn fetch_stops_after_consecutive_failures() {
        let mut db = seeded_db();
        // Many wanted papers in one month, every download answering 500.
        for i in 10..40 {
            let id = format!("2611.000{i}");
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, latest_version, harvested_at)
                     VALUES (?1, '2026-12-01', '2026-11-05T00:00:00Z', 'v1', 'x')",
                    params![id],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO paper_categories VALUES (?1, 'cs.DC', 1)",
                    params![id],
                )
                .unwrap();
        }
        let mut lists = HashMap::new();
        let items: Vec<String> = (10..40)
            .map(|i| item(&format!("arxiv/arxiv/pdf/2611/2611.000{i}v1.pdf"), A, i))
            .collect();
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".to_string(), None),
            page(&items, None),
        );
        let mut objects = HashMap::new();
        for i in 10..40 {
            objects.insert(
                format!("arxiv/arxiv/pdf/2611/2611.000{i}v1.pdf"),
                (500, vec![], b"busy".to_vec()),
            );
        }
        let (base, _) = serve(lists, objects);
        let b = bucket(&base);
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let root = marked_root();
        let mut plan = fetch_plan(root.path());
        plan.jobs = 1;
        let r = run_fetch(&mut db, &b, &plan).unwrap();
        assert!(r.stopped);
        // At most one download in progress and one queued per worker
        // finish after the stop.
        assert!(
            (MAX_CONSECUTIVE_FAILURES..=MAX_CONSECUTIVE_FAILURES + 2 * plan.jobs)
                .contains(&r.failed),
            "{}",
            r.failed
        );
        assert!(r.failed < 30, "stopped before trying every paper");
    }

    #[test]
    fn month_ends() {
        let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(month_end("arxiv/arxiv/pdf/2611/"), Some(d(2026, 12, 1)));
        assert_eq!(month_end("arxiv/arxiv/pdf/2612/"), Some(d(2027, 1, 1)));
        assert_eq!(month_end("arxiv/cs/pdf/9912/"), Some(d(2000, 1, 1)));
        assert_eq!(month_end("arxiv/arxiv/pdf/0704/"), Some(d(2007, 5, 1)));
        assert_eq!(month_end("arxiv/arxiv/pdf/2613/"), None);
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path("arxiv/arxiv/pdf/2611/2611.00001v1.pdf"),
            "arxiv/pdf/2611/2611.00001v1.pdf"
        );
        assert_eq!(
            relative_path("arxiv/cs/pdf/0701/0701001v1.pdf"),
            "cs/pdf/0701/0701001v1.pdf"
        );
    }

    #[test]
    fn mirror_index_and_fetch_record_mirror_runs_with_wanted_and_fetched() {
        let mut db = seeded_db();
        let mut lists = HashMap::new();
        lists.insert(
            ("arxiv/arxiv/pdf/2611/".to_string(), None),
            page(
                &[
                    item("arxiv/arxiv/pdf/2611/2611.00001v1.pdf", A, 1),
                    item("arxiv/arxiv/pdf/2611/2611.00002v2.pdf", B1, 2),
                ],
                None,
            ),
        );
        lists.insert(
            ("arxiv/cs/pdf/0701/".to_string(), None),
            page(&[item("arxiv/cs/pdf/0701/0701001v1.pdf", C, 3)], None),
        );
        let mut objects = HashMap::new();
        objects.insert(
            "arxiv/arxiv/pdf/2611/2611.00001v1.pdf".to_string(),
            (200, vec![], A.to_vec()),
        );
        objects.insert(
            "arxiv/arxiv/pdf/2611/2611.00002v2.pdf".to_string(),
            (200, vec![], B1.to_vec()),
        );
        objects.insert(
            "arxiv/cs/pdf/0701/0701001v1.pdf".to_string(),
            (200, vec![], C.to_vec()),
        );
        let (base, _) = serve(lists, objects);
        let b = bucket(&base);

        // 1. mirror index records total = 3 wanted, done = 0 fetched.
        run_index(&mut db, &b, &index_plan(false)).unwrap();
        let after_idx = crate::runs::load_runs_data(&db, Some("mirror"), 10, Utc::now()).unwrap();
        assert_eq!(after_idx.recent.len(), 1);
        assert_eq!(after_idx.recent[0].kind, "mirror");
        assert_eq!(after_idx.recent[0].done, Some(0));
        assert_eq!(after_idx.recent[0].total, Some(3));
        assert_eq!(after_idx.recent[0].status, "ok");
        assert!(after_idx.recent[0].finished_at.is_some());

        // 2. mirror fetch with limit 2 records done = 2, total = 3.
        let root = marked_root();
        let mut plan = fetch_plan(root.path());
        plan.limit = Some(2);
        let r1 = run_fetch(&mut db, &b, &plan).unwrap();
        assert_eq!(r1.fetched, 2);
        let after_f1 = crate::runs::load_runs_data(&db, Some("mirror"), 10, Utc::now()).unwrap();
        assert_eq!(after_f1.recent.len(), 2);
        assert_eq!(after_f1.recent[0].done, Some(2));
        assert_eq!(after_f1.recent[0].total, Some(3));
        assert_eq!(after_f1.recent[0].status, "ok");

        // 3. Second mirror fetch downloads the remaining 1 paper -> done = 3, total = 3.
        plan.limit = None;
        let r2 = run_fetch(&mut db, &b, &plan).unwrap();
        assert_eq!(r2.fetched, 1);
        let after_f2 = crate::runs::load_runs_data(&db, Some("mirror"), 10, Utc::now()).unwrap();
        assert_eq!(after_f2.recent.len(), 3);
        assert_eq!(after_f2.recent[0].done, Some(3));
        assert_eq!(after_f2.recent[0].total, Some(3));
        assert_eq!(after_f2.recent[0].status, "ok");
        let mirror = after_f2.mirror.unwrap();
        assert_eq!(mirror.pdfs_stored, 3);
        assert_eq!(mirror.last_target_wanted, Some(3));
        assert!(mirror.last_run_at.is_some());
    }
}
