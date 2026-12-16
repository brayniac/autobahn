//! The papers page of `researcher serve`: `/papers` lists stored papers,
//! newest submission first, with each one's verdicts, and searches them by
//! title, author, category and submission date ([`PapersQuery`]).
//! Server-side HTML from the read-only database, like [`crate::portal`],
//! which routes to it. Titles link to arXiv; PDFs are not served.
//!
//! Title and author words are matched with `LIKE '%word%'`, which reads
//! every paper in the category and date range when few match. On a
//! database of 1.08M papers that is under a second (the README has the
//! measurements), so there is no full-text index. The page gives no count
//! of matches: counting would read every paper on every request.

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use rusqlite::{ToSql, params, params_from_iter};
use std::collections::HashMap;
use std::fmt::Write as _;

use crate::db::Db;
use crate::judge::Prompt;
use crate::portal::{PageContext, Portal, context, current, decode, encode, esc, head, parse_day};

/// Papers on one page.
pub const PAGE_PAPERS: usize = 50;
/// The longest title or author search, in bytes.
pub const MAX_SEARCH: usize = 200;

/// The query of a `/papers` request. A parameter left out, or given blank,
/// is None and filters nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PapersQuery {
    /// Words that must each be in the title, in any order, anywhere in a
    /// word. Case is ignored for ASCII letters only, as `LIKE` does.
    pub title: Option<String>,
    /// As `title`, for the authors.
    pub author: Option<String>,
    /// A category the paper is in, primary or not. Case is ignored.
    pub category: Option<String>,
    /// First and last submission day (v1, UTC), both included.
    pub since: Option<NaiveDate>,
    pub until: Option<NaiveDate>,
    /// From 1.
    pub page: Option<usize>,
}

impl PapersQuery {
    /// The link to `/papers` with these parameters. Not escaped for HTML.
    fn href(&self) -> String {
        let pairs = [
            ("title", self.title.clone()),
            ("author", self.author.clone()),
            ("category", self.category.clone()),
            ("since", self.since.map(|d| d.to_string())),
            ("until", self.until.map(|d| d.to_string())),
            ("page", self.page.map(|p| p.to_string())),
        ];
        let q: Vec<String> = pairs
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={}", encode(v))))
            .collect();
        if q.is_empty() {
            "/papers".to_string()
        } else {
            format!("/papers?{}", q.join("&"))
        }
    }
}

/// Parse the query string of a `/papers` request.
pub fn parse_query(query: &str) -> Result<PapersQuery> {
    let mut q = PapersQuery::default();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode(k)?;
        let v = decode(v)?;
        let v = v.trim();
        let set = (!v.is_empty()).then_some(v);
        match k.as_str() {
            "title" | "author" => {
                if v.len() > MAX_SEARCH {
                    bail!("{k} must be at most {MAX_SEARCH} bytes");
                }
                let v = set.map(str::to_string);
                if k == "title" {
                    q.title = v;
                } else {
                    q.author = v;
                }
            }
            "category" => q.category = set.map(str::to_string),
            "since" => q.since = set.map(parse_day).transpose()?,
            "until" => q.until = set.map(parse_day).transpose()?,
            "page" => {
                q.page = set
                    .map(|s| {
                        s.parse()
                            .ok()
                            .filter(|p| *p >= 1)
                            .with_context(|| format!("page must be a whole number from 1: {s:?}"))
                    })
                    .transpose()?
            }
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    Ok(q)
}

/// The `LIKE ... ESCAPE '\'` pattern for text containing `word`.
fn like(word: &str) -> String {
    let mut out = String::from("%");
    for c in word.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

struct Paper {
    id: String,
    submitted: String,
    title: String,
    authors: String,
    abstract_text: String,
    primary: String,
    /// The other categories.
    others: Vec<String>,
    verdicts: Vec<Verdict>,
}

struct Verdict {
    profile: String,
    verdict: String,
    /// The mechanism sentence, or the reason for verdicts stored before it
    /// was asked for.
    summary: String,
}

/// Every category a paper is in. Each step seeks the next one in the
/// index, so this does not read the whole of `paper_categories`.
fn categories(db: &Db) -> Result<Vec<String>> {
    let mut stmt = db.conn.prepare_cached(
        "WITH RECURSIVE t (c) AS (
             SELECT min(category) FROM paper_categories
             UNION ALL
             SELECT (SELECT min(category) FROM paper_categories WHERE category > t.c)
             FROM t WHERE t.c IS NOT NULL)
         SELECT c FROM t WHERE c IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One page of the papers that match `q`, newest first, and whether more
/// follow. Deleted papers and papers with no title are left out.
/// `category` is `q.category` as the database spells it.
fn search(db: &Db, q: &PapersQuery, category: Option<&str>) -> Result<(Vec<Paper>, bool)> {
    let mut sql = String::from(
        "SELECT p.id, coalesce(p.submitted, ''), p.title, coalesce(p.authors, ''),
                coalesce(p.abstract, ''), coalesce(p.primary_category, '')
         FROM papers p WHERE p.title IS NOT NULL",
    );
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    for (column, words) in [("title", &q.title), ("authors", &q.author)] {
        for word in words.iter().flat_map(|w| w.split_whitespace()) {
            let _ = write!(sql, " AND p.{column} LIKE ? ESCAPE '\\'");
            args.push(Box::new(like(word)));
        }
    }
    if let Some(c) = category {
        sql.push_str(" AND p.id IN (SELECT paper_id FROM paper_categories WHERE category = ?)");
        args.push(Box::new(c.to_string()));
    }
    if let Some(d) = q.since {
        sql.push_str(" AND p.submitted >= ?");
        args.push(Box::new(d.to_string()));
    }
    if let Some(d) = q.until {
        // '~' sorts after the 'T' that follows the date in `submitted`.
        sql.push_str(" AND p.submitted < ?");
        args.push(Box::new(format!("{d}~")));
    }
    sql.push_str(" AND p.deleted = 0 ORDER BY p.submitted DESC, p.id DESC LIMIT ? OFFSET ?");
    args.push(Box::new(PAGE_PAPERS as i64 + 1));
    let skip = (q.page.unwrap_or(1) - 1).saturating_mul(PAGE_PAPERS);
    args.push(Box::new(i64::try_from(skip).unwrap_or(i64::MAX)));
    let mut stmt = db.conn.prepare_cached(&sql)?;
    let mut papers = stmt
        .query_map(params_from_iter(args), |r| {
            Ok(Paper {
                id: r.get(0)?,
                submitted: r.get(1)?,
                title: r.get(2)?,
                authors: r.get(3)?,
                abstract_text: r.get(4)?,
                primary: r.get(5)?,
                others: Vec::new(),
                verdicts: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = papers.len() > PAGE_PAPERS;
    papers.truncate(PAGE_PAPERS);
    Ok((papers, more))
}

/// Fill in each paper's other categories, and its verdicts from `model`
/// under the current prompts.
fn fill(db: &Db, papers: &mut [Paper], model: &str, prompts: &[Prompt]) -> Result<()> {
    let current = current(prompts);
    let mut cats = db.conn.prepare_cached(
        "SELECT category FROM paper_categories WHERE paper_id = ?1 ORDER BY category",
    )?;
    let mut verdicts = db.conn.prepare_cached(
        "SELECT profile, prompt, verdict, coalesce(mechanism, reason)
         FROM judgements WHERE paper_id = ?1 AND model = ?2 ORDER BY profile",
    )?;
    for p in papers {
        for c in cats.query_map(params![p.id], |r| r.get::<_, String>(0))? {
            let c = c?;
            if c != p.primary {
                p.others.push(c);
            }
        }
        let rows = verdicts.query_map(params![p.id, model], |r| {
            Ok((
                r.get::<_, String>(1)?,
                Verdict {
                    profile: r.get(0)?,
                    verdict: r.get(2)?,
                    summary: r.get(3)?,
                },
            ))
        })?;
        for row in rows {
            let (prompt, v) = row?;
            if current.get(v.profile.as_str()) == Some(&prompt.as_str()) {
                p.verdicts.push(v);
            }
        }
    }
    Ok(())
}

/// Render the page `q` asks for.
pub(crate) fn page(db: &Db, portal: &Portal, q: &PapersQuery) -> Result<String> {
    let PageContext { model, prompts, .. } = context(portal)?;
    let all = categories(db)?;
    let category = q
        .category
        .as_ref()
        .map(|c| all.iter().find(|a| a.eq_ignore_ascii_case(c)));
    let (mut papers, more) = match category {
        // No paper is in the category asked for.
        Some(None) => (Vec::new(), false),
        _ => search(db, q, category.flatten().map(String::as_str))?,
    };
    fill(db, &mut papers, model, &prompts)?;

    let mut h = head("researcher: papers", false);
    let _ = write!(
        h,
        "<p><a href=\"/\">Progress</a></p>\n<h1>Papers</h1>\n\
         <p class=meta>Newest submission (v1, UTC) first. Verdicts are those of model {} \
         under the current prompts of {} profiles.</p>\n",
        esc(model),
        prompts.len()
    );
    form(&mut h, q, &all);
    let page = q.page.unwrap_or(1);
    if papers.is_empty() {
        h.push_str(if matches!(category, Some(None)) {
            "<p class=count>No stored paper is in that category.</p>\n"
        } else if page > 1 {
            "<p class=count>No papers on this page.</p>\n"
        } else {
            "<p class=count>No papers match.</p>\n"
        });
    }
    h.push_str("<ul class=papers>\n");
    for p in &papers {
        item(&mut h, p, &prompts);
    }
    h.push_str("</ul>\n");
    if page > 1 || more {
        h.push_str("<nav class=pages>");
        let link = |n: usize| {
            let q = PapersQuery {
                page: (n > 1).then_some(n),
                ..q.clone()
            };
            esc(&q.href())
        };
        if page > 1 {
            let _ = write!(h, "<a rel=prev href=\"{}\">Previous</a> ", link(page - 1));
        }
        let _ = write!(h, "Page {page}");
        if more {
            let _ = write!(h, " <a rel=next href=\"{}\">Next</a>", link(page + 1));
        }
        h.push_str("</nav>\n");
    }
    h.push_str("</body>\n</html>\n");
    Ok(h)
}

/// The search form: a plain GET form. A new search starts at page 1.
fn form(h: &mut String, q: &PapersQuery, categories: &[String]) {
    h.push_str("<form class=filters method=get action=\"/papers\">\n");
    let day = |d: Option<NaiveDate>| d.map(|d| d.to_string()).unwrap_or_default();
    let text = |s: &Option<String>| s.clone().unwrap_or_default();
    for (label, name, attrs, value) in [
        ("Title", "title", "type=search", text(&q.title)),
        ("Author", "author", "type=search", text(&q.author)),
        (
            "Category",
            "category",
            "list=categories size=12",
            text(&q.category),
        ),
        ("From", "since", "type=date", day(q.since)),
        ("To", "until", "type=date", day(q.until)),
    ] {
        let _ = writeln!(
            h,
            "<label>{label} <input {attrs} name={name} value=\"{}\"></label>",
            esc(&value)
        );
    }
    h.push_str("<datalist id=categories>");
    for c in categories {
        let _ = write!(h, "<option value=\"{}\">", esc(c));
    }
    h.push_str(
        "</datalist>\n<button type=submit>Search</button>\n<a href=\"/papers\">Clear</a>\n</form>\n",
    );
}

fn item(h: &mut String, p: &Paper, prompts: &[Prompt]) {
    let _ = write!(
        h,
        "<li class=paper data-paper=\"{id}\"><a href=\"https://arxiv.org/abs/{id}\">{title}</a><br>\n\
         <span class=authors>{authors}</span><br>\n\
         <span class=meta>{id} · {day} · <b>{primary}</b>{others}</span>\n",
        id = esc(&p.id),
        title = esc(&p.title),
        authors = esc(&p.authors),
        day = esc(p.submitted.get(..10).unwrap_or(&p.submitted)),
        primary = esc(&p.primary),
        others = p
            .others
            .iter()
            .map(|c| format!(" {}", esc(c)))
            .collect::<String>(),
    );
    if !p.abstract_text.is_empty() {
        let _ = writeln!(
            h,
            "<details><summary class=meta>Abstract</summary>{}</details>",
            esc(&p.abstract_text)
        );
    }
    h.push_str("<ul class=verdicts>\n");
    // Strong, then weak, each with its summary; the rest on one line.
    for verdict in ["strong", "weak"] {
        for v in p.verdicts.iter().filter(|v| v.verdict == verdict) {
            let _ = writeln!(
                h,
                "<li class=\"verdict {verdict}\" data-profile=\"{profile}\">{verdict} for \
                 <b>{profile}</b>: <span class=summary>{}</span></li>",
                esc(&v.summary),
                profile = esc(&v.profile),
            );
        }
    }
    let by_profile: HashMap<&str, &str> = p
        .verdicts
        .iter()
        .map(|v| (v.profile.as_str(), v.verdict.as_str()))
        .collect();
    let mut none = Vec::new();
    let mut unjudged = Vec::new();
    for prompt in prompts {
        match by_profile.get(prompt.profile.as_str()) {
            Some(&("strong" | "weak")) => {}
            Some(_) => none.push(prompt.profile.as_str()),
            None => unjudged.push(prompt.profile.as_str()),
        }
    }
    for (class, label, names) in [
        ("none", "none for", none),
        ("unjudged", "not judged for", unjudged),
    ] {
        if names.len() == prompts.len() && class == "unjudged" {
            h.push_str("<li class=\"unjudged meta\">not judged</li>\n");
        } else if !names.is_empty() {
            let _ = writeln!(
                h,
                "<li class=\"{class} meta\">{label} {}</li>",
                esc(&names.join(", "))
            );
        }
    }
    h.push_str("</ul></li>\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_parses_and_links_back() {
        let q = parse_query(
            "title=graph+100%25&author=O%27Neil&category=cs.LG&since=2026-12-01&until=2026-12-02&page=3",
        )
        .unwrap();
        assert_eq!(q.title.as_deref(), Some("graph 100%"));
        assert_eq!(q.author.as_deref(), Some("O'Neil"));
        assert_eq!(q.page, Some(3));
        let href = q.href();
        assert_eq!(
            parse_query(href.strip_prefix("/papers?").unwrap()).unwrap(),
            q
        );
        // A form sends every field, empty when not filled in.
        let empty = parse_query("title=&author=+&category=&since=&until=&page=").unwrap();
        assert_eq!(empty, PapersQuery::default());
        assert_eq!(empty.href(), "/papers");
    }

    #[test]
    fn bad_queries_are_rejected() {
        let long = format!("title={}", "a".repeat(MAX_SEARCH + 1));
        for q in ["page=0", "page=x", "since=yesterday", "foo=1", &long] {
            assert!(parse_query(q).is_err(), "{q}");
        }
    }

    #[test]
    fn like_escapes_wildcards() {
        assert_eq!(like(r"a_b%\"), r"%a\_b\%\\%");
    }
}
