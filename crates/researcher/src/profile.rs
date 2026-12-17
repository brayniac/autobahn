//! Research profiles: one TOML file per project, describing the open
//! problems a paper could help with and the techniques already built that a
//! newer paper could improve on. Written by an agent following
//! `docs/profile-brief.md`, edited by a person, read by the matcher.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Short identifier; the file is `profiles/<name>.toml`.
    pub name: String,
    pub title: String,
    /// Repositories the profile was drafted from, by directory name.
    pub sources: Vec<String>,
    pub summary: String,
    /// arXiv categories to scan, e.g. `cs.OS`.
    pub categories: Vec<String>,
    pub problems: Vec<Problem>,
    /// Techniques already built, which a newer paper could improve on,
    /// replace or contradict.
    #[serde(default)]
    pub implementations: Vec<Implementation>,
    /// Topics that match the keywords but would not help.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Rules for this project's verdicts: what makes a paper strong, weak or
    /// none. Given to the judge after the general rules, line breaks kept.
    #[serde(default)]
    pub criteria: Option<String>,
    /// arXiv ids of papers already known to be relevant.
    #[serde(default)]
    pub seeds: Vec<String>,
    /// Key of the autobahn project that `match post` creates this profile's
    /// flags in, e.g. `SCHED`. A profile without one gets no tasks.
    #[serde(default)]
    pub autobahn: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Problem {
    pub name: String,
    /// What is open, what has been measured or ruled out, and what kind of
    /// paper would help.
    pub detail: String,
    pub keywords: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Implementation {
    pub name: String,
    /// What is built, whether it is on by default, what it was measured to
    /// do, and what kind of paper would improve on it.
    pub detail: String,
    pub keywords: Vec<String>,
    /// arXiv ids of the papers the implementation follows.
    #[serde(default)]
    pub follows: Vec<String>,
}

pub fn load(path: &Path) -> Result<Profile> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Problems with a profile that parsed. Empty means the profile is usable.
pub fn check(p: &Profile, file_stem: Option<&str>) -> Vec<String> {
    let mut errors = Vec::new();
    let mut need = |ok: bool, msg: String| {
        if !ok {
            errors.push(msg);
        }
    };
    need(
        is_name(&p.name) && p.name != RESERVED_NAME,
        name_error(&p.name),
    );
    if let Some(stem) = file_stem {
        need(
            stem == p.name,
            format!("name {:?} does not match the file name {stem:?}", p.name),
        );
    }
    need(!p.title.trim().is_empty(), "title is empty".into());
    need(!p.sources.is_empty(), "sources is empty".into());
    need(!p.summary.trim().is_empty(), "summary is empty".into());
    need(
        (3..=6).contains(&p.categories.len()),
        format!("{} categories; use 3 to 6", p.categories.len()),
    );
    for c in &p.categories {
        need(
            is_category(c),
            format!("category {c:?} is not an arXiv category (e.g. cs.OS, math.OC, quant-ph)"),
        );
    }
    need(
        (3..=6).contains(&p.problems.len()),
        format!("{} [[problems]]; use 3 to 6", p.problems.len()),
    );
    for (i, pr) in p.problems.iter().enumerate() {
        let at = format!("problems[{i}] ({:?})", pr.name);
        need(!pr.name.trim().is_empty(), format!("{at}: name is empty"));
        let words = pr.detail.split_whitespace().count();
        need(
            (40..=120).contains(&words),
            format!("{at}: detail has {words} words; use 40 to 120"),
        );
        need(
            (5..=8).contains(&pr.keywords.len()),
            format!("{at}: {} keywords; use 5 to 8", pr.keywords.len()),
        );
        need(
            pr.keywords.iter().all(|k| !k.trim().is_empty()),
            format!("{at}: empty keyword"),
        );
    }
    need(
        (2..=8).contains(&p.implementations.len()),
        format!(
            "{} [[implementations]]; use 2 to 8",
            p.implementations.len()
        ),
    );
    for (i, im) in p.implementations.iter().enumerate() {
        let at = format!("implementations[{i}] ({:?})", im.name);
        need(!im.name.trim().is_empty(), format!("{at}: name is empty"));
        let words = im.detail.split_whitespace().count();
        need(
            (30..=100).contains(&words),
            format!("{at}: detail has {words} words; use 30 to 100"),
        );
        need(
            (3..=8).contains(&im.keywords.len()),
            format!("{at}: {} keywords; use 3 to 8", im.keywords.len()),
        );
        need(
            im.keywords.iter().all(|k| !k.trim().is_empty()),
            format!("{at}: empty keyword"),
        );
        for f in &im.follows {
            need(
                is_arxiv_id(f),
                format!("{at}: follows {f:?} is not an arXiv id"),
            );
        }
    }
    if let Some(c) = &p.criteria {
        let words = c.split_whitespace().count();
        need(
            (1..=600).contains(&words),
            format!("criteria has {words} words; use 1 to 600 or leave it out"),
        );
    }
    for s in &p.seeds {
        need(
            is_arxiv_id(s),
            format!("seed {s:?} is not an arXiv id (e.g. 2612.02924 or cs/0112017)"),
        );
    }
    if let Some(key) = &p.autobahn {
        need(
            is_project_key(key),
            format!(
                "autobahn {key:?}: use an autobahn project key, uppercase letters and digits starting with a letter (e.g. SCHED)"
            ),
        );
        // `match post` labels each task `research-<name>`, and autobahn
        // labels are at most 32 characters.
        need(
            p.name.len() <= MAX_POSTED_NAME,
            format!(
                "name {:?} is {} characters; a profile with autobahn set needs at most {MAX_POSTED_NAME}, for its task label research-<name>",
                p.name,
                p.name.len()
            ),
        );
    }
    errors
}

/// Longest profile name that fits the autobahn label `research-<name>`
/// (labels are at most 32 characters).
const MAX_POSTED_NAME: usize = 32 - "research-".len();

/// An autobahn project key: an uppercase letter, then uppercase letters and
/// digits.
fn is_project_key(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

pub(crate) fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
}

/// The one well-formed name that [`check`] refuses for a profile.
///
/// `match post` gives every task it creates the label `research-flag`
/// (post.rs `FLAG_LABEL`), and a profile's own label is `research-<name>`.
/// Every task carries `research-flag`, so with a profile named `flag` every
/// task would carry another profile's label, and recovery for every other
/// profile (post.rs `find`) would skip its own lost task and create a second
/// one.
pub(crate) const RESERVED_NAME: &str = "flag";

/// Why a profile's name is rejected: the reserved one gets its own reason.
fn name_error(name: &str) -> String {
    if name == RESERVED_NAME {
        format!(
            "name {name:?} is reserved: match post gives every task the label {}, so \
             recovery for every other profile would count each task as this profile's \
             and create a second one",
            crate::post::FLAG_LABEL
        )
    } else {
        format!("name {name:?}: use lowercase letters, digits and '-'")
    }
}

/// `archive` or `archive.SUB`: `cs.OS`, `math.OC`, `quant-ph`, `astro-ph.CO`.
fn is_category(s: &str) -> bool {
    let (archive, sub) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let archive_ok =
        !archive.is_empty() && archive.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    let sub_ok =
        sub.is_none_or(|b| !b.is_empty() && b.chars().all(|c| c.is_ascii_alphabetic() || c == '-'));
    archive_ok && sub_ok
}

/// Unversioned arXiv ID (no `vN` suffix): new-style `YYMM.NNNN[N]` (4 digits,
/// `.`, 4 or 5 digits) or old-style `<archive>[.<SUB>]/YYMMNNN` (7 digits).
pub(crate) fn is_unversioned_arxiv_id(s: &str) -> bool {
    if let Some((a, n)) = s.split_once('/') {
        return is_category(a) && n.len() == 7 && n.chars().all(|c| c.is_ascii_digit());
    }
    match s.split_once('.') {
        Some((ym, n)) => {
            ym.len() == 4
                && ym.chars().all(|c| c.is_ascii_digit())
                && (n.len() == 4 || n.len() == 5)
                && n.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

/// New-style `YYMM.NNNNN` (4 or 5 digits, optional `vN`) or old-style
/// `archive/YYMMNNN`.
fn is_arxiv_id(s: &str) -> bool {
    let s = match s.rsplit_once('v') {
        Some((base, v)) if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) => base,
        _ => s,
    };
    is_unversioned_arxiv_id(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories() {
        for ok in [
            "cs.OS",
            "math.OC",
            "quant-ph",
            "astro-ph.CO",
            "physics.optics",
        ] {
            assert!(is_category(ok), "{ok}");
        }
        for bad in ["", "CS.OS", "cs.", "cs.O S", "cs/OS"] {
            assert!(!is_category(bad), "{bad}");
        }
    }

    #[test]
    fn arxiv_ids() {
        for ok in [
            "2612.02924",
            "2612.02924v2",
            "0704.0001",
            "cs/0112017",
            "math.OC/0112017",
        ] {
            assert!(is_arxiv_id(ok), "{ok}");
        }
        for bad in [
            "2612.029",
            "26120.2924",
            "cs/011201",
            "arXiv:2612.02924",
            "2612.02924v",
        ] {
            assert!(!is_arxiv_id(bad), "{bad}");
        }
    }

    #[test]
    fn unversioned_arxiv_ids_accept_new_and_old_style_and_reject_versions_and_traversal() {
        for ok in [
            "2612.02924",
            "0704.0001",
            "cs/0701001",
            "cs.DC/0701001",
            "math.OC/0112017",
            "quant-ph/0112017",
            "astro-ph.CO/0701001",
        ] {
            assert!(is_unversioned_arxiv_id(ok), "{ok}");
        }
        for bad in [
            "",
            "2612.02924v1",
            "0704.0001v2",
            "cs/0701001v1",
            "cs.DC/0701001v3",
            "..",
            "../2612.02924",
            "cs/../0701001",
            "cs/0701001/extra",
            "cs/0701001/",
            "/2612.02924",
            "cs%2F0701001",
            "2612.02924?x=1",
            "2612.02924#top",
            " 2612.02924",
            "2612.02924\n",
            "CS/0701001",
            "cs/070100",
            "cs/07010012",
            "arXiv:2612.02924",
        ] {
            assert!(!is_unversioned_arxiv_id(bad), "{bad}");
        }
    }

    #[test]
    fn example_profile_passes() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let p = load(&path).unwrap();
        assert_eq!(check(&p, Some("netstack")), Vec::<String>::new());
    }

    #[test]
    fn the_name_flag_is_refused() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        p.name = RESERVED_NAME.into();
        let errors = check(&p, Some(RESERVED_NAME));
        assert!(
            errors.iter().any(|e| {
                e.contains(&format!("{RESERVED_NAME:?} is reserved"))
                    && e.contains(crate::post::FLAG_LABEL)
            }),
            "{errors:#?}"
        );
        for ok in ["flags", "flag-x", "flag2", "f"] {
            p.name = ok.into();
            assert_eq!(check(&p, None), Vec::<String>::new(), "{ok}");
        }
    }

    #[test]
    fn check_reports_problems() {
        let p: Profile = toml::from_str(
            r#"
name = "Bad Name"
title = ""
sources = []
summary = "x"
categories = ["cs.OS", "CS"]
seeds = ["nope"]
[[problems]]
name = "p"
detail = "too short"
keywords = []
"#,
        )
        .unwrap();
        let errors = check(&p, Some("bad"));
        for want in [
            "name \"Bad Name\"",
            "does not match",
            "title is empty",
            "sources is empty",
            "category \"CS\"",
            "2 categories; use 3 to 6",
            "1 [[problems]]; use 3 to 6",
            "detail has 2 words",
            "0 keywords",
            "seed \"nope\"",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(want)),
                "missing {want:?} in {errors:#?}"
            );
        }
    }

    #[test]
    fn check_reads_the_autobahn_key() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        assert_eq!(p.autobahn.as_deref(), Some("NET"));
        for ok in ["SCHED", "NET", "A1"] {
            p.autobahn = Some(ok.into());
            assert_eq!(check(&p, None), Vec::<String>::new(), "{ok}");
        }
        for bad in ["", "ix", "1X", "R-K", "I X"] {
            p.autobahn = Some(bad.into());
            assert!(
                check(&p, None).iter().any(|e| e.contains("autobahn")),
                "accepted {bad:?}"
            );
        }
        p.autobahn = Some("SCHED".into());
        p.name = "a".repeat(MAX_POSTED_NAME + 1);
        assert!(
            check(&p, None)
                .iter()
                .any(|e| e.contains("for its task label")),
            "accepted a name too long for the label"
        );
        p.name = "a".repeat(MAX_POSTED_NAME);
        assert_eq!(check(&p, None), Vec::<String>::new());
    }

    // The judge's prompt hash is taken over the rendered prompt, so adding
    // the field does not re-judge a profile's pairs.
    #[test]
    fn the_autobahn_key_does_not_change_the_prompt() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        let before = crate::judge::Prompt::new(&p).hash;
        p.autobahn = Some("NET".into());
        assert_eq!(crate::judge::Prompt::new(&p).hash, before);
    }

    #[test]
    fn check_bounds_criteria() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        p.criteria = Some("word ".repeat(600));
        assert_eq!(check(&p, None), Vec::<String>::new());
        p.criteria = Some("word ".repeat(601));
        assert!(
            check(&p, None)
                .iter()
                .any(|e| e.contains("criteria has 601 words"))
        );
        p.criteria = Some(" \n ".into());
        assert!(
            check(&p, None)
                .iter()
                .any(|e| e.contains("criteria has 0 words"))
        );
    }

    #[test]
    fn check_enforces_upper_bounds() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        p.categories = vec!["cs.OS".into(); 7];
        p.problems[0].detail = "word ".repeat(121);
        p.problems[1].keywords = vec!["k".into(); 9];
        while p.problems.len() < 7 {
            p.problems.push(Problem {
                name: "n".into(),
                detail: "word ".repeat(40),
                keywords: vec!["k".into(); 5],
            });
        }
        let errors = check(&p, Some("netstack"));
        for want in ["7 categories", "7 [[problems]]", "121 words", "9 keywords"] {
            assert!(
                errors.iter().any(|e| e.contains(want)),
                "missing {want:?} in {errors:#?}"
            );
        }
    }

    #[test]
    fn check_accepts_the_bounds() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        p.categories = vec!["cs.OS".into(); 6];
        p.problems[0].detail = "word ".repeat(120);
        p.problems[1].detail = "word ".repeat(40);
        p.problems[1].keywords = vec!["k".into(); 8];
        p.problems[2].keywords = vec!["k".into(); 5];
        while p.problems.len() < 6 {
            p.problems.push(Problem {
                name: "n".into(),
                detail: "word ".repeat(40),
                keywords: vec!["k".into(); 5],
            });
        }
        assert_eq!(check(&p, Some("netstack")), Vec::<String>::new());
        p.categories.truncate(3);
        p.problems.truncate(3);
        assert_eq!(check(&p, Some("netstack")), Vec::<String>::new());
    }

    fn implementation(words: usize, keywords: usize) -> Implementation {
        Implementation {
            name: "i".into(),
            detail: "word ".repeat(words),
            keywords: vec!["k".into(); keywords],
            follows: vec![],
        }
    }

    #[test]
    fn check_implementations() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml");
        let mut p = load(&path).unwrap();
        p.implementations = (0..8).map(|_| implementation(30, 3)).collect();
        p.implementations[0] = implementation(100, 8);
        assert_eq!(check(&p, Some("netstack")), Vec::<String>::new());
        p.implementations.truncate(2);
        assert_eq!(check(&p, Some("netstack")), Vec::<String>::new());
        p.implementations.truncate(1);
        let errors = check(&p, Some("netstack"));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("1 [[implementations]]; use 2 to 8")),
            "{errors:#?}"
        );
        p.implementations.clear();
        let errors = check(&p, Some("netstack"));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("0 [[implementations]]; use 2 to 8")),
            "{errors:#?}"
        );

        p.implementations = (0..9).map(|_| implementation(30, 3)).collect();
        p.implementations[0] = implementation(29, 2);
        p.implementations[1] = implementation(101, 9);
        p.implementations[2].keywords[0] = " ".into();
        p.implementations[3].follows = vec!["arXiv:2510.08055".into()];
        p.implementations[4].name = "".into();
        let errors = check(&p, Some("netstack"));
        for want in [
            "9 [[implementations]]",
            "implementations[0] (\"i\"): detail has 29 words",
            "implementations[0] (\"i\"): 2 keywords",
            "implementations[1] (\"i\"): detail has 101 words",
            "implementations[1] (\"i\"): 9 keywords",
            "implementations[2] (\"i\"): empty keyword",
            "follows \"arXiv:2510.08055\"",
            "implementations[4] (\"\"): name is empty",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(want)),
                "missing {want:?} in {errors:#?}"
            );
        }
    }

    #[test]
    fn implementations_parse_after_problems() {
        let p: Profile = toml::from_str(
            r#"
name = "a"
title = "t"
sources = ["x"]
summary = "s"
categories = ["cs.OS"]
[[problems]]
name = "p"
detail = "d"
keywords = ["k"]
[[implementations]]
name = "i"
detail = "d"
keywords = ["k"]
follows = ["2510.08055"]
"#,
        )
        .unwrap();
        assert_eq!(p.implementations.len(), 1);
        assert_eq!(p.implementations[0].follows, ["2510.08055"]);
        let err = toml::from_str::<Profile>(
            "name='a'\ntitle='t'\nsources=['x']\nsummary='s'\ncategories=['cs.OS']\nproblems=[]\n[[implementations]]\nname='i'\ndetail='d'\nkeywords=['k']\nseeds=['2510.08055']\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn unknown_field_is_rejected() {
        let err = toml::from_str::<Profile>("name='a'\ntitle='t'\nsources=['x']\nsummary='s'\ncategories=['cs.OS']\nproblems=[]\ncategory=['cs.DC']\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }
}
