//! Whether a submodule of a sandboxed job's tree may hold changes inside
//! its own files, decided without running git in it (AB-2362).
//!
//! `git status` that looks inside a submodule starts `git status` there,
//! which reads the submodule's config, where the worker can name a clean
//! filter, a textconv or an fsmonitor: any program. gc runs its status of a
//! sandboxed tree with `--ignore-submodules=dirty`, which still reports a
//! submodule whose commit moved, and asks this module about the rest. It
//! reads the submodule's index file and compares each entry's recorded size,
//! mtime and type with `lstat` of the file, as git's own first check does,
//! and walks the submodule's tree for files the index does not list. It
//! reads no config and runs no program.
//!
//! It errs toward "may hold changes", which keeps the tree: an index it
//! cannot read or parse, a split or sparse index, an unmerged entry, a
//! racily clean entry (mtime not before the index's own), a nested
//! submodule that is checked out, and an untracked file git would ignore,
//! all count. Only an untracked directory holding cargo's `CACHEDIR.TAG` is
//! skipped, as gc skips one in the top-level tree.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The largest index file read; a larger one counts as possible changes.
const MAX_INDEX_BYTES: u64 = 256 << 20;

/// The most directory entries walked in one submodule; past it, the
/// submodule counts as possibly changed.
const MAX_WALK_ENTRIES: usize = 1_000_000;

/// The largest `.git` file (`gitdir: <path>`) read.
const MAX_GITFILE_BYTES: u64 = 4096;

/// Whether the submodule checked out at `dir` may hold changes inside its
/// own files: a tracked file that differs from its index entry, or a file
/// the index does not list. False when `dir` is not a checked-out
/// repository (no `.git`), as git status then does not look inside either.
pub fn may_hold_changes(dir: &Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        _ => return false,
    }
    let dotgit = dir.join(".git");
    let git_dir = match std::fs::symlink_metadata(&dotgit) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
        Ok(m) if m.is_dir() => dotgit,
        Ok(m) if m.is_file() => match read_gitfile(&dotgit, dir) {
            Some(d) => d,
            None => return true,
        },
        Ok(_) => return true,
    };
    let Some((index, index_meta)) = read_regular(&git_dir.join("index"), MAX_INDEX_BYTES) else {
        // No index: any file in the tree is untracked.
        return std::fs::symlink_metadata(git_dir.join("index")).is_ok()
            || has_untracked(dir, &HashSet::new(), &HashSet::new());
    };
    let Some(entries) = parse_index(&index) else {
        return true;
    };
    let index_mtime = (index_meta.mtime(), index_meta.mtime_nsec());
    let mut tracked: HashSet<Vec<u8>> = HashSet::new();
    let mut nested: HashSet<Vec<u8>> = HashSet::new();
    for e in &entries {
        if e.stage != 0 {
            return true;
        }
        let path = dir.join(OsStr::from_bytes(&e.path));
        if e.mode & 0o170000 == 0o160000 {
            if may_hold_nested(&path) {
                return true;
            }
            nested.insert(e.path.clone());
            continue;
        }
        tracked.insert(e.path.clone());
        if e.skip_worktree {
            continue;
        }
        let Ok(m) = std::fs::symlink_metadata(&path) else {
            return true;
        };
        if entry_differs(e, &m, index_mtime) {
            return true;
        }
    }
    has_untracked(dir, &tracked, &nested)
}

/// A nested submodule may hold changes when it is checked out at all:
/// whether its commit moved would need its refs read, which this module
/// does not do.
fn may_hold_nested(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".git")).is_ok()
}

/// The git directory a `.git` file names (`gitdir: <path>`, relative to
/// the submodule's directory `dir`), or None when it does not parse.
fn read_gitfile(dotgit: &Path, dir: &Path) -> Option<PathBuf> {
    let (bytes, _) = read_regular(dotgit, MAX_GITFILE_BYTES)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir: ")?.trim_end();
    if target.is_empty() {
        return None;
    }
    Some(dir.join(target))
}

/// The contents and metadata of `path` when it is a regular file of at most
/// `max` bytes. Opened with `O_NONBLOCK`, and checked after the open, so a
/// FIFO the worker put there does not block gc.
fn read_regular(path: &Path, max: u64) -> Option<(Vec<u8>, Metadata)> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > max {
        return None;
    }
    let mut buf = Vec::with_capacity(m.len() as usize);
    f.take(max + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    Some((buf, m))
}

/// An index entry, with the fields this module compares.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: Vec<u8>,
    mode: u32,
    mtime: (u32, u32),
    size: u32,
    stage: u16,
    skip_worktree: bool,
}

/// The entries of a git index file (versions 2 to 4, SHA-1 or SHA-256),
/// or None when it does not parse, or is split or sparse, whose entries
/// are not all in this file.
fn parse_index(buf: &[u8]) -> Option<Vec<Entry>> {
    parse_index_with(buf, 20).or_else(|| parse_index_with(buf, 32))
}

fn parse_index_with(buf: &[u8], hash_len: usize) -> Option<Vec<Entry>> {
    let u32_at =
        |p: usize| -> Option<u32> { Some(u32::from_be_bytes(buf.get(p..p + 4)?.try_into().ok()?)) };
    let u16_at =
        |p: usize| -> Option<u16> { Some(u16::from_be_bytes(buf.get(p..p + 2)?.try_into().ok()?)) };
    if buf.get(..4)? != b"DIRC" {
        return None;
    }
    let version = u32_at(4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = u32_at(8)? as usize;
    let mut pos = 12;
    let mut entries = Vec::with_capacity(count.min(buf.len() / 62));
    let mut prev: Vec<u8> = Vec::new();
    for _ in 0..count {
        let start = pos;
        let mtime = (u32_at(start + 8)?, u32_at(start + 12)?);
        let mode = u32_at(start + 24)?;
        let size = u32_at(start + 36)?;
        let flags = u16_at(start + 40 + hash_len)?;
        pos = start + 42 + hash_len;
        let mut skip_worktree = false;
        if flags & 0x4000 != 0 {
            if version < 3 {
                return None;
            }
            let ext = u16_at(pos)?;
            skip_worktree = ext & 0x4000 != 0;
            pos += 2;
        }
        let path = if version == 4 {
            let (strip, n) = varint(buf.get(pos..)?)?;
            pos += n;
            let end = pos + buf.get(pos..)?.iter().position(|&b| b == 0)?;
            let keep = prev.len().checked_sub(strip)?;
            let mut p = prev[..keep].to_vec();
            p.extend_from_slice(&buf[pos..end]);
            pos = end + 1;
            p
        } else {
            let end = pos + buf.get(pos..)?.iter().position(|&b| b == 0)?;
            let p = buf[pos..end].to_vec();
            // NUL-padded to a multiple of 8 bytes from the entry's start.
            pos = start + ((end - start + 8) & !7);
            if pos > buf.len() {
                return None;
            }
            p
        };
        if mode & 0o170000 == 0o040000 {
            // A sparse directory entry: the files under it are not listed.
            return None;
        }
        prev.clone_from(&path);
        entries.push(Entry {
            path,
            mode,
            mtime,
            size,
            stage: (flags >> 12) & 3,
            skip_worktree,
        });
    }
    // Extensions, then the trailing checksum.
    loop {
        let rest = buf.len().checked_sub(pos)?;
        if rest == hash_len {
            return Some(entries);
        }
        let sig = buf.get(pos..pos + 4)?;
        let len = u32_at(pos + 4)? as usize;
        if sig == b"link" || sig == b"sdir" {
            return None;
        }
        pos = pos.checked_add(8)?.checked_add(len)?;
    }
}

/// git's offset varint (`varint.c`): the value and the bytes it took.
fn varint(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    let mut c = *buf.get(i)?;
    let mut val = (c & 0x7f) as usize;
    while c & 0x80 != 0 {
        i += 1;
        c = *buf.get(i)?;
        val = val
            .checked_add(1)?
            .checked_mul(128)?
            .checked_add((c & 0x7f) as usize)?;
    }
    Some((val, i + 1))
}

/// Whether the file `m` describes may differ from index entry `e`: a
/// different type, executable bit, size or mtime, or an mtime not before
/// the index's own (`index_mtime`), when git would compare the contents.
fn entry_differs(e: &Entry, m: &Metadata, index_mtime: (i64, i64)) -> bool {
    let ft = m.file_type();
    match e.mode & 0o170000 {
        0o120000 if !ft.is_symlink() => return true,
        0o100000 if !ft.is_file() => return true,
        0o100000 if (e.mode & 0o100 != 0) != (m.mode() & 0o100 != 0) => return true,
        0o120000 | 0o100000 => {}
        _ => return true,
    }
    if m.size() as u32 != e.size {
        return true;
    }
    if m.mtime() as u32 != e.mtime.0 || (e.mtime.1 != 0 && m.mtime_nsec() as u32 != e.mtime.1) {
        return true;
    }
    let entry = (i64::from(e.mtime.0), i64::from(e.mtime.1));
    entry >= index_mtime
}

/// Whether the tree at `dir` holds a file or symlink not in `tracked`,
/// outside `.git` at its top, the nested submodules in `nested`, and
/// untracked directories holding cargo's `CACHEDIR.TAG`. Paths are
/// relative to `dir`. Does not follow symlinks.
fn has_untracked(dir: &Path, tracked: &HashSet<Vec<u8>>, nested: &HashSet<Vec<u8>>) -> bool {
    // Directories holding a tracked file, so a CACHEDIR.TAG directory with
    // one in it is walked.
    let mut tracked_dirs: HashSet<&[u8]> = HashSet::new();
    for p in tracked {
        let mut p: &[u8] = p;
        while let Some(i) = p.iter().rposition(|&b| b == b'/') {
            p = &p[..i];
            if !tracked_dirs.insert(p) {
                break;
            }
        }
    }
    let mut stack: Vec<Vec<u8>> = vec![Vec::new()];
    let mut seen = 0usize;
    while let Some(rel) = stack.pop() {
        let abs = dir.join(OsStr::from_bytes(&rel));
        let Ok(rd) = std::fs::read_dir(&abs) else {
            return true;
        };
        for ent in rd {
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                return true;
            }
            let Ok(ent) = ent else { return true };
            let name = ent.file_name();
            let mut path = rel.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name.as_bytes());
            if rel.is_empty() && name.as_bytes() == b".git" {
                continue;
            }
            let Ok(ft) = ent.file_type() else { return true };
            if ft.is_dir() {
                if nested.contains(&path) {
                    continue;
                }
                let tagged = !tracked_dirs.contains(path.as_slice())
                    && crate::gc::is_cachedir_tag(&ent.path().join("CACHEDIR.TAG"));
                if !tagged {
                    stack.push(path);
                }
            } else if !tracked.contains(&path) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A committed repository at `<tmp>/sub` with two files, its index
    /// written after the files' mtimes (so no entry is racily clean).
    fn repo(extra: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        git(&sub, &["init", "-q"]);
        std::fs::write(sub.join("f"), "a\n").unwrap();
        std::fs::create_dir(sub.join("d")).unwrap();
        std::fs::write(sub.join("d/g"), "b\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut args = vec!["add", "f", "d/g"];
        args.extend_from_slice(extra);
        git(&sub, &args);
        git(&sub, &["commit", "-q", "-m", "s"]);
        (tmp, sub)
    }

    #[test]
    fn a_clean_checkout_holds_no_changes() {
        let (_t, sub) = repo(&[]);
        assert!(!may_hold_changes(&sub));
    }

    #[test]
    fn each_index_version_parses() {
        for v in ["2", "3", "4"] {
            let (_t, sub) = repo(&[]);
            git(&sub, &["update-index", "--index-version", v]);
            let buf = std::fs::read(sub.join(".git/index")).unwrap();
            let paths: Vec<_> = parse_index(&buf)
                .unwrap_or_else(|| panic!("version {v}"))
                .into_iter()
                .map(|e| String::from_utf8(e.path).unwrap())
                .collect();
            assert_eq!(paths, ["d/g", "f"], "version {v}");
            std::thread::sleep(std::time::Duration::from_millis(20));
            // update-index rewrote the index after the files, so none is racy.
            assert!(!may_hold_changes(&sub), "version {v}");
        }
    }

    #[test]
    fn a_rewritten_file_of_the_same_size_counts() {
        let (_t, sub) = repo(&[]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(sub.join("f"), "z\n").unwrap();
        assert!(may_hold_changes(&sub));
    }

    #[test]
    fn a_removed_file_counts() {
        let (_t, sub) = repo(&[]);
        std::fs::remove_file(sub.join("d/g")).unwrap();
        assert!(may_hold_changes(&sub));
    }

    #[test]
    fn a_new_file_counts() {
        let (_t, sub) = repo(&[]);
        std::fs::write(sub.join("d/new"), "x").unwrap();
        assert!(may_hold_changes(&sub));
    }

    #[test]
    fn a_cargo_target_directory_does_not_count() {
        let (_t, sub) = repo(&[]);
        std::fs::create_dir_all(sub.join("target/debug")).unwrap();
        std::fs::write(
            sub.join("target/CACHEDIR.TAG"),
            format!("{}\n", crate::gc::CACHEDIR_SIGNATURE),
        )
        .unwrap();
        std::fs::write(sub.join("target/debug/x"), "x").unwrap();
        assert!(!may_hold_changes(&sub));
    }

    #[test]
    fn a_directory_that_is_not_checked_out_does_not_count() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!may_hold_changes(tmp.path()));
        assert!(!may_hold_changes(&tmp.path().join("missing")));
    }

    #[test]
    fn a_separate_git_dir_is_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        git(
            tmp.path(),
            &["init", "-q", "--separate-git-dir", "elsewhere.git", "sub"],
        );
        std::fs::write(sub.join("f"), "a\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(&sub, &["add", "f"]);
        git(&sub, &["commit", "-q", "-m", "s"]);
        assert!(sub.join(".git").is_file());
        assert!(!may_hold_changes(&sub));
        std::fs::write(sub.join("f"), "changed\n").unwrap();
        assert!(may_hold_changes(&sub));
    }

    #[test]
    fn an_index_that_is_not_one_counts() {
        let (_t, sub) = repo(&[]);
        std::fs::write(sub.join(".git/index"), "not an index").unwrap();
        assert!(may_hold_changes(&sub));
    }

    #[test]
    fn a_fifo_for_an_index_counts_and_does_not_block() {
        let (_t, sub) = repo(&[]);
        let index = sub.join(".git/index");
        std::fs::remove_file(&index).unwrap();
        let c = std::ffi::CString::new(index.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(may_hold_changes(&sub));
    }
}
