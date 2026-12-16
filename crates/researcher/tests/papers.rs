//! The papers page (`/papers`) of `serve` on a scratch database.

use researcher::db::Db;
use researcher::judge;
use researcher::papers::PAGE_PAPERS;
use researcher::portal::Portal;
use researcher::stream::Server;
use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};

const MODEL: &str = "test/model";

struct Fixture {
    server: Server,
    conn: Connection,
    _dir: tempfile::TempDir,
}

fn paper(c: &Connection, id: &str, submitted: &str, title: &str, authors: &str, cats: &[&str]) {
    c.execute(
        "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                             abstract, harvested_at)
         VALUES (?1, '2026-12-05', ?2, ?3, ?4, ?5, 'Abstract of <it>.', '2026-12-05T00:00:00Z')",
        params![id, submitted, cats[0], title, authors],
    )
    .unwrap();
    for (i, cat) in cats.iter().enumerate() {
        c.execute(
            "INSERT INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
            params![id, cat, i == 0],
        )
        .unwrap();
    }
}

fn judgement(c: &Connection, id: &str, profile: &str, model: &str, prompt: &str, verdict: &str) {
    c.execute(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                 secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, '[]', 'r', 1.0, '2026-12-05T00:00:00Z', ?6)",
        params![
            id,
            profile,
            model,
            prompt,
            verdict,
            format!("{model} says <{verdict}>")
        ],
    )
    .unwrap();
}

/// Four listed papers, a deleted one, and the example profiles netstack and
/// valuecache. Submission order is neither id order nor insertion order.
fn setup() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let profiles: PathBuf = dir.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    for name in ["netstack", "valuecache"] {
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("profiles/examples/{name}.toml")),
            profiles.join(format!("{name}.toml")),
        )
        .unwrap();
    }
    let prompts = judge::load_prompts(&profiles, &[]).unwrap();
    let hash = |name: &str| &prompts.iter().find(|p| p.profile == name).unwrap().hash;
    let path = dir.path().join("r.db");
    drop(Db::open(&path).unwrap());
    let c = Connection::open(&path).unwrap();
    paper(
        &c,
        "2612.00003",
        "2026-12-01T09:00:00Z",
        "Sparse Attention for Long Documents",
        "Ada Byron and Wei Chen",
        &["cs.CL", "cs.LG"],
    );
    paper(
        &c,
        "2612.00001",
        "2026-12-03T23:59:59Z",
        "Kernel Bypass <Networking> at 100% Load",
        "Ada Jones",
        &["cs.NI"],
    );
    paper(
        &c,
        "2612.00002",
        "2026-12-02T00:00:00Z",
        "Caching 1000 Documents",
        "Wei Byron",
        &["cs.DB"],
    );
    paper(
        &c,
        "math/0601001",
        "2006-01-01T00:00:00Z",
        "Percolation",
        "M. Puljic",
        &["math-ph"],
    );
    paper(
        &c,
        "2612.00009",
        "2026-12-04T00:00:00Z",
        "Deleted Documents",
        "Ada Byron",
        &["cs.CL"],
    );
    c.execute("UPDATE papers SET deleted = 1 WHERE id = '2612.00009'", [])
        .unwrap();
    judgement(
        &c,
        "2612.00001",
        "netstack",
        MODEL,
        hash("netstack"),
        "strong",
    );
    judgement(
        &c,
        "2612.00001",
        "valuecache",
        MODEL,
        hash("valuecache"),
        "none",
    );
    judgement(
        &c,
        "2612.00002",
        "valuecache",
        MODEL,
        hash("valuecache"),
        "weak",
    );
    // Not shown: an old prompt, and another model.
    judgement(&c, "2612.00003", "netstack", MODEL, "old", "strong");
    judgement(
        &c,
        "2612.00003",
        "valuecache",
        "other/model",
        hash("valuecache"),
        "strong",
    );
    let portal = Portal {
        profiles,
        model: Some(MODEL.into()),
        post_from: None,
        autobahn_url: None,
    };
    let server = Server::start_with(&path, "127.0.0.1:0", Some(portal)).unwrap();
    Fixture {
        server,
        conn: c,
        _dir: dir,
    }
}

impl Fixture {
    fn get(&self, path: &str) -> (u16, String) {
        let r = reqwest::blocking::get(format!("http://{}{path}", self.server.addr())).unwrap();
        (r.status().as_u16(), r.text().unwrap())
    }

    fn page(&self, path: &str) -> String {
        let (status, html) = self.get(path);
        assert_eq!(status, 200, "{path}: {html}");
        html
    }

    /// The ids `path` lists, in page order.
    fn ids(&self, path: &str) -> Vec<String> {
        ids(&self.page(path))
    }
}

fn ids(html: &str) -> Vec<String> {
    html.split("<li class=paper data-paper=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().to_string())
        .collect()
}

/// The part of the page for one paper.
fn entry<'a>(html: &'a str, id: &str) -> &'a str {
    html.split("<li class=paper data-paper=\"")
        .find(|s| s.starts_with(&format!("{id}\"")))
        .unwrap_or_else(|| panic!("no {id} in {html}"))
}

#[test]
fn lists_papers_newest_first() {
    let f = setup();
    let html = f.page("/papers");
    assert_eq!(
        ids(&html),
        ["2612.00001", "2612.00002", "2612.00003", "math/0601001"]
    );
    let e = entry(&html, "2612.00001");
    assert!(
        e.contains(
            "<a href=\"https://arxiv.org/abs/2612.00001\">Kernel Bypass \
             &lt;Networking&gt; at 100% Load</a>"
        ),
        "{e}"
    );
    assert!(e.contains("Ada Jones") && e.contains("2026-12-03") && e.contains("cs.NI"));
    assert!(e.contains("Abstract of &lt;it&gt;."), "{e}");
    assert!(entry(&html, "2612.00003").contains("<b>cs.CL</b> cs.LG"));
    assert!(html.contains("https://arxiv.org/abs/math/0601001"));
    assert!(!html.contains("rel=next"), "{html}");
    assert!(f.page("/").contains("href=\"/papers\""));
}

#[test]
fn finds_a_paper_by_a_word_in_its_title() {
    let f = setup();
    assert_eq!(f.ids("/papers?title=attention"), ["2612.00003"]);
    assert_eq!(
        f.ids("/papers?title=documents"),
        ["2612.00002", "2612.00003"]
    );
    // Every word must match, in any order.
    assert_eq!(f.ids("/papers?title=documents+sparse"), ["2612.00003"]);
    // LIKE's wildcards are plain characters: "1000" does not match "100%".
    assert_eq!(f.ids("/papers?title=100%25"), ["2612.00001"]);
    let html = f.page("/papers?title=%22%3Cnosuch");
    assert!(ids(&html).is_empty() && html.contains("No papers match."));
    assert!(html.contains("value=\"&quot;&lt;nosuch\""), "{html}");
}

#[test]
fn searches_by_author_category_and_date() {
    let f = setup();
    assert_eq!(f.ids("/papers?author=byron"), ["2612.00002", "2612.00003"]);
    assert_eq!(f.ids("/papers?author=byron&title=sparse"), ["2612.00003"]);
    // A category that is not the paper's primary one, in any case.
    assert_eq!(f.ids("/papers?category=CS.lg"), ["2612.00003"]);
    let html = f.page("/papers?category=cs.ZZ");
    assert!(ids(&html).is_empty() && html.contains("No stored paper is in that category"));
    // Both days are included, to their last second.
    assert_eq!(
        f.ids("/papers?since=2026-12-02&until=2026-12-03"),
        ["2612.00001", "2612.00002"]
    );
    assert_eq!(f.ids("/papers?until=2026-11-30"), ["math/0601001"]);
    assert_eq!(f.ids("/papers?until=9999-12-31").len(), 4);
}

#[test]
fn shows_each_papers_verdicts() {
    let f = setup();
    let html = f.page("/papers");
    let e = entry(&html, "2612.00001");
    assert!(
        e.contains(
            "<li class=\"verdict strong\" data-profile=\"netstack\">strong for \
             <b>netstack</b>: <span class=summary>test/model says &lt;strong&gt;</span>"
        ),
        "{e}"
    );
    assert!(e.contains("none for valuecache"), "{e}");
    let e = entry(&html, "2612.00002");
    assert!(e.contains("weak for <b>valuecache</b>"), "{e}");
    assert!(e.contains("not judged for netstack"), "{e}");
    let e = entry(&html, "2612.00003");
    assert!(
        !e.contains("class=\"verdict") && e.contains(">not judged<"),
        "{e}"
    );
}

#[test]
fn pages_keep_the_search() {
    let f = setup();
    for i in 0..PAGE_PAPERS + 1 {
        paper(
            &f.conn,
            &format!("2511.{i:05}"),
            "2025-11-01T00:00:00Z",
            "Filler",
            "A & B",
            &["cs.OS"],
        );
    }
    let first = f.page("/papers?title=filler&author=%26");
    assert_eq!(ids(&first).len(), PAGE_PAPERS);
    let next = first
        .split("<a rel=next href=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or_else(|| panic!("no next link in {first}"))
        .replace("&amp;", "&");
    assert_eq!(next, "/papers?title=filler&author=%26&page=2");
    let second = f.page(&next);
    assert_eq!(ids(&second), ["2511.00000"]);
    assert!(second.contains("rel=prev") && !second.contains("rel=next"));
    assert!(f.ids(&format!("/papers?page={}", usize::MAX)).is_empty());
}

#[test]
fn bad_parameters_answer_400() {
    let f = setup();
    for q in ["page=0", "since=soon", "nope=1", "title=%zz"] {
        assert_eq!(f.get(&format!("/papers?{q}")).0, 400, "{q}");
    }
}

#[test]
fn edge_cases_untitled_exact_page_fallback_and_no_model() {
    let f = setup();
    // Untitled paper is omitted.
    f.conn
        .execute(
            "INSERT INTO papers (id, datestamp, submitted, primary_category, title, authors,
                                 abstract, harvested_at)
             VALUES ('2612.00099', '2026-12-05', '2026-12-05T00:00:00Z', 'cs.OS', NULL, 'Anon',
                     'Abstract.', '2026-12-05T00:00:00Z')",
            [],
        )
        .unwrap();
    assert!(!f.ids("/papers").contains(&"2612.00099".to_string()));

    // Verdict with NULL mechanism falls back to reason.
    f.conn
        .execute(
            "UPDATE judgements SET mechanism = NULL, reason = 'fallback <reason>'
             WHERE paper_id = '2612.00002' AND profile = 'valuecache'",
            [],
        )
        .unwrap();
    let html = f.page("/papers");
    let e = entry(&html, "2612.00002");
    assert!(
        e.contains("<span class=summary>fallback &lt;reason&gt;</span>"),
        "{e}"
    );

    // Exact multiple of PAGE_PAPERS has no rel=next link.
    for i in 0..PAGE_PAPERS {
        paper(
            &f.conn,
            &format!("2510.{i:05}"),
            "2025-10-01T00:00:00Z",
            "ExactBoundary",
            "Author",
            &["cs.OS"],
        );
    }
    let exact = f.page("/papers?title=exactboundary");
    assert_eq!(ids(&exact).len(), PAGE_PAPERS);
    assert!(!exact.contains("rel=next"), "{exact}");

    // Without a model, /papers answers 503.
    let dir = tempfile::tempdir().unwrap();
    let profiles = dir.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    let path = dir.path().join("r.db");
    drop(Db::open(&path).unwrap());
    let server = Server::start_with(
        &path,
        "127.0.0.1:0",
        Some(Portal {
            profiles,
            model: None,
            post_from: None,
            autobahn_url: None,
        }),
    )
    .unwrap();
    let status = reqwest::blocking::get(format!("http://{}/papers", server.addr()))
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(status, 503);
}
