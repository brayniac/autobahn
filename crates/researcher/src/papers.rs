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
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use crate::db::Db;
use crate::portal::{
    LoadedProfile, Portal, ProfileInfo, context, current_prompts, decode, encode, esc, head,
    parse_day,
};

/// Papers on one page.
pub const PAGE_PAPERS: usize = 50;
/// Maximum `page_size` honoured by `/api/v1/papers`.
pub const MAX_API_PAGE_PAPERS: usize = 100;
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

/// Options for [`papers_data`].
#[derive(Debug, Clone)]
pub(crate) struct PapersOptions {
    pub(crate) query: PapersQuery,
    pub(crate) page_size: usize,
    pub(crate) include_categories: bool,
    pub(crate) exclude_projects: BTreeSet<String>,
    pub(crate) include_task_refs: bool,
}

/// One flagged (`strong` or `weak`) verdict on a paper.
#[derive(Debug, Clone)]
pub(crate) struct PaperVerdict {
    pub(crate) profile: String,
    /// The profile's configured `[autobahn]` key, or `None`.
    pub(crate) project: Option<String>,
    pub(crate) verdict: String,
    /// The mechanism sentence, or the reason for verdicts stored before it
    /// was asked for.
    pub(crate) summary: String,
    pub(crate) task_ref: Option<String>,
}

/// One paper item shared between HTML `/papers` and `GET /api/v1/papers`.
#[derive(Debug, Clone)]
pub(crate) struct PaperItem {
    pub(crate) id: String,
    pub(crate) submitted: String,
    pub(crate) submitted_day: String,
    pub(crate) title: String,
    pub(crate) authors: String,
    pub(crate) abstract_text: String,
    pub(crate) primary_category: String,
    /// The other categories.
    pub(crate) other_categories: Vec<String>,
    /// Flagged (`strong`, then `weak`) verdicts under current prompts of visible profiles.
    pub(crate) verdicts: Vec<PaperVerdict>,
    /// Visible profiles whose current-prompt verdict is `none`.
    pub(crate) none_profiles: Vec<String>,
    /// Visible profiles with no current-prompt verdict for this paper.
    pub(crate) unjudged_profiles: Vec<String>,
}

/// Structured papers page data shared between HTML `/papers` and `GET /api/v1/papers`.
#[derive(Debug, Clone)]
pub(crate) struct PapersData {
    pub(crate) model: String,
    pub(crate) profiles: Vec<ProfileInfo>,
    pub(crate) categories: Vec<String>,
    pub(crate) category_matched: bool,
    pub(crate) page: usize,
    pub(crate) page_size: usize,
    pub(crate) has_more: bool,
    pub(crate) items: Vec<PaperItem>,
}

struct RawVerdict {
    profile: String,
    verdict: String,
    summary: String,
}

/// Every category a paper is in. Each step seeks the next one in the
/// index, so this does not read the whole of `paper_categories`.
pub(crate) fn categories(db: &Db) -> Result<Vec<String>> {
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
fn search(
    db: &Db,
    q: &PapersQuery,
    category: Option<&str>,
    page_size: usize,
) -> Result<(Vec<PaperItem>, bool)> {
    let page_size = page_size.max(1);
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
    args.push(Box::new(page_size as i64 + 1));
    let skip = (q.page.unwrap_or(1) - 1).saturating_mul(page_size);
    args.push(Box::new(i64::try_from(skip).unwrap_or(i64::MAX)));
    let mut stmt = db.conn.prepare_cached(&sql)?;
    let mut papers = stmt
        .query_map(params_from_iter(args), |r| {
            let submitted: String = r.get(1)?;
            let submitted_day = submitted.get(..10).unwrap_or(&submitted).to_string();
            Ok(PaperItem {
                id: r.get(0)?,
                submitted,
                submitted_day,
                title: r.get(2)?,
                authors: r.get(3)?,
                abstract_text: r.get(4)?,
                primary_category: r.get(5)?,
                other_categories: Vec::new(),
                verdicts: Vec::new(),
                none_profiles: Vec::new(),
                unjudged_profiles: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = papers.len() > page_size;
    papers.truncate(page_size);
    Ok((papers, more))
}

/// Batch lookup of posted task refs for a page of papers (`IN (paper_ids)`).
fn posted_task_refs(db: &Db, papers: &[PaperItem]) -> Result<HashMap<(String, String), String>> {
    if papers.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; papers.len()].join(", ");
    let sql = format!(
        "SELECT paper_id, profile, task_ref
         FROM posted
         WHERE paper_id IN ({placeholders}) AND task_ref IS NOT NULL"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let ids = papers.iter().map(|p| p.id.as_str());
    let rows = stmt.query_map(params_from_iter(ids), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (paper_id, profile, task_ref) = row?;
        out.insert((paper_id, profile), task_ref);
    }
    Ok(out)
}

/// Fill in each paper's other categories, current-prompt verdicts across
/// visible `profiles`, and (when requested) posted task refs.
fn fill(
    db: &Db,
    papers: &mut [PaperItem],
    model: &str,
    profiles: &[LoadedProfile],
    include_task_refs: bool,
) -> Result<()> {
    let current = current_prompts(profiles);
    let projects: HashMap<&str, Option<&str>> = profiles
        .iter()
        .map(|p| (p.prompt.profile.as_str(), p.project.as_deref()))
        .collect();
    let task_refs = if include_task_refs && !profiles.is_empty() {
        posted_task_refs(db, papers)?
    } else {
        HashMap::new()
    };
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
            if c != p.primary_category {
                p.other_categories.push(c);
            }
        }
        if profiles.is_empty() {
            continue;
        }
        let rows = verdicts.query_map(params![p.id, model], |r| {
            Ok((
                r.get::<_, String>(1)?,
                RawVerdict {
                    profile: r.get(0)?,
                    verdict: r.get(2)?,
                    summary: r.get(3)?,
                },
            ))
        })?;
        let mut raw = Vec::new();
        for row in rows {
            let (prompt, v) = row?;
            if current.get(v.profile.as_str()) == Some(&prompt.as_str()) {
                raw.push(v);
            }
        }
        for verdict in ["strong", "weak"] {
            for v in raw.iter().filter(|v| v.verdict == verdict) {
                let project = projects
                    .get(v.profile.as_str())
                    .and_then(|k| k.map(str::to_string));
                let task_ref = task_refs.get(&(p.id.clone(), v.profile.clone())).cloned();
                p.verdicts.push(PaperVerdict {
                    profile: v.profile.clone(),
                    project,
                    verdict: v.verdict.clone(),
                    summary: v.summary.clone(),
                    task_ref,
                });
            }
        }
        let by_profile: HashMap<&str, &str> = raw
            .iter()
            .map(|v| (v.profile.as_str(), v.verdict.as_str()))
            .collect();
        for lp in profiles {
            let name = lp.prompt.profile.as_str();
            match by_profile.get(name) {
                Some(&("strong" | "weak")) => {}
                Some(_) => p.none_profiles.push(name.to_string()),
                None => p.unjudged_profiles.push(name.to_string()),
            }
        }
    }
    Ok(())
}

/// Query and assemble structured papers data for both `/papers` and `/api/v1/papers`.
pub(crate) fn papers_data(db: &Db, portal: &Portal, opts: &PapersOptions) -> Result<PapersData> {
    let ctx = context(portal, &opts.exclude_projects)?;
    let (returned_categories, category_matched, canonical_cat) =
        if opts.include_categories || opts.query.category.is_some() {
            let all = categories(db)?;
            let matched = opts
                .query
                .category
                .as_ref()
                .map(|c| all.iter().find(|a| a.eq_ignore_ascii_case(c)).cloned());
            let category_matched = !matches!(matched, Some(None));
            let canonical_cat = matched.flatten();
            let returned = if opts.include_categories {
                all
            } else {
                Vec::new()
            };
            (returned, category_matched, canonical_cat)
        } else {
            (Vec::new(), true, None)
        };
    let (mut items, has_more) = if !category_matched {
        (Vec::new(), false)
    } else {
        search(db, &opts.query, canonical_cat.as_deref(), opts.page_size)?
    };
    fill(
        db,
        &mut items,
        ctx.model,
        &ctx.profiles,
        opts.include_task_refs,
    )?;
    Ok(PapersData {
        model: ctx.model.to_string(),
        profiles: ctx.profile_infos(),
        categories: returned_categories,
        category_matched,
        page: opts.query.page.unwrap_or(1),
        page_size: opts.page_size,
        has_more,
        items,
    })
}

/// Render the page `q` asks for.
pub(crate) fn page(db: &Db, portal: &Portal, q: &PapersQuery) -> Result<String> {
    let opts = PapersOptions {
        query: q.clone(),
        page_size: PAGE_PAPERS,
        include_categories: true,
        exclude_projects: BTreeSet::new(),
        include_task_refs: false,
    };
    let data = papers_data(db, portal, &opts)?;

    let mut h = head("researcher: papers", false);
    let _ = write!(
        h,
        "<p><a href=\"/\">Progress</a></p>\n<h1>Papers</h1>\n\
         <p class=meta>Newest submission (v1, UTC) first. Verdicts are those of model {} \
         under the current prompts of {} profiles.</p>\n",
        esc(&data.model),
        data.profiles.len()
    );
    form(&mut h, q, &data.categories);
    let page = data.page;
    if data.items.is_empty() {
        h.push_str(if !data.category_matched {
            "<p class=count>No stored paper is in that category.</p>\n"
        } else if page > 1 {
            "<p class=count>No papers on this page.</p>\n"
        } else {
            "<p class=count>No papers match.</p>\n"
        });
    }
    h.push_str("<ul class=papers>\n");
    for p in &data.items {
        item(&mut h, p, data.profiles.len());
    }
    h.push_str("</ul>\n");
    if page > 1 || data.has_more {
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
        if data.has_more {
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

fn item(h: &mut String, p: &PaperItem, profiles_len: usize) {
    let _ = write!(
        h,
        "<li class=paper data-paper=\"{id}\"><a href=\"https://arxiv.org/abs/{id}\">{title}</a><br>\n\
         <span class=authors>{authors}</span><br>\n\
         <span class=meta>{id} · {day} · <b>{primary}</b>{others}</span>\n",
        id = esc(&p.id),
        title = esc(&p.title),
        authors = esc(&p.authors),
        day = esc(&p.submitted_day),
        primary = esc(&p.primary_category),
        others = p
            .other_categories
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
    for v in &p.verdicts {
        let _ = writeln!(
            h,
            "<li class=\"verdict {verdict}\" data-profile=\"{profile}\">{verdict} for \
             <b>{profile}</b>: <span class=summary>{}</span></li>",
            esc(&v.summary),
            verdict = esc(&v.verdict),
            profile = esc(&v.profile),
        );
    }
    for (class, label, names) in [
        ("none", "none for", &p.none_profiles),
        ("unjudged", "not judged for", &p.unjudged_profiles),
    ] {
        if names.len() == profiles_len && class == "unjudged" {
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
