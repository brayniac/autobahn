//! Repository URL normalization, shared by `autobahn-client` (push-target
//! checks) and `autobahn-server` (memory `repo_norm`, docs/memory.md
//! Section 1).

/// Reduce a repository URL to a comparable form so SSH and HTTPS forms of
/// the same hosted repository compare equal: `git@github.com:a/b.git`,
/// `ssh://git@github.com:22/a/b`, and `https://github.com/a/b.git` all
/// become `github.com/a/b`. Host forms are lowercased (hosts and the common
/// forges are case-insensitive). Local paths and `file://` URLs become the
/// path without a trailing slash or `.git`, case preserved. `dispatch::finish`
/// uses it to decide whether the remote still names the repository read at
/// spawn, so the job may push; the port, a `<helper>::` prefix and the
/// difference between `host/a/b` as a relative path and as a hosted URL are
/// not distinguished.
pub fn normalize_url(url: &str) -> String {
    let u = url.trim();
    let trim = |s: &str| -> String {
        let s = s.trim_end_matches('/');
        s.strip_suffix(".git").unwrap_or(s).to_string()
    };
    if let Some(path) = u.strip_prefix("file://") {
        return trim(path);
    }
    if u.starts_with('/') || u.starts_with('.') {
        return trim(u);
    }
    let (rest, scp) = match u.split_once("://") {
        Some((_, rest)) => (rest.to_string(), false),
        None => (u.to_string(), true),
    };
    // Drop userinfo.
    let rest = match rest.split_once('@') {
        Some((userinfo, r)) if !userinfo.contains('/') => r.to_string(),
        _ => rest,
    };
    let hostpath = if scp {
        // host:path. scp syntax has no port, so the path is kept whole.
        match rest.split_once(':') {
            Some((host, path)) => format!("{host}/{}", path.trim_start_matches('/')),
            None => rest,
        }
    } else {
        // host[:port]/path
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest.as_str(), ""),
        };
        let host = authority.split(':').next().unwrap_or(authority);
        format!("{host}{path}")
    };
    trim(&hostpath).to_ascii_lowercase()
}

/// Normalize an entry of `projects.repos` or a clone URL into `repo_norm`.
///
/// `projects.repos` holds GitHub `owner/name` strings without a host, which
/// [`normalize_url`] returns unchanged and so never matches a normalized clone
/// URL. A string with `://`, a `:`, or a leading `/` or `.` is a URL or path
/// and goes to `normalize_url`. Otherwise a first segment containing `.` is a
/// host (`gitlab.example.com/org/repo`) and goes to `normalize_url`; exactly
/// one `/` with no `.` in the first segment is `owner/name` on GitHub and
/// becomes `github.com/<owner>/<name>`. Anything else (no `/`, several
/// slashes, no host) is passed to `normalize_url` unchanged.
pub fn normalize_project_repo(raw: &str) -> String {
    let raw = raw.trim();
    if raw.contains("://") || raw.contains(':') || raw.starts_with('/') || raw.starts_with('.') {
        return normalize_url(raw);
    }
    let trimmed = raw.trim_end_matches('/');
    match trimmed.split_once('/') {
        Some((first, rest))
            if !first.is_empty()
                && !rest.is_empty()
                && !first.contains('.')
                && !rest.contains('/') =>
        {
            normalize_url(&format!("github.com/{trimmed}"))
        }
        _ => normalize_url(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_project_repo, normalize_url};

    #[test]
    fn ssh_and_https_forms_compare_equal() {
        let want = "github.com/acme/web";
        for u in [
            "git@github.com:acme/web.git",
            "git@github.com:Acme/Web",
            "ssh://git@github.com/acme/web.git",
            "ssh://git@github.com:22/acme/web.git",
            "https://github.com/acme/web.git",
            "https://user:tok@github.com/acme/web/",
        ] {
            assert_eq!(normalize_url(u), want, "{u}");
        }
        assert_ne!(normalize_url("git@github.com:acme/api.git"), want);
    }

    #[test]
    fn local_paths_keep_case_and_match_file_urls() {
        assert_eq!(normalize_url("/tmp/Remote.git/"), "/tmp/Remote");
        assert_eq!(normalize_url("file:///tmp/Remote.git"), "/tmp/Remote");
        assert_ne!(normalize_url("/tmp/Repo"), normalize_url("/tmp/repo"));
    }

    #[test]
    fn scp_form_has_no_port() {
        assert_eq!(normalize_url("host:2222/a/b"), "host/2222/a/b");
    }

    #[test]
    fn project_repos_entries_match_clone_urls() {
        let want = "github.com/northwind-corp/billing-api";
        for u in [
            "northwind-corp/billing-api",
            "northwind-corp/billing-api/",
            "northwind-corp/billing-api.git/",
            "  Northwind-Corp/Billing-API ",
            "github.com/northwind-corp/billing-api",
            "git@github.com:northwind-corp/billing-api.git",
            "https://github.com/Northwind-Corp/billing-api.git",
        ] {
            assert_eq!(normalize_project_repo(u), want, "{u}");
        }
        // Without the fix, an owner/name entry stays hostless.
        assert_eq!(
            normalize_url("northwind-corp/billing-api"),
            "northwind-corp/billing-api"
        );
    }

    #[test]
    fn project_repo_hosts_paths_and_odd_forms() {
        assert_eq!(
            normalize_project_repo("gitlab.example.com/Org/Repo.git"),
            "gitlab.example.com/org/repo"
        );
        assert_eq!(normalize_project_repo("/tmp/Remote.git/"), "/tmp/Remote");
        assert_eq!(normalize_project_repo("./Rel/Path"), "./Rel/Path");
        assert_eq!(
            normalize_project_repo("file:///tmp/Remote.git"),
            "/tmp/Remote"
        );
        // No slash, empty segment, or more than one with no host: not an owner/name entry.
        assert_eq!(normalize_project_repo("justaname"), "justaname");
        assert_eq!(normalize_project_repo("owner/"), "owner");
        assert_eq!(normalize_project_repo("a/b/c"), "a/b/c");
        assert_eq!(normalize_project_repo(""), "");
    }
}
