//! Embeds the web UI's built files, `web-dist/`, in the binary.
//!
//! `web-dist/` is the output of `npm run build` in `web/` at the repository
//! root, and it is committed, so a cargo build needs no Node. This script
//! only lists the files: it writes `$OUT_DIR/web_assets.rs` with one
//! `include_bytes!` per file, sorted by path, as the slice `WEB_ASSETS` of
//! (path relative to `web-dist/`, bytes). `src/web/app.rs` includes it.
//!
//! It also writes `THEME_CSS_PATH`, the URL of the theme stylesheet the
//! build made from `web/src/theme.css` (`/assets/theme-<hash>.css`), which
//! the askama pages link. A `web-dist/` with no theme file, or more than
//! one, stops the build. See docs/journal/2026-12-10-web-ui-theme.md. It
//! writes `TASK_INTAKE_JS_PATH` the same way, for the task page's Accept and
//! Decline script built from `web/src/task-intake.ts` (AB-5906).
//! See docs/journal/2026-12-10-web-ui-svelte.md.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("web-dist");
    // A directory here makes cargo rerun this script when any file under it
    // changes, is added or is removed.
    println!("cargo:rerun-if-changed={}", root.display());
    assert!(
        root.is_dir(),
        "{} is missing. It is committed; restore it with `git checkout -- {}`, \
         or rebuild it with `npm ci && npm run build` in web/.",
        root.display(),
        root.display()
    );
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    let mut code = String::from("pub(crate) static WEB_ASSETS: &[(&str, &[u8])] = &[\n");
    for f in &files {
        let rel = f.strip_prefix(&root).unwrap();
        let rel: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_str().expect("UTF-8 file name").to_string())
            .collect();
        writeln!(
            code,
            "    ({:?}, include_bytes!({:?})),",
            rel.join("/"),
            f.display().to_string()
        )
        .unwrap();
    }
    code.push_str("];\n");
    let themes: Vec<String> = files
        .iter()
        .map(|f| {
            f.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .filter(|p| p.starts_with("assets/theme-") && p.ends_with(".css"))
        .collect();
    assert!(
        themes.len() == 1,
        "{} should hold exactly one assets/theme-*.css, built from web/src/theme.css; \
         it holds {:?}. Rebuild it with `npm ci && npm run build` in web/.",
        root.display(),
        themes
    );
    writeln!(
        code,
        "/// The theme stylesheet's URL: `web/src/theme.css` as built into `web-dist/`.\n\
         pub const THEME_CSS_PATH: &str = {:?};",
        format!("/{}", themes[0])
    )
    .unwrap();
    let intake: Vec<String> = files
        .iter()
        .map(|f| {
            f.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .filter(|p| p.starts_with("assets/task-intake-") && p.ends_with(".js"))
        .collect();
    assert!(
        intake.len() == 1,
        "{} should hold exactly one assets/task-intake-*.js, built from \
         web/src/task-intake.ts; it holds {:?}. Rebuild it with \
         `npm ci && npm run build` in web/.",
        root.display(),
        intake
    );
    writeln!(
        code,
        "/// The task page's Accept and Decline script (AB-5906): \
         `web/src/task-intake.ts` as built into `web-dist/`.\n\
         pub const TASK_INTAKE_JS_PATH: &str = {:?};",
        format!("/{}", intake[0])
    )
    .unwrap();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("web_assets.rs");
    std::fs::write(out, code).expect("write web_assets.rs");
}
