//! The progress pages of `serve` on a scratch database with known papers,
//! judgements, `posted`, `digested` and harvest rows.

use chrono::{Duration, SecondsFormat, Utc};
use researcher::db::Db;
use researcher::judge;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MODEL: &str = "test/model";
const TITLE: &str = r#"<script>alert("x")</script> & Co"#;

/// A profiles directory with the two example profiles.
fn profiles(dir: &Path) -> PathBuf {
    let out = dir.join("profiles");
    std::fs::create_dir(&out).unwrap();
    for name in ["netstack", "valuecache"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("profiles/examples/{name}.toml")),
            out.join(format!("{name}.toml")),
        )
        .unwrap();
    }
    out
}

fn paper(c: &Connection, id: &str, submitted: &str, title: &str, deleted: bool, abs: bool) {
    c.execute(
        "INSERT INTO papers (id, datestamp, submitted, title, abstract, deleted, harvested_at)
         VALUES (?1, '2026-12-05', ?2, ?3, ?4, ?5, '2026-12-05T00:00:00Z')",
        params![
            id,
            submitted,
            title,
            abs.then_some("An abstract."),
            deleted as i64
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn judgement(
    c: &Connection,
    id: &str,
    profile: &str,
    model: &str,
    prompt: &str,
    verdict: &str,
    matches: &[&str],
    judged_at: &str,
) {
    c.execute(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                 secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'a reason', 1.0, ?7, ?8)",
        params![
            id,
            profile,
            model,
            prompt,
            verdict,
            serde_json::to_string(matches).unwrap(),
            judged_at,
            format!("mechanism of {id} <i>for</i> {profile}"),
        ],
    )
    .unwrap();
}

/// The scratch database. Day A (2026-12-01) has papers p1..p6 that count,
/// a deleted paper and one with no abstract; day B (2026-12-02) has q1,
/// never judged. Returns the database path and the profiles directory.
fn setup(dir: &Path) -> (PathBuf, PathBuf) {
    let profiles = profiles(dir);
    let prompts = judge::load_prompts(&profiles, &[]).unwrap();
    let hash = |name: &str| {
        prompts
            .iter()
            .find(|p| p.profile == name)
            .unwrap()
            .hash
            .clone()
    };
    let (pk, ta) = (hash("netstack"), hash("valuecache"));
    let path = dir.join("r.db");
    drop(Db::open(&path).unwrap());
    let c = Connection::open(&path).unwrap();
    let a = "2026-12-01T12:00:00Z";
    paper(&c, "2612.00001", a, TITLE, false, true);
    for i in 2..=6 {
        paper(
            &c,
            &format!("2612.0000{i}"),
            a,
            &format!("Paper {i}"),
            false,
            true,
        );
    }
    paper(&c, "2612.00007", a, "Deleted", true, true);
    paper(&c, "2612.00008", a, "No abstract", false, false);
    paper(
        &c,
        "2612.00009",
        "2026-12-02T03:00:00Z",
        "Day B",
        false,
        true,
    );
    paper(
        &c,
        "2611.00001",
        "2026-11-01T00:00:00Z",
        "Older",
        false,
        true,
    );

    let t = |n: u32| format!("2026-12-03T10:00:{n:02}Z");
    // netstack, current prompt: four strong, one weak, one none.
    judgement(
        &c,
        "2612.00001",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a", "b", "c"],
        &t(1),
    );
    judgement(
        &c,
        "2612.00002",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a"],
        &t(3),
    );
    judgement(
        &c,
        "2612.00003",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a"],
        &t(2),
    );
    judgement(
        &c,
        "2612.00004",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a", "<b>b</b>"],
        &t(1),
    );
    judgement(
        &c,
        "2612.00005",
        "netstack",
        MODEL,
        &pk,
        "weak",
        &["a"],
        &t(1),
    );
    judgement(&c, "2612.00006", "netstack", MODEL, &pk, "none", &[], &t(1));
    // valuecache, current prompt: one none, one strong with no matches.
    judgement(
        &c,
        "2612.00001",
        "valuecache",
        MODEL,
        &ta,
        "none",
        &[],
        &t(1),
    );
    judgement(
        &c,
        "2612.00005",
        "valuecache",
        MODEL,
        &ta,
        "strong",
        &[],
        &t(4),
    );
    // Not counted: an old prompt, another model, a deleted paper, a paper
    // with no abstract.
    judgement(
        &c,
        "2612.00006",
        "netstack",
        MODEL,
        "0000000000000000",
        "strong",
        &["a", "b", "c", "d"],
        &t(9),
    );
    judgement(
        &c,
        "2612.00006",
        "valuecache",
        "other/model",
        &ta,
        "strong",
        &["a", "b", "c", "d"],
        &t(9),
    );
    judgement(
        &c,
        "2612.00007",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a", "b", "c", "d"],
        &t(9),
    );
    judgement(
        &c,
        "2612.00008",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["a", "b", "c", "d"],
        &t(9),
    );
    // The "now" line: two verdicts in the last 10 minutes, one older.
    let ago =
        |m: i64| (Utc::now() - Duration::minutes(m)).to_rfc3339_opts(SecondsFormat::Secs, true);
    judgement(
        &c,
        "2611.00001",
        "netstack",
        MODEL,
        &pk,
        "none",
        &[],
        &ago(1),
    );
    judgement(
        &c,
        "2611.00001",
        "valuecache",
        MODEL,
        &ta,
        "none",
        &[],
        &ago(2),
    );
    judgement(
        &c,
        "2611.00001",
        "valuecache",
        "other/model",
        &ta,
        "none",
        &[],
        &ago(30),
    );

    // Three tasks on day A; a posted row with no task ref does not count.
    for (id, profile, task) in [
        ("2612.00001", "netstack", Some("PK-1")),
        ("2612.00002", "netstack", None),
        ("2612.00006", "netstack", Some("PK-2")),
        ("2612.00004", "netstack", Some("<u>PK-3</u>")),
    ] {
        c.execute(
            "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
             VALUES (?1, ?2, ?3, 'flag', 'strong', 'x', '2026-12-04T00:00:00Z')",
            params![id, profile, task],
        )
        .unwrap();
    }
    // Digested: p1 strong and p5 weak cover their flags; p3 was digested
    // weak and is now strong, so it is not covered. valuecache p5 is covered.
    // With post_from 2026-12-04, netstack p2, p3 and p5 await a task; p1
    // and p4 have one, and valuecache has no autobahn project.
    for (id, profile, verdict) in [
        ("2612.00001", "netstack", "strong"),
        ("2612.00005", "netstack", "weak"),
        ("2612.00003", "netstack", "weak"),
        ("2612.00005", "valuecache", "strong"),
    ] {
        c.execute(
            "INSERT INTO digested (paper_id, profile, verdict, digest) VALUES (?1, ?2, ?3, '2026-12-04')",
            params![id, profile, verdict],
        )
        .unwrap();
    }
    // Harvests of set cs: datestamp days 12-02 to 12-05 final, 12-06 not
    // harvested. Day A needs 12-02..12-05 (final); day B 12-03..12-06.
    for d in 2..=5 {
        c.execute(
            "INSERT INTO harvests (set_spec, day, records, as_of, attempts, attempted_at)
             VALUES ('cs', ?1, 10, ?2, 1, ?2)",
            params![
                format!("2026-12-{d:02}"),
                format!("2026-12-{:02}T00:00:00Z", d + 5)
            ],
        )
        .unwrap();
    }
    (path, profiles)
}

fn get(server: &Server, path: &str) -> (u16, String) {
    let r = reqwest::blocking::get(format!("http://{}{path}", server.addr())).unwrap();
    let status = r.status().as_u16();
    (status, r.text().unwrap())
}

/// GET `path`, asserting a 200.
fn page(server: &Server, path: &str) -> String {
    let (status, html) = get(server, path);
    assert_eq!(status, 200, "{path}: {html}");
    html
}

/// The part of `html` from `start` to the next `</section>`.
fn section<'a>(html: &'a str, start: &str) -> &'a str {
    let at = html
        .find(start)
        .unwrap_or_else(|| panic!("{start} not in page"));
    let rest = &html[at..];
    &rest[..rest.find("</section>").unwrap()]
}

/// The part of `html` from `start` to the next `end`.
fn between<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let at = html
        .find(start)
        .unwrap_or_else(|| panic!("{start} not in page"));
    let rest = &html[at..];
    &rest[..rest
        .find(end)
        .unwrap_or_else(|| panic!("no {end} after {start}"))]
}

/// The number in `<span class=NAME>` in `html`.
fn field(html: &str, name: &str) -> i64 {
    let tag = format!("<span class={name}>");
    let at = html.find(&tag).unwrap_or_else(|| panic!("no {name}")) + tag.len();
    html[at..at + html[at..].find('<').unwrap()]
        .parse()
        .unwrap()
}

/// The `data-paper` ids of the flags of a `/day/` page, in order, each with
/// the profile in the following `<b>`.
fn flags(html: &str) -> Vec<(String, String)> {
    html.split("data-paper=\"")
        .skip(1)
        .map(|s| {
            let id = s[..s.find('"').unwrap()].to_string();
            let b = s.find("<b>").unwrap() + 3;
            let profile = s[b..b + s[b..].find('<').unwrap()].to_string();
            (id, profile)
        })
        .collect()
}

/// One row of the flag table: paper, profile and the row's HTML.
#[derive(Debug)]
struct Row {
    paper: String,
    profile: String,
    html: String,
}

impl Row {
    /// The text of each cell.
    fn cells(&self) -> Vec<String> {
        self.html
            .split("<td>")
            .skip(1)
            .map(|c| c[..c.find("</td>").unwrap()].to_string())
            .collect()
    }
}

/// The rows of the flag table, in order.
fn rows(html: &str) -> Vec<Row> {
    let body = between(html, "<tbody>", "</tbody>");
    body.split("<tr ")
        .skip(1)
        .map(|s| {
            let attr = |name: &str| {
                let tag = format!("{name}=\"");
                let at = s.find(&tag).unwrap() + tag.len();
                s[at..at + s[at..].find('"').unwrap()].to_string()
            };
            Row {
                paper: attr("data-paper"),
                profile: attr("data-profile"),
                html: s[..s.find("</tr>").unwrap()].to_string(),
            }
        })
        .collect()
}

/// The rows as short names: `p1` for netstack's 2612.00001, `t5` for valuecache's
/// 2612.00005.
fn names(html: &str) -> Vec<String> {
    rows(html)
        .iter()
        .map(|r| {
            let n: u32 = r.paper[r.paper.len() - 2..].parse().unwrap();
            format!("{}{n}", &r.profile[..1])
        })
        .collect()
}

/// The href of the column header link named `column`.
fn header_link(html: &str, column: &str) -> String {
    let head = between(html, "<thead>", "</thead>");
    let at = head
        .find(&format!(">{column}</a>"))
        .unwrap_or_else(|| panic!("no header {column}"));
    let start = head[..at].rfind("href=\"").unwrap() + 6;
    head[start..at - 1].replace("&amp;", "&")
}

/// The square of `day` in the heatmap of `metric`: its class, value and
/// title.
fn cell(html: &str, metric: &str, day: &str) -> (String, i64, String) {
    let map = between(html, &format!("data-metric={metric}>"), "</svg>");
    let at = map
        .find(&format!("data-day={day} "))
        .unwrap_or_else(|| panic!("no square for {day}"));
    let before = &map[..at];
    let class = before[before.rfind("class=").unwrap() + 6..]
        .trim()
        .to_string();
    let rest = &map[at..];
    let v = rest.find("data-value=").unwrap() + 11;
    let value = rest[v..v + rest[v..].find('>').unwrap()].parse().unwrap();
    let t = rest.find("<title>").unwrap() + 7;
    let title = rest[t..t + rest[t..].find("</title>").unwrap()].to_string();
    (class, value, title)
}

const POST_FROM: &str = "2026-12-04";

fn portal(profiles: &Path, post_from: Option<&str>) -> Portal {
    Portal {
        profiles: profiles.to_path_buf(),
        model: Some(MODEL.into()),
        post_from: post_from.map(|d| d.parse().unwrap()),
        autobahn_url: None,
    }
}

fn start(dir: &Path) -> Server {
    let (db, profiles) = setup(dir);
    Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, Some(POST_FROM)))).unwrap()
}

/// The fixture plus a weak valuecache flag on day B (2612.00009, "Day B") and a
/// paper on 2026-11-20, so the table has two days and two projects and
/// the 7- and 30-day totals differ. Served with an autobahn URL when `url`
/// is set.
fn start_more(dir: &Path, url: Option<&str>) -> Server {
    let (db, profiles) = setup(dir);
    let c = Connection::open(&db).unwrap();
    let ta = judge::load_prompts(&profiles, &[])
        .unwrap()
        .into_iter()
        .find(|p| p.profile == "valuecache")
        .unwrap()
        .hash;
    judgement(
        &c,
        "2612.00009",
        "valuecache",
        MODEL,
        &ta,
        "weak",
        &["a"],
        "2026-12-03T11:00:00Z",
    );
    paper(
        &c,
        "2611.00002",
        "2026-11-20T00:00:00Z",
        "November",
        false,
        true,
    );
    drop(c);
    let portal = Portal {
        autobahn_url: url.map(str::to_string),
        ..portal(&profiles, Some(POST_FROM))
    };
    Server::start_with(&db, "127.0.0.1:0", Some(portal)).unwrap()
}

#[test]
fn totals_line() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    let html = page(&server, "/?until=2026-12-02");
    assert!(html.contains("<meta http-equiv=refresh content=\"30\">"));
    let t = between(&html, "<p class=totals>", "</p>");
    // 7 days (11-26 to 12-02): days A and B. 30 days (11-03 to 12-02):
    // also 11-20. All time: every row stored, also 11-01 and day A's
    // deleted paper and paper with no abstract.
    for (key, papers) in [("7d", 7), ("30d", 8), ("all", 11)] {
        assert_eq!(field(t, &format!("papers-{key}")), papers, "{key}: {t}");
        assert_eq!(field(t, &format!("flags-{key}")), 7, "{key}: {t}");
        assert_eq!(field(t, &format!("strong-{key}")), 5, "{key}: {t}");
        assert_eq!(field(t, &format!("weak-{key}")), 2, "{key}: {t}");
        // netstack p1 and p4; p6 has a task but no flag, p2's row no ref.
        assert_eq!(field(t, &format!("tasks-{key}")), 2, "{key}: {t}");
    }
    assert!(t.contains("the 7 and 30 days end on 2026-12-02"), "{t}");
    // Day A is outside the last 7 days of 12-08, inside its 30.
    let t = page(&server, "/?until=2026-12-08");
    let t = between(&t, "<p class=totals>", "</p>");
    assert_eq!(field(t, "papers-7d"), 1);
    assert_eq!(field(t, "flags-7d"), 1);
    assert_eq!(field(t, "tasks-7d"), 0);
    assert_eq!(field(t, "papers-30d"), 8);
    assert_eq!(field(t, "flags-30d"), 7);
    // A window ending before every paper.
    let t = page(&server, "/?until=2026-10-01");
    let t = between(&t, "<p class=totals>", "</p>");
    assert_eq!(field(t, "papers-30d"), 0);
    assert_eq!(field(t, "flags-7d"), 0);
    assert_eq!(field(t, "papers-all"), 11);
    assert_eq!(field(t, "flags-all"), 7);
}

#[test]
fn now_line() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let html = page(&server, "/?until=2026-12-02&weeks=1");
    // Two verdicts in the last 10 minutes, and the 6 pairs of the shown
    // week (7 papers, 2 profiles, 8 judged) not judged.
    assert!(
        html.contains("Judging: 2 pairs in the last 10 min (0.2/min)"),
        "{html}"
    );
    assert!(
        html.contains("6 pairs in the shown weeks not judged"),
        "{html}"
    );
}

#[test]
fn heatmap_cells() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    // One week: 2026-11-26 (a Thursday) to 12-02, in two columns.
    let html = page(&server, "/?until=2026-12-02&weeks=1");
    for metric in ["papers", "flags"] {
        let map = between(&html, &format!("data-metric={metric}>"), "</svg>");
        assert_eq!(map.matches("<rect").count(), 7 + 5, "{metric}: {map}");
        assert_eq!(map.matches("<title>").count(), 7, "{metric}");
        assert_eq!(map.matches("<a href=\"/day/").count(), 7, "{metric}");
        assert!(map.contains("<a href=\"/day/2026-11-26\"><rect"), "{map}");
        for label in ["Mon", "Wed", "Fri", "Nov", "Less", "More"] {
            assert!(map.contains(&format!(">{label}</text>")), "{label}");
        }
        // The second column starts on Sunday 11-29, still November.
        assert!(!map.contains(">Dec</text>"), "{map}");
    }
    // Papers 6 and 1 against a busiest day of 6: levels 4 and 1.
    let (class, value, title) = cell(&html, "papers", "2026-12-01");
    assert_eq!((class.as_str(), value), ("l4", 6));
    assert_eq!(
        title,
        "2026-12-01: 6 papers; judged 8 of 12 pairs; 5 strong, 1 weak; harvest final"
    );
    let (class, value, title) = cell(&html, "papers", "2026-12-02");
    assert_eq!((class.as_str(), value), ("l1", 1));
    assert_eq!(
        title,
        "2026-12-02: 1 papers; judged 0 of 2 pairs; 0 strong, 0 weak; \
         harvest pending (3 of 4 days final)"
    );
    assert_eq!(cell(&html, "papers", "2026-11-30").0, "l0");
    let (class, value, _) = cell(&html, "flags", "2026-12-01");
    assert_eq!((class.as_str(), value), ("l4", 6));
    assert_eq!(cell(&html, "flags", "2026-12-02").0, "l0");
    // Total and busiest day under each.
    assert_eq!(field(&html, "total-papers"), 7);
    assert_eq!(field(&html, "busiest-papers"), 6);
    assert_eq!(field(&html, "total-flags"), 6);
    assert!(html.contains("class=busiest>2026-12-01</a>"), "{html}");
    // The default 26 weeks: 182 squares.
    let html = page(&server, "/?until=2026-12-02");
    let map = between(&html, "data-metric=papers>", "</svg>");
    assert_eq!(map.matches("<title>").count(), 182);
    // A level between: day A at 6 against 12 is level 2.
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    for i in 0..12 {
        paper(
            &c,
            &format!("2611.1{i:04}"),
            "2026-11-28T00:00:00Z",
            "Busy",
            false,
            true,
        );
    }
    drop(c);
    let server =
        Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, Some(POST_FROM)))).unwrap();
    let html = page(&server, "/?until=2026-12-02&weeks=1");
    assert_eq!(cell(&html, "papers", "2026-11-28").0, "l4");
    assert_eq!(cell(&html, "papers", "2026-12-01").0, "l2");
    assert_eq!(cell(&html, "papers", "2026-12-02").0, "l1");
    assert_eq!(field(&html, "busiest-papers"), 12);
}

/// The default order is newest day first, strong before weak, then the
/// highlight order: most matches, then most recently judged.
#[test]
fn table_default_order() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    let html = page(&server, "/");
    assert_eq!(
        names(&html),
        ["v9", "n1", "n4", "n2", "n3", "v5", "n5"],
        "{html}"
    );
    assert_eq!(field(&html, "matching"), 7);
    // The current sort column has an arrow.
    assert!(
        html.contains(
            "<th class=sorted><a href=\"/?sort=submitted&amp;order=asc\">submitted</a> ▼</th>"
        ),
        "{html}"
    );
}

#[test]
fn table_sorts_by_each_column() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    for (query, want) in [
        (
            "sort=submitted&order=desc",
            vec!["v9", "n1", "n4", "n2", "n3", "v5", "n5"],
        ),
        (
            "sort=submitted&order=asc",
            vec!["n1", "n4", "n2", "n3", "v5", "n5", "v9"],
        ),
        // NET before valuecache; ties in the default order.
        (
            "sort=project&order=asc",
            vec!["n1", "n4", "n2", "n3", "n5", "v9", "v5"],
        ),
        (
            "sort=project&order=desc",
            vec!["v9", "v5", "n1", "n4", "n2", "n3", "n5"],
        ),
        (
            "sort=verdict&order=asc",
            vec!["n1", "n4", "n2", "n3", "v5", "v9", "n5"],
        ),
        (
            "sort=verdict&order=desc",
            vec!["v9", "n5", "n1", "n4", "n2", "n3", "v5"],
        ),
        // Case-insensitive; "<script>…" sorts first.
        (
            "sort=title&order=asc",
            vec!["n1", "v9", "n2", "n3", "n4", "v5", "n5"],
        ),
        (
            "sort=title&order=desc",
            vec!["v5", "n5", "n4", "n3", "n2", "v9", "n1"],
        ),
        // Refs ("<u>PK-3</u>" before "PK-1"), then awaiting, then blank.
        (
            "sort=task&order=asc",
            vec!["n4", "n1", "n2", "n3", "n5", "v9", "v5"],
        ),
        (
            "sort=task&order=desc",
            vec!["v9", "v5", "n2", "n3", "n5", "n1", "n4"],
        ),
    ] {
        let html = page(&server, &format!("/?{query}"));
        assert_eq!(names(&html), want, "{query}");
    }
    // A sort with no order takes the column's first order.
    assert_eq!(
        names(&page(&server, "/?sort=title")),
        ["n1", "v9", "n2", "n3", "n4", "v5", "n5"]
    );
}

#[test]
fn header_links_toggle_and_keep_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    let html = page(
        &server,
        "/?weeks=4&until=2026-12-02&project=NET&q=paper&page=1",
    );
    // A first click sorts by the column; page goes back to 1.
    assert_eq!(
        header_link(&html, "title"),
        "/?weeks=4&until=2026-12-02&project=NET&q=paper&sort=title&order=asc"
    );
    assert_eq!(
        header_link(&html, "submitted"),
        "/?weeks=4&until=2026-12-02&project=NET&q=paper&sort=submitted&order=asc"
    );
    // A second click on the same header reverses it.
    let html = page(&server, &header_link(&html, "title"));
    assert_eq!(names(&html), ["n2", "n3", "n4", "n5"]);
    assert!(html.contains("title</a> ▲</th>"), "{html}");
    let desc = header_link(&html, "title");
    assert_eq!(
        desc,
        "/?weeks=4&until=2026-12-02&project=NET&q=paper&sort=title&order=desc"
    );
    let html = page(&server, &desc);
    assert_eq!(names(&html), ["n5", "n4", "n3", "n2"]);
    assert!(html.contains("title</a> ▼</th>"), "{html}");
    assert_eq!(header_link(&html, "title").rsplit('=').next(), Some("asc"));
    // The form keeps the sort and the heatmap range as hidden fields.
    let form = between(&html, "<form", "</form>");
    for (name, value) in [
        ("weeks", "4"),
        ("until", "2026-12-02"),
        ("sort", "title"),
        ("order", "desc"),
    ] {
        assert!(
            form.contains(&format!(
                "<input type=hidden name={name} value=\"{value}\">"
            )),
            "{name}: {form}"
        );
    }
    assert!(form.contains("<option selected>NET</option>"), "{form}");
    assert!(form.contains("name=q value=\"paper\""), "{form}");
}

#[test]
fn table_filters() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    for (query, want) in [
        ("project=NET", vec!["n1", "n4", "n2", "n3", "n5"]),
        // A profile name matches as well as its key.
        ("project=netstack", vec!["n1", "n4", "n2", "n3", "n5"]),
        ("project=valuecache", vec!["v9", "v5"]),
        ("verdict=weak", vec!["v9", "n5"]),
        ("verdict=strong", vec!["n1", "n4", "n2", "n3", "v5"]),
        ("task=posted", vec!["n1", "n4"]),
        ("task=awaiting", vec!["n2", "n3", "n5"]),
        ("task=none", vec!["v9", "v5"]),
        ("q=PAPER+5", vec!["v5", "n5"]),
        ("q=day", vec!["v9"]),
        // Two filters combined.
        ("verdict=strong&task=awaiting", vec!["n2", "n3"]),
        ("project=valuecache&verdict=strong", vec!["v5"]),
        ("project=NET&q=nothing", vec![]),
        // Empty values, as a form sends "any", filter nothing.
        (
            "project=&verdict=&task=&q=",
            vec!["v9", "n1", "n4", "n2", "n3", "v5", "n5"],
        ),
    ] {
        let html = page(&server, &format!("/?{query}"));
        assert_eq!(names(&html), want, "{query}");
        assert_eq!(field(&html, "matching"), want.len() as i64, "{query}");
    }
    // Filters change the table only.
    let all = page(&server, "/?until=2026-12-02");
    let some = page(
        &server,
        "/?until=2026-12-02&project=valuecache&verdict=weak",
    );
    assert_eq!(
        between(&all, "<section class=volume>", "</section>"),
        between(&some, "<section class=volume>", "</section>")
    );
    // Projects in the select: each profile's key, else its name.
    let form = between(&all, "<form", "</form>");
    assert!(
        form.contains("<select name=project><option value=\"\">any</option><option>NET</option><option>valuecache</option></select>"),
        "{form}"
    );
}

#[test]
fn project_column() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    let html = page(&server, "/");
    let rows = rows(&html);
    let pk = rows.iter().find(|r| r.profile == "netstack").unwrap();
    let ta = rows.iter().find(|r| r.profile == "valuecache").unwrap();
    // netstack has autobahn = "NET"; valuecache has no key.
    assert_eq!(pk.cells()[0], "NET");
    assert_eq!(ta.cells()[0], "valuecache");
    let p2 = rows.iter().find(|r| r.paper == "2612.00002").unwrap();
    assert_eq!(
        p2.cells(),
        [
            "NET",
            "strong",
            "<a href=\"https://arxiv.org/abs/2612.00002\">Paper 2</a>",
            "2026-12-01",
            "<span class=awaiting>awaiting</span>",
        ]
    );
}

#[test]
fn task_column() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), Some("https://ab.example/"));
    let html = page(&server, "/");
    let task = |paper: &str, profile: &str| {
        rows(&html)
            .into_iter()
            .find(|r| r.paper == paper && r.profile == profile)
            .unwrap()
            .cells()[4]
            .clone()
    };
    assert_eq!(
        task("2612.00001", "netstack"),
        "<a class=task href=\"https://ab.example/t/PK-1\">PK-1</a>"
    );
    // A ref with markup is encoded in the link and escaped in the text.
    assert_eq!(
        task("2612.00004", "netstack"),
        "<a class=task href=\"https://ab.example/t/%3Cu%3EPK-3%3C%2Fu%3E\">&lt;u&gt;PK-3&lt;/u&gt;</a>"
    );
    assert_eq!(
        task("2612.00003", "netstack"),
        "<span class=awaiting>awaiting</span>"
    );
    assert_eq!(task("2612.00005", "valuecache"), "");
    // Without [autobahn] url, the ref is plain text.
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    let html = page(&server, "/?task=posted&sort=task");
    let r = rows(&html);
    assert_eq!(r[1].cells()[4], "<span class=task>PK-1</span>");
    assert_eq!(
        r[0].cells()[4],
        "<span class=task>&lt;u&gt;PK-3&lt;/u&gt;</span>"
    );
    // Without post_from, no flag awaits a task.
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let server = Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, None))).unwrap();
    let html = page(&server, "/");
    assert!(!html.contains("class=awaiting"), "{html}");
    assert!(names(&page(&server, "/?task=awaiting")).is_empty());
}

#[test]
fn paging_past_200_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let ta = judge::load_prompts(&profiles, &[])
        .unwrap()
        .into_iter()
        .find(|p| p.profile == "valuecache")
        .unwrap()
        .hash;
    let c = Connection::open(&db).unwrap();
    for i in 0..250 {
        let id = format!("2610.{i:05}");
        paper(
            &c,
            &id,
            "2026-10-15T00:00:00Z",
            &format!("Bulk {i:03}"),
            false,
            true,
        );
        judgement(
            &c,
            &id,
            "valuecache",
            MODEL,
            &ta,
            "strong",
            &[],
            "2026-12-03T00:00:00Z",
        );
    }
    drop(c);
    let server =
        Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, Some(POST_FROM)))).unwrap();
    let html = page(&server, "/");
    assert_eq!(field(&html, "matching"), 256);
    assert_eq!(rows(&html).len(), 200);
    assert!(html.contains("rows 1 to 200"), "{html}");
    assert!(html.contains("Page 1 of 2"), "{html}");
    assert!(
        html.contains("<a rel=next href=\"/?page=2\">Next</a>"),
        "{html}"
    );
    assert!(!html.contains("rel=prev"));
    let html = page(&server, "/?page=2");
    let r = rows(&html);
    assert_eq!(r.len(), 56);
    assert!(html.contains("rows 201 to 256"), "{html}");
    assert!(
        html.contains("<a rel=prev href=\"/?page=1\">Previous</a>"),
        "{html}"
    );
    assert!(!html.contains("rel=next"));
    // The second page continues the first: the last rows are the oldest.
    assert_eq!(r.last().unwrap().cells()[3], "2026-10-15");
    // Page links keep every other parameter.
    let html = page(
        &server,
        "/?weeks=2&verdict=strong&q=bulk&sort=title&order=desc",
    );
    assert_eq!(field(&html, "matching"), 250);
    assert!(
        html.contains(
            "<a rel=next href=\"/?weeks=2&amp;verdict=strong&amp;q=bulk&amp;sort=title&amp;order=desc&amp;page=2\">Next</a>"
        ),
        "{html}"
    );
    assert!(rows(&html)[0].html.contains("Bulk 249"));
    let html = page(
        &server,
        "/?weeks=2&verdict=strong&q=bulk&sort=title&order=desc&page=2",
    );
    assert_eq!(rows(&html).len(), 50);
    assert!(rows(&html)[49].html.contains("Bulk 000"));
    // Past the last page: no rows.
    let html = page(&server, "/?page=3");
    assert!(rows(&html).is_empty());
    assert!(html.contains("page 3 is past the last page, 2"), "{html}");
}

#[test]
fn bad_table_parameters_answer_400() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    for (query, msg) in [
        ("sort=paper", "sort must be"),
        ("order=up", "order must be asc or desc"),
        ("verdict=none", "verdict must be strong or weak"),
        ("task=done", "task must be posted, awaiting or none"),
        ("page=0", "page must be a whole number from 1"),
        ("page=-1", "page must be a whole number from 1"),
        ("weeks=0", "weeks must be a whole number from 1"),
        ("project=NOPE", "project &quot;NOPE&quot; is not"),
        ("q=%zz", "bad percent-encoding"),
        // A `%` needs exactly two ASCII hex digits, and a decoded NUL is
        // refused.
        ("q=%+1", "bad percent-encoding"),
        ("q=%0", "bad percent-encoding"),
        ("q=%00", "NUL byte"),
        ("days=14", "unknown parameter"),
    ] {
        let (status, html) = get(&server, &format!("/?{query}"));
        assert_eq!(status, 400, "{query}: {html}");
        assert!(html.contains(msg), "{query}: {html}");
        assert!(!html.contains("http-equiv=refresh"), "{query}");
    }
}

/// One judgement row whose `matches` is not a JSON array of strings is
/// skipped and counted; `/` still answers 200 with the good rows.
#[test]
fn a_malformed_matches_row_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    // The baseline without the bad row.
    let good = rows(&page(&server, "/"));
    assert!(!good.is_empty());
    // A bad row on day A (2026-12-01) under the current netstack prompt:
    // `matches` is not JSON.
    let db = dir.path().join("r.db");
    let prompts_dir = dir.path().join("profiles");
    let pk = judge::load_prompts(&prompts_dir, &[])
        .unwrap()
        .into_iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash;
    let c = Connection::open(&db).unwrap();
    c.execute(
        "UPDATE judgements SET matches = 'not json'
         WHERE paper_id = '2612.00003' AND profile = 'netstack'
           AND model = ?1 AND prompt = ?2",
        params![MODEL, pk],
    )
    .unwrap();
    drop(c);
    let html = page(&server, "/");
    // The bad row is skipped: the page still answers 200 and shows every
    // other flag, with only the corrupted row gone.
    let after = rows(&html);
    assert_eq!(after.len(), good.len() - 1, "{html}");
    assert!(after.iter().any(|r| r.paper == "2612.00001"), "{html}");
    assert!(
        !after
            .iter()
            .any(|r| r.paper == "2612.00003" && r.profile == "netstack"),
        "{html}"
    );
    // The page says one flag was left out; the good baseline does not.
    assert!(
        html.contains("1 flag left out: unreadable <code>matches</code>"),
        "{html}"
    );
    // The day page answers 200 and says so too.
    let (status, day) = get(&server, "/day/2026-12-01");
    assert_eq!(status, 200, "{day}");
    assert!(
        day.contains("1 flag left out: unreadable <code>matches</code>"),
        "{day}"
    );
    assert!(!day.contains("2612.00003"), "{day}");
    // A malformed row under an old prompt is not a flag, so it is not
    // counted; a second one under the current prompt is.
    let c = Connection::open(&db).unwrap();
    let corrupt = |paper: &str, prompt: &str| {
        c.execute(
            "UPDATE judgements SET matches = 'not json'
             WHERE paper_id = ?1 AND profile = 'netstack'
               AND model = ?2 AND prompt = ?3",
            params![paper, MODEL, prompt],
        )
        .unwrap()
    };
    assert_eq!(corrupt("2612.00006", "0000000000000000"), 1);
    let html = page(&server, "/");
    assert!(html.contains("1 flag left out: "), "{html}");
    assert_eq!(corrupt("2612.00001", &pk), 1);
    let html = page(&server, "/");
    assert!(html.contains("2 flags left out: "), "{html}");
}

/// The last day of year 9999 is accepted: the upper bound is `{until}~`,
/// so a paper and a flag of 9999-12-30 are counted.
#[test]
fn until_the_last_day_counts_the_day_before() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let db = dir.path().join("r.db");
    let prompts_dir = dir.path().join("profiles");
    let pk = judge::load_prompts(&prompts_dir, &[])
        .unwrap()
        .into_iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash;
    let c = Connection::open(&db).unwrap();
    paper(&c, "9912.00001", "9999-12-30", "Far future", false, true);
    judgement(
        &c,
        "9912.00001",
        "netstack",
        MODEL,
        &pk,
        "strong",
        &["x"],
        "2026-12-05T00:00:00Z",
    );
    drop(c);
    let (status, html) = get(&server, "/?until=9999-12-31&weeks=1");
    assert_eq!(status, 200, "{html}");
    let (_, papers, _) = cell(&html, "papers", "9999-12-30");
    assert_eq!(papers, 1, "{html}");
    let (_, flags, _) = cell(&html, "flags", "9999-12-30");
    assert_eq!(flags, 1, "{html}");
    assert!(html.contains("9912.00001"), "{html}");
}

/// The papers heatmap heading counts by submission day, not by ingest.
#[test]
fn papers_heading_says_submission_day() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let html = page(&server, "/");
    assert!(html.contains("Papers per submission day"), "{html}");
    assert!(!html.contains("ingested"), "{html}");
}

#[test]
fn markup_in_q_is_escaped() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_more(dir.path(), None);
    // q = <script>"x"&'y'
    let html = page(&server, "/?q=%3Cscript%3E%22x%22%26%27y%27");
    assert!(!html.contains("<script>"), "{html}");
    assert!(!html.contains("\"x\""), "{html}");
    let form = between(&html, "<form", "</form>");
    assert!(
        form.contains("name=q value=\"&lt;script&gt;&quot;x&quot;&amp;&#39;y&#39;\""),
        "{form}"
    );
    let q = "q=%3Cscript%3E%22x%22%26%27y%27";
    assert!(
        header_link(&html, "title").contains(q),
        "{}",
        header_link(&html, "title")
    );
    // The title from the database matches a q with markup, and the row
    // shows it escaped.
    let html = page(&server, "/?q=%3Cscript%3E");
    assert_eq!(names(&html), ["n1"]);
    assert!(!html.contains("<script>"), "{html}");
}

#[test]
fn no_reload_on_a_filtered_view() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let refresh = "<meta http-equiv=refresh";
    for path in [
        "/",
        "/days",
        "/?weeks=4&until=2026-12-02",
        "/day/2026-12-01",
    ] {
        assert!(page(&server, path).contains(refresh), "{path}");
    }
    for query in [
        "project=NET",
        "verdict=strong",
        "task=posted",
        "q=paper",
        "sort=title",
        "order=asc",
        "page=1",
    ] {
        let html = page(&server, &format!("/?{query}"));
        assert!(!html.contains(refresh), "{query}");
        assert!(html.contains("Does not reload"), "{query}");
    }
}

#[test]
fn day_page_groups_by_profile() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let (status, html) = get(&server, "/day/2026-12-01");
    assert_eq!(status, 200, "{html}");
    let pk = flags(section(&html, "data-profile=\"netstack\""));
    let ids: Vec<&str> = pk.iter().map(|(i, _)| i.as_str()).collect();
    assert_eq!(
        ids,
        [
            "2612.00001",
            "2612.00004",
            "2612.00002",
            "2612.00003",
            "2612.00005"
        ]
    );
    assert!(section(&html, "data-profile=\"netstack\"").contains("class=\"flag weak\""));
    let ta = flags(section(&html, "data-profile=\"valuecache\""));
    assert_eq!(ta, [("2612.00005".into(), "valuecache".into())]);
    assert!(html.find("data-profile=\"netstack\"") < html.find("data-profile=\"valuecache\""));
    // Task refs and match names from the database are escaped.
    let pk = section(&html, "data-profile=\"netstack\"");
    assert!(pk.contains("<span class=task>PK-1</span>"), "{pk}");
    assert!(
        pk.contains("<span class=task>&lt;u&gt;PK-3&lt;/u&gt;</span>"),
        "{pk}"
    );
    assert!(pk.contains("(a, &lt;b&gt;b&lt;/b&gt;)"), "{pk}");
    assert!(!pk.contains("<u>") && !pk.contains("<b>b</b>"), "{pk}");
}

#[test]
fn markup_from_the_database_is_escaped() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    for path in ["/?until=2026-12-01", "/day/2026-12-01"] {
        let (_, html) = get(&server, path);
        assert!(!html.contains("<script>"), "{path}: {html}");
        assert!(!html.contains("<i>for</i>"), "{path}: {html}");
        assert!(
            html.contains("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; Co"),
            "{path}: {html}"
        );
    }
    let (_, html) = get(&server, "/day/2026-12-01");
    assert!(html.contains("&lt;i&gt;for&lt;/i&gt;"), "{html}");
}

#[test]
fn bad_requests_and_missing_model() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let server = Server::start_with(
        &db,
        "127.0.0.1:0",
        Some(Portal {
            model: None,
            ..portal(&profiles, None)
        }),
    )
    .unwrap();
    let (status, html) = get(&server, "/");
    assert_eq!(status, 503);
    assert!(html.contains("no judge model"), "{html}");
    let server = Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, None))).unwrap();
    assert_eq!(get(&server, "/?weeks=x").0, 400);
    assert_eq!(get(&server, "/day/yesterday").0, 400);
    assert_eq!(get(&server, "/nothing").0, 404);
    let (status, html) = get(&server, "/days");
    assert_eq!(status, 200);
    assert!(html.contains("Posting off"), "{html}");
    assert!(!html.contains("class=awaiting"), "{html}");
    // Without a portal, as before: only /stream.
    let plain = Server::start(&db, "127.0.0.1:0").unwrap();
    assert_eq!(get(&plain, "/").0, 404);
    assert_eq!(get(&plain, "/stream").0, 200);
}

/// A child process that is killed and reaped when dropped, so a panic in
/// the test does not leave it running.
struct KillOnDrop(std::process::Child);

impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The binary: `serve --model` turns the pages on, reading the profiles
/// directory given with --profiles.
#[test]
fn serve_command_serves_the_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let mut child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_researcher"))
            .arg("--db")
            .arg(&db)
            .arg("--profiles")
            .arg(&profiles)
            .args(["serve", "--listen", "127.0.0.1:0", "--model", MODEL])
            .env_remove("RESEARCHER_INSTANCE")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    // Keep reading: serve logs each request to stderr.
    std::thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
    let addr = line
        .split("http://")
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap_or_else(|| panic!("no address in {line:?}"))
        .to_string();
    let r = reqwest::blocking::get(format!("http://{addr}/day/2026-12-01")).unwrap();
    let status = r.status().as_u16();
    let html = r.text().unwrap();
    let r = reqwest::blocking::get(format!("http://{addr}/")).unwrap();
    let root_status = r.status().as_u16();
    let root = r.text().unwrap();
    drop(child);
    assert_eq!(status, 200, "{html}");
    assert_eq!(flags(&html).len(), 6, "{html}");
    assert_eq!(root_status, 200, "{root}");
    assert_eq!(rows(&root).len(), 6, "{root}");
}

/// The flags of submission day `day` that the table shows as awaiting a
/// task.
fn awaiting(db: &Path, profiles: &Path, post_from: &str, day: &str) -> i64 {
    let server =
        Server::start_with(db, "127.0.0.1:0", Some(portal(profiles, Some(post_from)))).unwrap();
    let html = page(&server, "/?task=awaiting");
    rows(&html).iter().filter(|r| r.cells()[3] == day).count() as i64
}

/// The netstack profile's current prompt hash.
fn netstack_hash(profiles: &Path) -> String {
    judge::load_prompts(profiles, &[])
        .unwrap()
        .into_iter()
        .find(|p| p.profile == "netstack")
        .unwrap()
        .hash
}

/// A flag no digest has reported awaits a task, as `match post` reads
/// judgements.
#[test]
fn a_judged_flag_not_yet_digested_awaits_a_task() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    judgement(
        &c,
        "2612.00009",
        "netstack",
        MODEL,
        &netstack_hash(&profiles),
        "weak",
        &["a"],
        "2026-12-05T10:00:00Z",
    );
    drop(c);
    assert_eq!(awaiting(&db, &profiles, POST_FROM, "2026-12-02"), 1);
}

/// A pair flagged only under an earlier prompt is not one `match post` would
/// post, whether or not a digest reported it.
#[test]
fn a_flag_under_an_old_prompt_awaits_no_task() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    let at = "2026-12-05T10:00:00Z";
    let old = "0000000000000000";
    judgement(
        &c,
        "2612.00009",
        "netstack",
        MODEL,
        old,
        "strong",
        &["a"],
        at,
    );
    // Judged none under the current prompt since.
    let hash = netstack_hash(&profiles);
    judgement(&c, "2612.00009", "netstack", MODEL, &hash, "none", &[], at);
    paper(
        &c,
        "2612.00010",
        "2026-12-02T04:00:00Z",
        "Not re-judged",
        false,
        true,
    );
    judgement(
        &c,
        "2612.00010",
        "netstack",
        MODEL,
        old,
        "strong",
        &["a"],
        at,
    );
    for id in ["2612.00009", "2612.00010"] {
        c.execute(
            "INSERT INTO digested (paper_id, profile, verdict, digest)
             VALUES (?1, 'netstack', 'strong', '2026-12-05')",
            [id],
        )
        .unwrap();
    }
    drop(c);
    assert_eq!(awaiting(&db, &profiles, POST_FROM, "2026-12-02"), 0);
}

/// The same rule where the page does list the pair: it is weak under the
/// current prompt and was reported weak before post_from, so it awaits no
/// task, although a strong verdict under an old prompt was never reported.
#[test]
fn an_old_prompt_verdict_does_not_make_a_listed_flag_await_a_task() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    let at = "2026-12-05T10:00:00Z";
    judgement(
        &c,
        "2612.00009",
        "netstack",
        MODEL,
        &netstack_hash(&profiles),
        "weak",
        &["a"],
        at,
    );
    judgement(
        &c,
        "2612.00009",
        "netstack",
        MODEL,
        "0000000000000000",
        "strong",
        &["a"],
        at,
    );
    c.execute(
        "INSERT INTO digested (paper_id, profile, verdict, digest)
         VALUES ('2612.00009', 'netstack', 'weak', '2026-12-03')",
        [],
    )
    .unwrap();
    drop(c);
    assert_eq!(awaiting(&db, &profiles, POST_FROM, "2026-12-02"), 0);
    let server =
        Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, Some(POST_FROM)))).unwrap();
    let (_, html) = get(&server, "/day/2026-12-02");
    assert_eq!(flags(&html), [("2612.00009".into(), "netstack".into())]);
}

/// A task created for a weak flag that is now strong is one `match post`
/// would raise, not one the flag awaits.
#[test]
fn a_flag_to_raise_awaits_no_task() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    let hash = netstack_hash(&profiles);
    let at = "2026-12-05T10:00:00Z";
    paper(
        &c,
        "2612.00010",
        "2026-12-02T04:00:00Z",
        "No task yet",
        false,
        true,
    );
    for id in ["2612.00009", "2612.00010"] {
        judgement(&c, id, "netstack", MODEL, &hash, "strong", &["a"], at);
    }
    c.execute(
        "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
         VALUES ('2612.00009', 'netstack', 'PK-9', 'flag', 'weak', ?1, ?2)",
        params![hash, at],
    )
    .unwrap();
    drop(c);
    // Only the paper with no posted row.
    assert_eq!(awaiting(&db, &profiles, POST_FROM, "2026-12-02"), 1);
}

/// A pair reported before post_from, at its verdict or a stronger one,
/// awaits no task: match post would not post it. netstack p5 (weak, digested
/// weak) is one; p3 (strong, digested weak) is not, and p2 was never
/// digested.
#[test]
fn flags_reported_before_post_from_await_no_task() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    assert_eq!(awaiting(&db, &profiles, "2026-12-05", "2026-12-01"), 2);
    let server = Server::start_with(
        &db,
        "127.0.0.1:0",
        Some(portal(&profiles, Some("2026-12-05"))),
    )
    .unwrap();
    let (_, html) = get(&server, "/?until=2026-12-01");
    assert!(html.contains("dated before 2026-12-05"), "{html}");
}

/// `match post` creates no task before post_from, so nothing awaits one.
#[test]
fn no_flag_awaits_a_task_before_post_from() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    assert_eq!(awaiting(&db, &profiles, "9999-01-01", "2026-12-01"), 0);
}

/// Dates near chrono's limits answer 400, and the workers keep answering
/// after them. Before the fix each of these panicked one of serve's four
/// worker threads, so after four of them serve answered nothing.
#[test]
fn extreme_dates_answer_400_and_serve_keeps_answering() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path());
    let bad = [
        "/?until=+262142-12-31",
        "/?until=-262143-01-01",
        "/?weeks=13&until=-262143-01-05",
        "/?weeks=156&until=+262142-12-31",
        "/day/+262142-12-31",
        "/day/-262143-01-01",
        "/?until=10000-01-01",
    ];
    // Twice over, so every one of the four workers sees one if they panic.
    let mut answers = Vec::new();
    for path in bad.iter().chain(bad.iter()) {
        answers.push((path, get(&server, path)));
    }
    // A worker that died leaves its share of requests unanswered, so wait
    // a bounded time rather than forever. Checked before the statuses so
    // that a failure here shows the workers died.
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    for _ in 0..8 {
        for path in ["/", "/stream"] {
            let r = client
                .get(format!("http://{}{path}", server.addr()))
                .send()
                .unwrap_or_else(|e| panic!("{path} after the bad dates: {e}"));
            assert_eq!(r.status().as_u16(), 200, "{path}");
        }
    }
    for (path, (status, html)) in answers {
        assert_eq!(status, 400, "{path}: {html}");
    }
}

/// A set fetched for a few days decides only the days it covers, and a
/// set with no final day is left out, so neither holds the other days at
/// pending.
#[test]
fn harvest_state_with_several_sets() {
    let dir = tempfile::tempdir().unwrap();
    let (db, profiles) = setup(dir.path());
    let c = Connection::open(&db).unwrap();
    // math: one incomplete harvest of 12-03, never final.
    c.execute(
        "INSERT INTO harvests (set_spec, day, records, as_of, attempts, attempted_at)
         VALUES ('math', '2026-12-03', 0, NULL, 1, '2026-12-03T00:00:00Z')",
        [],
    )
    .unwrap();
    // physics: 12-20 only, final.
    c.execute(
        "INSERT INTO harvests (set_spec, day, records, as_of, attempts, attempted_at)
         VALUES ('physics', '2026-12-20', 5, '2026-12-25T00:00:00Z', 1, '2026-12-25T00:00:00Z')",
        [],
    )
    .unwrap();
    drop(c);
    let server =
        Server::start_with(&db, "127.0.0.1:0", Some(portal(&profiles, Some(POST_FROM)))).unwrap();
    let html = page(&server, "/?until=2026-12-17&weeks=3");
    let day = |d: &str| cell(&html, "papers", d).2;
    assert!(day("2026-12-01").ends_with("harvest final"), "{html}");
    assert!(
        day("2026-12-02").ends_with("harvest pending (3 of 4 days final)"),
        "{html}"
    );
    // Covered by physics alone: 1 of 12-17..12-20 final.
    assert!(
        day("2026-12-17").ends_with("harvest pending (1 of 4 days final)"),
        "{html}"
    );
}
