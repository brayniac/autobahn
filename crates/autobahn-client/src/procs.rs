//! Process-level pieces of the job supervisors (docs/design.md, "Job
//! supervisors"): a process's start time, the members of a process group and
//! their environments, the group kills recovery makes, `flock` locks, and
//! placing descriptors at fixed numbers in a child.
//!
//! Everything here is synchronous and blocking; async callers wrap it in
//! `spawn_blocking` where the wait matters.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// When a process started, in the form of the OS that read it. Two values
/// are equal only if every part is equal; values of different OSes never
/// are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartTime {
    /// `<sec>.<usec>` from `proc_pidinfo(PROC_PIDTBSDINFO)`.
    Macos(String),
    /// Field 22 of `/proc/<pid>/stat` and the boot it was read in.
    Linux { ticks: u64, boot_id: String },
}

impl StartTime {
    /// The Linux boot id recorded with the start time, if any.
    pub fn boot_id(&self) -> Option<&str> {
        match self {
            StartTime::Linux { boot_id, .. } => Some(boot_id),
            StartTime::Macos(_) => None,
        }
    }
}

/// The current boot's id on Linux, `None` elsewhere.
pub fn current_boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// What reading a process's details found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcRead<T> {
    Found(T),
    /// The process does not exist.
    Gone,
    /// The process has exited and not been reaped.
    Zombie,
    /// Reading failed for another reason.
    Failed,
}

/// A process's start time.
pub fn start_time(pid: i32) -> ProcRead<StartTime> {
    match bsd_info(pid) {
        ProcRead::Found(i) => ProcRead::Found(i.start),
        ProcRead::Gone => ProcRead::Gone,
        ProcRead::Zombie => ProcRead::Zombie,
        ProcRead::Failed => ProcRead::Failed,
    }
}

struct Info {
    start: StartTime,
    /// Whether the process has a controlling terminal.
    tty: bool,
}

/// Whether `pid` has a controlling terminal.
pub fn has_tty(pid: i32) -> ProcRead<bool> {
    match bsd_info(pid) {
        ProcRead::Found(i) => ProcRead::Found(i.tty),
        ProcRead::Gone => ProcRead::Gone,
        ProcRead::Zombie => ProcRead::Zombie,
        ProcRead::Failed => ProcRead::Failed,
    }
}

impl StartTime {
    /// Whether this start is at or after `other`'s: `None` when the two
    /// cannot be compared (different OSes or Linux boots, or a value that
    /// does not parse).
    pub fn at_or_after(&self, other: &StartTime) -> Option<bool> {
        match (self, other) {
            (StartTime::Macos(a), StartTime::Macos(b)) => {
                let parse = |s: &str| -> Option<(u64, u64)> {
                    let (sec, usec) = s.split_once('.')?;
                    Some((sec.parse().ok()?, usec.parse().ok()?))
                };
                Some(parse(a)? >= parse(b)?)
            }
            (
                StartTime::Linux {
                    ticks: a,
                    boot_id: x,
                },
                StartTime::Linux {
                    ticks: b,
                    boot_id: y,
                },
            ) if x == y => Some(a >= b),
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: i32) -> ProcRead<Info> {
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, a plain
    // C struct for which all-zero bytes are valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if n != size {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => ProcRead::Gone,
            // proc_pidinfo returns 0 without setting errno for a pid that
            // does not exist on some releases.
            _ if unsafe { libc::kill(pid, 0) } != 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) =>
            {
                ProcRead::Gone
            }
            _ => ProcRead::Failed,
        };
    }
    if info.pbi_status == libc::SZOMB {
        return ProcRead::Zombie;
    }
    ProcRead::Found(Info {
        start: StartTime::Macos(format!(
            "{}.{:06}",
            info.pbi_start_tvsec, info.pbi_start_tvusec
        )),
        // NODEV, (dev_t)-1, when there is none.
        tty: info.e_tdev != u32::MAX,
    })
}

#[cfg(target_os = "linux")]
fn stat_fields(pid: i32) -> ProcRead<Vec<String>> {
    let s = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ProcRead::Gone,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return ProcRead::Gone,
        Err(_) => return ProcRead::Failed,
    };
    // The command name (field 2) is in parentheses and can contain spaces
    // and parentheses; the fields after the last ')' start at field 3.
    let Some(close) = s.rfind(')') else {
        return ProcRead::Failed;
    };
    ProcRead::Found(
        s[close + 1..]
            .split_whitespace()
            .map(String::from)
            .collect(),
    )
}

#[cfg(target_os = "linux")]
fn bsd_info(pid: i32) -> ProcRead<Info> {
    let f = match stat_fields(pid) {
        ProcRead::Found(f) => f,
        ProcRead::Gone => return ProcRead::Gone,
        ProcRead::Zombie => return ProcRead::Zombie,
        ProcRead::Failed => return ProcRead::Failed,
    };
    // Field N is at index N - 3.
    if f.first().map(String::as_str) == Some("Z") {
        return ProcRead::Zombie;
    }
    let Some(ticks) = f.get(19).and_then(|t| t.parse().ok()) else {
        return ProcRead::Failed;
    };
    let Some(boot_id) = current_boot_id() else {
        return ProcRead::Failed;
    };
    // Field 7, tty_nr: 0 when there is none.
    let tty = f.get(4).is_some_and(|t| t != "0");
    ProcRead::Found(Info {
        start: StartTime::Linux { ticks, boot_id },
        tty,
    })
}

/// The pids in process group `pgid`.
pub fn group_members(pgid: i32) -> io::Result<Vec<i32>> {
    #[cfg(target_os = "macos")]
    {
        let mut buf: Vec<libc::pid_t> = vec![0; 4096];
        // SAFETY: the buffer is `len * size_of::<pid_t>()` bytes long.
        let n = unsafe {
            libc::proc_listpgrppids(
                pgid,
                buf.as_mut_ptr().cast(),
                (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // The return value is a count of pids on current releases and a
        // byte count on some older ones; zero entries are skipped either
        // way.
        let count = (n as usize).min(buf.len());
        buf.truncate(count);
        Ok(buf.into_iter().filter(|p| *p > 0).collect())
    }
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        for e in std::fs::read_dir("/proc")?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if let ProcRead::Found(f) = stat_fields(pid)
                && f.get(2).and_then(|g| g.parse::<i32>().ok()) == Some(pgid)
            {
                out.push(pid);
            }
        }
        Ok(out)
    }
}

/// Every process this user can read, as (pid, parent pid, process group).
fn all_processes() -> io::Result<Vec<(i32, i32, i32)>> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a null buffer asks for the number of pids.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        // Room for processes started between the two calls.
        let mut buf: Vec<libc::pid_t> = vec![0; n as usize + 256];
        // SAFETY: the buffer is `len * size_of::<pid_t>()` bytes long.
        let n = unsafe {
            libc::proc_listallpids(
                buf.as_mut_ptr().cast(),
                (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate((n as usize).min(buf.len()));
        let mut out = Vec::with_capacity(buf.len());
        for pid in buf.into_iter().filter(|p| *p > 0) {
            // SAFETY: as in `bsd_info`.
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            if got == size && info.pbi_status != libc::SZOMB {
                out.push((pid, info.pbi_ppid as i32, info.pbi_pgid as i32));
            }
        }
        Ok(out)
    }
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        for e in std::fs::read_dir("/proc")?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            // Field N is at index N - 3: state 3, ppid 4, pgrp 5.
            if let ProcRead::Found(f) = stat_fields(pid)
                && f.first().map(String::as_str) != Some("Z")
                && let (Some(ppid), Some(pgrp)) = (
                    f.get(1).and_then(|v| v.parse::<i32>().ok()),
                    f.get(2).and_then(|v| v.parse::<i32>().ok()),
                )
            {
                out.push((pid, ppid, pgrp));
            }
        }
        Ok(out)
    }
}

/// Whether process group `pgid` has a member that is not a zombie. An
/// exited member its parent has not reaped is not counted: on Linux the
/// test binary is a child subreaper that leaves them unreaped.
pub fn group_has_live_member(pgid: i32) -> io::Result<bool> {
    Ok(all_processes()?.iter().any(|(_, _, g)| *g == pgid))
}

/// Whether a member of process group `pgid` has a live child in another
/// process group. Claude Code runs each Bash tool call in a process group
/// of its own, while its MCP servers stay in its group, so for a Claude
/// Code worker this is "a tool call is running" (docs/design.md, "Worker
/// deadlines"). A process that left the group and was reparented to a
/// process outside it (a daemon that forked twice, reparented to init or to
/// a subreaper such as `systemd --user`) does not count.
pub fn child_outside_group(pgid: i32) -> io::Result<bool> {
    let all = all_processes()?;
    let members: std::collections::HashSet<i32> = all
        .iter()
        .filter(|(_, _, g)| *g == pgid)
        .map(|(p, _, _)| *p)
        .collect();
    Ok(all
        .iter()
        .any(|(_, ppid, g)| *g != pgid && members.contains(ppid)))
}

/// The process groups, other than a worker's own, that hold its
/// descendants: a Claude Code Bash tool call or a pi bash tool runs in a
/// group of its own (docs/design.md, "Worker deadlines"). Found by
/// [`outside_groups`] while the worker runs, because a descendant whose
/// parent exits is reparented and can no longer be traced to the worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutsideGroups {
    /// The groups, in ascending order.
    pub pgids: Vec<i32>,
    /// Every live member of those groups when they were found, with its
    /// start time. A group is signalled again only while one of these is
    /// still in it with the same start time, so a group id that emptied and
    /// was reused by an unrelated group is left alone, even when the new
    /// group's leader has a recorded pid.
    pub pids: std::collections::HashMap<i32, StartTime>,
}

impl OutsideGroups {
    /// Add the groups and members of `other`.
    pub fn merge(&mut self, other: OutsideGroups) {
        self.pids.extend(other.pids);
        self.pgids.extend(other.pgids);
        self.pgids.sort_unstable();
        self.pgids.dedup();
    }

    /// Send `sig` to each group that still has a member recorded in
    /// [`OutsideGroups::pids`] with the same start time. Returns the groups
    /// signalled.
    pub fn signal(&self, sig: libc::c_int) -> Vec<i32> {
        let mut sent = Vec::new();
        for &g in &self.pgids {
            let current = group_members(g).unwrap_or_default();
            if self.has_recorded_member(&current, start_time) {
                // SAFETY: killpg has no memory-safety preconditions.
                unsafe {
                    libc::killpg(g, sig);
                }
                sent.push(g);
            }
        }
        sent
    }

    /// Whether one of `current`, a group's members now, was recorded with
    /// the start time `start` reads for it now.
    fn has_recorded_member(
        &self,
        current: &[i32],
        start: impl Fn(i32) -> ProcRead<StartTime>,
    ) -> bool {
        current.iter().any(|p| {
            self.pids
                .get(p)
                .is_some_and(|t| matches!(start(*p), ProcRead::Found(now) if now == *t))
        })
    }
}

/// The process groups holding a descendant of a member of group `pgid`,
/// other than `pgid` itself, found by following parent pids down from its
/// members. Never includes group 0 or 1, this process's group, or the group
/// of any of this process's ancestors, so signalling the result cannot
/// reach the caller. The supervisor, the caller in practice, runs in a
/// session of its own, so the client's and the lead's groups are out of
/// reach anyway.
pub fn outside_groups(pgid: i32) -> io::Result<OutsideGroups> {
    Ok(outside_groups_in(
        &all_processes()?,
        pgid,
        std::process::id() as i32,
        start_time,
    ))
}

/// [`outside_groups`] over the process table `all`, as (pid, parent pid,
/// group), for a caller whose pid is `me`, reading start times with
/// `start`. A member whose start time cannot be read (it exited) is not
/// recorded.
fn outside_groups_in(
    all: &[(i32, i32, i32)],
    pgid: i32,
    me: i32,
    start: impl Fn(i32) -> ProcRead<StartTime>,
) -> OutsideGroups {
    use std::collections::{HashMap, HashSet};
    let mut children: HashMap<i32, Vec<(i32, i32)>> = HashMap::new();
    let mut parent: HashMap<i32, (i32, i32)> = HashMap::new();
    for &(p, pp, g) in all {
        children.entry(pp).or_default().push((p, g));
        parent.insert(p, (pp, g));
    }
    // This process's group and its ancestors' groups.
    let mut protected: HashSet<i32> = [0, 1, pgid].into_iter().collect();
    // SAFETY: getpgrp has no memory-safety preconditions.
    protected.insert(unsafe { libc::getpgrp() });
    let mut at = me;
    let mut seen = HashSet::new();
    while let Some(&(pp, g)) = parent.get(&at) {
        protected.insert(g);
        if pp <= 1 || !seen.insert(pp) {
            break;
        }
        at = pp;
    }
    // Every descendant of a member of `pgid`.
    let mut stack: Vec<i32> = all
        .iter()
        .filter(|(_, _, g)| *g == pgid)
        .map(|(p, _, _)| *p)
        .collect();
    let mut visited: HashSet<i32> = stack.iter().copied().collect();
    let mut groups = HashSet::new();
    while let Some(p) = stack.pop() {
        for &(c, g) in children.get(&p).map(Vec::as_slice).unwrap_or(&[]) {
            if visited.insert(c) {
                if !protected.contains(&g) {
                    groups.insert(g);
                }
                stack.push(c);
            }
        }
    }
    let mut pgids: Vec<i32> = groups.into_iter().collect();
    pgids.sort_unstable();
    let pids = all
        .iter()
        .filter(|(_, _, g)| pgids.binary_search(g).is_ok())
        .filter_map(|(p, _, _)| match start(*p) {
            ProcRead::Found(t) => Some((*p, t)),
            _ => None,
        })
        .collect();
    OutsideGroups { pgids, pids }
}

/// The environment a process started with, as whole `NAME=value` entries.
pub fn environment(pid: i32) -> ProcRead<Vec<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        match bsd_info(pid) {
            ProcRead::Found(_) => {}
            ProcRead::Gone => return ProcRead::Gone,
            ProcRead::Zombie => return ProcRead::Zombie,
            ProcRead::Failed => return ProcRead::Failed,
        }
        match procargs2(pid) {
            ProcRead::Found(buf) => ProcRead::Found(parse_procargs2(&buf)),
            ProcRead::Gone => ProcRead::Gone,
            ProcRead::Zombie => ProcRead::Zombie,
            ProcRead::Failed => ProcRead::Failed,
        }
    }
    #[cfg(target_os = "linux")]
    {
        match bsd_info(pid) {
            ProcRead::Found(_) => {}
            ProcRead::Gone => return ProcRead::Gone,
            ProcRead::Zombie => return ProcRead::Zombie,
            ProcRead::Failed => return ProcRead::Failed,
        }
        match std::fs::read(format!("/proc/{pid}/environ")) {
            Ok(b) => ProcRead::Found(
                b.split(|c| *c == 0)
                    .filter(|e| !e.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect(),
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => ProcRead::Gone,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => ProcRead::Gone,
            Err(_) => match bsd_info(pid) {
                ProcRead::Gone => ProcRead::Gone,
                ProcRead::Zombie => ProcRead::Zombie,
                _ => ProcRead::Failed,
            },
        }
    }
}

/// `pid`'s `KERN_PROCARGS2` buffer.
#[cfg(target_os = "macos")]
fn procargs2(pid: i32) -> ProcRead<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX, 0];
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: sysctl writes at most `size` bytes to `argmax`.
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || argmax <= 0 {
        return ProcRead::Failed;
    }
    let mut buf = vec![0u8; argmax as usize];
    let mut size = buf.len();
    mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: sysctl writes at most `size` bytes to `buf`.
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => ProcRead::Gone,
            _ => match bsd_info(pid) {
                ProcRead::Gone => ProcRead::Gone,
                ProcRead::Zombie => ProcRead::Zombie,
                _ => ProcRead::Failed,
            },
        };
    }
    buf.truncate(size);
    ProcRead::Found(buf)
}

/// The arguments a process started with, `argv[0]` first. Used to
/// recognise a program; never written to a log or a warning, since they can
/// hold secrets.
fn arguments(pid: i32) -> Option<Vec<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        match procargs2(pid) {
            ProcRead::Found(buf) => Some(split_procargs2(&buf).0),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut b = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        if b.last() == Some(&0) {
            b.pop();
        }
        Some(b.split(|c| *c == 0).map(<[u8]>::to_vec).collect())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// The entries after `argv` in a `KERN_PROCARGS2` buffer: `argc` as a C
/// int, the executable path, NUL padding, `argc` arguments, then the
/// environment (and, after it, the strings the kernel passes to `dyld`,
/// which never look like the entries matched here).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2(buf: &[u8]) -> Vec<Vec<u8>> {
    split_procargs2(buf).1
}

/// A `KERN_PROCARGS2` buffer's arguments and environment entries.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn split_procargs2(buf: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    if buf.len() < 4 {
        return Default::default();
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut rest = &buf[4..];
    // The executable path.
    let end = rest.iter().position(|c| *c == 0).unwrap_or(rest.len());
    rest = &rest[end..];
    // Padding.
    let start = rest.iter().position(|c| *c != 0).unwrap_or(rest.len());
    rest = &rest[start..];
    let mut parts = rest.split(|c| *c == 0);
    let mut args = Vec::new();
    for _ in 0..argc {
        match parts.next() {
            Some(a) => args.push(a.to_vec()),
            None => return Default::default(),
        }
    }
    let env = parts
        .filter(|e| !e.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    (args, env)
}

/// Whether `env` has an entry equal to `entry`, compared whole.
pub fn has_entry(env: &[Vec<u8>], entry: &str) -> bool {
    env.iter().any(|e| e.as_slice() == entry.as_bytes())
}

/// A process found by [`sweep_job_processes`] or [`find_job_engines`]: its
/// pid, executable, working directory and listening TCP ports, as far as
/// they could be read. Never its arguments, which can hold secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub pid: i32,
    pub exe: Option<String>,
    pub cwd: Option<std::path::PathBuf>,
    /// The TCP ports it was listening on. Read only for a process that is
    /// signalled.
    pub ports: Vec<u16>,
}

impl Leftover {
    fn read(pid: i32, cwds: &std::collections::HashMap<i32, std::path::PathBuf>) -> Self {
        Leftover {
            pid,
            exe: exe_path(pid),
            cwd: cwds.get(&pid).cloned(),
            ports: Vec::new(),
        }
    }
}

impl std::fmt::Display for Leftover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {}", self.pid)?;
        if let Some(e) = &self.exe {
            write!(f, " {e}")?;
        }
        if let Some(c) = &self.cwd {
            write!(f, " in {}", c.display())?;
        }
        if !self.ports.is_empty() {
            let ports: Vec<String> = self.ports.iter().map(ToString::to_string).collect();
            let s = if ports.len() == 1 { "" } else { "s" };
            write!(f, " listening on port{s} {}", ports.join(" "))?;
        }
        Ok(())
    }
}

/// What [`sweep_job_processes`] found.
#[derive(Debug, Default)]
pub struct SweepReport {
    /// The job's processes, sent SIGKILL.
    pub killed: Vec<Leftover>,
    /// The job's processes left running because their executable name is on
    /// the `keep` list.
    pub kept: Vec<Leftover>,
    /// The job's processes, not on the `keep` list, that the last scan
    /// found and whose start time still read as found afterwards: SIGKILL
    /// did not end them within the rounds, `kill` failed, or they were
    /// outside the scope the sweep was given. One can also be in `killed`.
    pub left: Vec<Leftover>,
    /// Processes that are not the job's with their working directory in
    /// the job directory. Not signalled: one may be someone else's, such
    /// as a shell opened in the worktree.
    pub in_dir: Vec<Leftover>,
}

/// One read of the process table by [`scan_job_processes`]. Reading it
/// signals nothing.
#[derive(Debug, Default)]
pub struct Scan {
    /// The job's processes, with their start times.
    pub jobs: Vec<(i32, StartTime)>,
    /// The other processes with their working directory in the job
    /// directory, by pid.
    pub in_dir: Vec<Leftover>,
    /// The working directories read.
    cwds: std::collections::HashMap<i32, std::path::PathBuf>,
}

impl Scan {
    /// A [`Leftover`] for `pid`, with the working directory read by this
    /// scan.
    pub fn leftover(&self, pid: i32) -> Leftover {
        Leftover::read(pid, &self.cwds)
    }
}

/// End the processes job `job_id`'s worker left running, with SIGKILL, in
/// rounds until a round finds none (at most [`KILL_ROUNDS`]), and report
/// them and the other processes whose working directory is in `job_dir`.
/// Which processes are the job's is [`scan_job_processes`]'s rules. One
/// whose program name is in `keep` ([`is_named`]) is not signalled, and is
/// reported in [`SweepReport::kept`].
///
/// `scope`, when given, is a second bound at the point of the signal: a
/// process is signalled only if its working directory, read again just
/// before, is in `scope`. Tests pass their temporary directory, so a sweep
/// whose rules a mutation has broken cannot signal a process the test did
/// not start (the worker that runs the tests is itself a job, and its
/// processes look like a job's). The supervisor passes it only from a
/// debug build's [`crate::supervisor::Hooks`].
pub fn sweep_job_processes(
    job_id: &str,
    job_dir: &Path,
    worker_start: Option<&StartTime>,
    keep: &[String],
    scope: Option<&Path>,
) -> io::Result<SweepReport> {
    let scope = Scope::new(scope)?;
    let mut kept: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let mut report = SweepReport::default();
    let mut signalled: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let mut scan = scan_job_processes(job_id, job_dir, worker_start)?;
    for _ in 0..KILL_ROUNDS {
        let mut any = false;
        for &(pid, ref start) in &scan.jobs {
            if is_named(pid, keep) {
                if kept.insert(pid) {
                    report.kept.push(scan.leftover(pid));
                }
                continue;
            }
            // Read before the kill, and only once per process.
            let found = (!signalled.contains(&pid)).then(|| {
                let mut l = scan.leftover(pid);
                l.ports = listening_ports(pid);
                l
            });
            if !signal_process(pid, start, libc::SIGKILL, &scope) {
                continue;
            }
            if let Some(l) = found {
                signalled.insert(pid);
                report.killed.push(l);
            }
            any = true;
        }
        if !any {
            break;
        }
        std::thread::sleep(KILL_ROUND_GAP);
        scan = scan_job_processes(job_id, job_dir, worker_start)?;
    }
    // The last scan can list a process that exited after the scan read it:
    // `signal_process` then sends nothing, the loop ends, and no later scan
    // drops it. Reading the start time again does (AB-195). A process
    // mid-exit can pass that read: on Linux, during an `exit_group` the
    // cwd link is already unreadable (so a scoped signal skips it, ending
    // the rounds) while the stat state is not yet Z, so it reads as
    // running. A second read after a round's gap settles it either way: by
    // then it is a zombie or gone, and a process that is genuinely left
    // still reads as found (AB-3757).
    let mut left: Vec<(i32, StartTime)> = scan
        .jobs
        .iter()
        .filter(|(p, start)| !kept.contains(p) && start_time(*p) == ProcRead::Found(start.clone()))
        .cloned()
        .collect();
    if !left.is_empty() {
        std::thread::sleep(KILL_ROUND_GAP);
        left.retain(|(p, start)| start_time(*p) == ProcRead::Found(start.clone()));
    }
    report.left = left.iter().map(|(p, _)| scan.leftover(*p)).collect();
    report.in_dir = std::mem::take(&mut scan.in_dir);
    Ok(report)
}

/// The bound [`sweep_job_processes`] and [`signal_process`] put on a
/// signal: with a directory, only a process whose working directory, read at
/// the signal, is in it.
pub struct Scope(Option<std::path::PathBuf>);

impl Scope {
    pub fn new(dir: Option<&Path>) -> io::Result<Self> {
        Ok(Scope(match dir {
            Some(d) => Some(d.canonicalize()?),
            None => None,
        }))
    }
}

/// Send `sig` to `pid` if it is in `scope` and its start time is still
/// `start`, so that a pid reused since it was found is not signalled.
/// Returns whether `kill` reported success.
pub fn signal_process(pid: i32, start: &StartTime, sig: libc::c_int, scope: &Scope) -> bool {
    let in_scope = match &scope.0 {
        None => true,
        Some(s) => cwd_of(pid).is_some_and(|c| c.starts_with(s)),
    };
    if !in_scope || start_time(pid) != ProcRead::Found(start.clone()) {
        return false;
    }
    #[cfg(debug_assertions)]
    if SKIP_KILL.with_borrow(|s| s.contains(&pid)) {
        return true;
    }
    // SAFETY: kill has no memory-safety preconditions.
    unsafe { libc::kill(pid, sig) == 0 }
}

#[cfg(debug_assertions)]
thread_local! {
    static SKIP_KILL: std::cell::RefCell<std::collections::HashSet<i32>> = Default::default();
}

/// Test hook, debug builds only: from now on, [`signal_process`] on this
/// thread reports success for `pid` without sending anything, as for a
/// process that SIGKILL does not end.
#[cfg(debug_assertions)]
pub fn skip_kill_for_test(pid: i32) {
    SKIP_KILL.with_borrow_mut(|s| s.insert(pid));
}

/// The names `pid` can be listed by: its executable's file name and, for
/// `git`, `git-<first argument>`, because git runs a builtin such as
/// `git-credential-cache--daemon` as `git credential-cache--daemon`.
fn program_names(pid: i32) -> Vec<String> {
    let Some(exe) = exe_path_raw(pid) else {
        return Vec::new();
    };
    // Linux appends this to the path of a binary that was replaced or
    // removed, which a rebuild does to a running server.
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    let Some(name) = Path::new(exe).file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let mut names = vec![name.to_string()];
    if name == "git"
        && let Some(sub) = arguments(pid).as_ref().and_then(|a| a.get(1))
    {
        names.push(format!("git-{}", String::from_utf8_lossy(sub)));
    }
    names
}

/// Whether one of `pid`'s program names ([`program_names`]) is in `list`.
pub fn is_named(pid: i32, list: &[String]) -> bool {
    program_names(pid).iter().any(|n| list.contains(n))
}

/// Executable names of the inference engines known without configuration.
pub const ENGINE_NAMES: [&str; 2] = ["llama-server", "ollama"];

/// The engines recognised by their command line, because they run as a
/// Python interpreter.
pub const ENGINE_MODULES: [&str; 3] = ["vllm", "mlx_lm.server", "sglang.launch_server"];

/// Whether a command line runs one of [`ENGINE_MODULES`]: as `-m <module>`
/// (or a submodule of it), as `argv[0]`, or as the script an interpreter
/// runs (the first argument that is not an option, given as a path). A module
/// name anywhere else, such as `pip install vllm`, does not count.
fn runs_engine_module(args: &[Vec<u8>]) -> bool {
    let args: Vec<_> = args.iter().map(|a| String::from_utf8_lossy(a)).collect();
    let file_name = |a: &str| a.rsplit('/').next().unwrap_or(a).to_string();
    let script = args.iter().skip(1).find(|a| !a.starts_with('-'));
    ENGINE_MODULES.iter().any(|m| {
        let module = |a: &str| {
            a.strip_prefix(m)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        args.first().is_some_and(|a| file_name(a) == *m)
            || script.is_some_and(|a| a.contains('/') && file_name(a) == *m)
            || args.windows(2).any(|w| w[0] == "-m" && module(&w[1]))
    })
}

/// A job's inference engine, found by [`find_job_engines`].
#[derive(Debug, Clone)]
pub struct Engine {
    pub process: Leftover,
    pub start: StartTime,
}

/// The processes of job `job_id` that are inference engines with a
/// listening TCP socket. A process is the job's here only when its
/// environment has the job's entry (rule 1 of [`scan_job_processes`]; the
/// second rule is for processes left after the worker). It is an engine when
/// a program name is in [`ENGINE_NAMES`] or `engines`, or its command line
/// runs one of [`ENGINE_MODULES`]. A name in `keep` is never taken. Signals
/// nothing.
pub fn find_job_engines(
    job_id: &str,
    job_dir: &Path,
    engines: &[String],
    keep: &[String],
) -> io::Result<Vec<Engine>> {
    let scan = scan_job_processes(job_id, job_dir, None)?;
    let mut out = Vec::new();
    for &(pid, ref start) in &scan.jobs {
        let ports = listening_ports(pid);
        if ports.is_empty() {
            continue;
        }
        let names = program_names(pid);
        if names.iter().any(|n| keep.contains(n)) {
            continue;
        }
        if names
            .iter()
            .any(|n| ENGINE_NAMES.contains(&n.as_str()) || engines.contains(n))
            || arguments(pid).is_some_and(|a| runs_engine_module(&a))
        {
            let mut process = scan.leftover(pid);
            process.ports = ports;
            out.push(Engine {
                process,
                start: start.clone(),
            });
        }
    }
    Ok(out)
}

/// The TCP ports `pid` is listening on, in ascending order; empty when they
/// cannot be read.
pub fn listening_ports(pid: i32) -> Vec<u16> {
    let mut ports = listening_ports_unsorted(pid);
    ports.sort_unstable();
    ports.dedup();
    ports
}

#[cfg(target_os = "macos")]
fn listening_ports_unsorted(pid: i32) -> Vec<u16> {
    // `struct socket_fdinfo` (<sys/proc_info.h>), which libc does not
    // declare: its size and the offsets of `psi.soi_kind` and, in
    // `psi.soi_proto.pri_tcp`, of `tcpsi_ini.insi_lport` and `tcpsi_state`.
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const SIZE: usize = 792;
    const KIND: usize = 256;
    const LPORT: usize = 268;
    const STATE: usize = 344;
    const SOCKINFO_TCP: i32 = 2;
    const TSI_S_LISTEN: i32 = 1;
    let item = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer asks for the size needed.
    let need =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return Vec::new();
    }
    // Room for descriptors opened between the two calls.
    let room = need as usize / item + 32;
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        room
    ];
    // SAFETY: the buffer is `room * item` bytes long.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (room * item) as libc::c_int,
        )
    };
    if got <= 0 {
        return Vec::new();
    }
    fds.truncate(got as usize / item);
    let mut ports = Vec::new();
    for fd in fds {
        if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
            continue;
        }
        let mut info = [0u8; SIZE];
        // SAFETY: the buffer is `SIZE` bytes long.
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDSOCKETINFO,
                info.as_mut_ptr().cast(),
                SIZE as libc::c_int,
            )
        };
        let int =
            |at: usize| i32::from_ne_bytes([info[at], info[at + 1], info[at + 2], info[at + 3]]);
        if n as usize == SIZE && int(KIND) == SOCKINFO_TCP && int(STATE) == TSI_S_LISTEN {
            // The port is in network byte order in the first two bytes.
            ports.push(u16::from_be_bytes([info[LPORT], info[LPORT + 1]]));
        }
    }
    ports
}

#[cfg(target_os = "linux")]
fn listening_ports_unsorted(pid: i32) -> Vec<u16> {
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    let sockets: std::collections::HashSet<String> = dir
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter_map(|l| {
            let l = l.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
            Some(l.to_string())
        })
        .collect();
    let mut ports = Vec::new();
    for table in ["tcp", "tcp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            // local_address is `<addr>:<port in hex>`; state 0A is LISTEN.
            if f.get(3) == Some(&"0A")
                && f.get(9).is_some_and(|i| sockets.contains(*i))
                && let Some(port) = f.get(1).and_then(|a| a.rsplit(':').next())
                && let Ok(port) = u16::from_str_radix(port, 16)
            {
                ports.push(port);
            }
        }
    }
    ports
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn listening_ports_unsorted(_pid: i32) -> Vec<u16> {
    Vec::new()
}

/// Find job `job_id`'s processes and the other processes whose working
/// directory is in `job_dir`, without signalling any. A process is the
/// job's when either:
///
/// 1. its environment has the whole entry `AUTOBAHN_WORKER=<job_id>`. The
///    supervisor sets it in the worker's environment, and every process the
///    worker starts inherits it, whatever its process group, session or
///    parent is by now; or
/// 2. its environment cannot be read or is empty, its working directory or
///    executable is in `job_dir`, it started at or after `worker_start`, it
///    has no controlling terminal, and the nearest of its ancestors whose
///    environment is readable and not empty, if there is one below pid 1,
///    has the job's entry. On macOS this user cannot read the environment
///    of an Apple platform binary (`/bin/bash`, `/bin/sh`), so the first
///    rule misses a shell script the worker orphaned. The ancestor
///    condition keeps out a shell whose nearest readable ancestor is not the
///    worker's: a shell the lead's `claude`, an editor or another job's
///    worker started in this job's directory. It does not keep out a
///    platform binary someone outside the job started there that was then
///    orphaned to pid 1; nothing left to read says whose it was.
///
/// A readable environment without the entry is never the job's. This
/// process and its ancestors are never the job's. With no `worker_start`,
/// only the first rule applies.
pub fn scan_job_processes(
    job_id: &str,
    job_dir: &Path,
    worker_start: Option<&StartTime>,
) -> io::Result<Scan> {
    let entry = format!("{}={job_id}", crate::dispatch::WORKER_ENV);
    scan_matching(job_dir, worker_start, |env| has_entry(env, &entry))
}

/// Whether the nearest ancestor of `pid` below pid 1 whose environment is
/// readable and not empty, if there is one, is marked by `marked`. An
/// ancestor whose environment cannot be read or is empty (a platform binary
/// on macOS, a process under `env -i`) is walked past. `parent` is the
/// process table's pid to parent pid.
///
/// The walk stops at the first readable environment whatever it holds: a
/// readable ancestor without the job's marker (the lead's `claude`, an
/// editor, a terminal, another job's worker) means the process is not the
/// worker's. Walking past it to pid 1 would take a shell such a process
/// opened in the job directory (AB-186).
fn no_other_jobs_ancestor(
    pid: i32,
    parent: &std::collections::HashMap<i32, i32>,
    marked: &impl Fn(&[Vec<u8>]) -> bool,
) -> bool {
    let mut seen = std::collections::HashSet::from([pid]);
    let mut at = pid;
    while let Some(&pp) = parent.get(&at) {
        if pp <= 1 || !seen.insert(pp) {
            return true;
        }
        if let ProcRead::Found(env) = environment(pp)
            && !env.is_empty()
        {
            return marked(&env);
        }
        at = pp;
    }
    true
}

/// Whether `pid`, started at `start`, is the job's by
/// [`scan_job_processes`]'s rules. `real` is the job directory, resolved;
/// `cwds` the working directories read this round.
fn is_jobs(
    pid: i32,
    start: &StartTime,
    worker_start: Option<&StartTime>,
    real: &Path,
    cwds: &std::collections::HashMap<i32, std::path::PathBuf>,
    parent: &std::collections::HashMap<i32, i32>,
    marked: &impl Fn(&[Vec<u8>]) -> bool,
) -> ProcRead<bool> {
    match environment(pid) {
        ProcRead::Gone => return ProcRead::Gone,
        ProcRead::Zombie => return ProcRead::Zombie,
        ProcRead::Found(env) if !env.is_empty() => return ProcRead::Found(marked(&env)),
        // Unreadable or empty: the second rule.
        _ => {}
    }
    let Some(w) = worker_start else {
        return ProcRead::Found(false);
    };
    let ours = start.at_or_after(w) == Some(true)
        && has_tty(pid) == ProcRead::Found(false)
        && (cwds.get(&pid).is_some_and(|c| c.starts_with(real))
            || exe_path_raw(pid).is_some_and(|e| Path::new(&e).starts_with(real)))
        && no_other_jobs_ancestor(pid, parent, marked);
    ProcRead::Found(ours)
}

/// [`scan_job_processes`] with the marker test `marked`.
fn scan_matching(
    job_dir: &Path,
    worker_start: Option<&StartTime>,
    marked: impl Fn(&[Vec<u8>]) -> bool,
) -> io::Result<Scan> {
    use std::collections::HashMap;
    let me = std::process::id() as i32;
    let real = job_dir.canonicalize()?;
    let all = all_processes()?;
    let protected = ancestors(&all, me);
    let parent: HashMap<i32, i32> = all.iter().map(|&(p, pp, _)| (p, pp)).collect();
    let mut scan = Scan {
        cwds: process_cwds()?.into_iter().collect(),
        ..Scan::default()
    };
    for &(pid, _, _) in &all {
        if pid <= 1 || protected.contains(&pid) {
            continue;
        }
        let ProcRead::Found(start) = start_time(pid) else {
            continue;
        };
        match is_jobs(
            pid,
            &start,
            worker_start,
            &real,
            &scan.cwds,
            &parent,
            &marked,
        ) {
            ProcRead::Found(true) => scan.jobs.push((pid, start)),
            ProcRead::Gone | ProcRead::Zombie => {}
            _ => {
                if scan.cwds.get(&pid).is_some_and(|c| c.starts_with(&real)) {
                    let l = scan.leftover(pid);
                    scan.in_dir.push(l);
                }
            }
        }
    }
    scan.in_dir.sort_by_key(|l| l.pid);
    Ok(scan)
}

/// `pid`'s working directory, read now.
fn cwd_of(pid: i32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: as in `process_cwds`.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            )
        };
        if got != size {
            return None;
        }
        let bytes: Vec<u8> = info
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|c| *c as u8)
            .take_while(|b| *b != 0)
            .collect();
        (!bytes.is_empty()).then(|| std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
}

/// `me` and its ancestors in the process table `all`, as (pid, parent
/// pid, group).
fn ancestors(all: &[(i32, i32, i32)], me: i32) -> std::collections::HashSet<i32> {
    let parent: std::collections::HashMap<i32, i32> =
        all.iter().map(|&(p, pp, _)| (p, pp)).collect();
    let mut out = std::collections::HashSet::from([me]);
    let mut at = me;
    while let Some(&pp) = parent.get(&at) {
        if pp <= 1 || !out.insert(pp) {
            break;
        }
        at = pp;
    }
    out
}

/// What a group kill did.
#[derive(Debug, Default)]
pub struct KillReport {
    /// Whether any member matched.
    pub matched: bool,
    /// Pids that could not be read, or still matched, when the rounds ran
    /// out.
    pub left: Vec<i32>,
    /// Each pid sent SIGKILL, once, with its executable path as read just
    /// before the first signal.
    pub killed: Vec<(i32, Option<String>)>,
}

/// The rounds of a group kill, and the wait between them.
pub const KILL_ROUNDS: usize = 50;
pub const KILL_ROUND_GAP: Duration = Duration::from_millis(100);

/// Kill the members of group `pgid` for which `matches(pid, start, env)`
/// is true, with SIGKILL, repeating until a round is complete and finds no
/// match, at most [`KILL_ROUNDS`] rounds. `start` is the member's start
/// time if it could be read. `env` is `None` when the environment could not
/// be read; `matches` decides whether such a member matches anyway (the
/// worker, by pid and start time), and if it does not the round is
/// incomplete. `before_first_kill` runs once, before the first kill.
pub fn kill_group_matching(
    pgid: i32,
    mut matches: impl FnMut(i32, Option<&StartTime>, Option<&[Vec<u8>]>) -> bool,
    mut before_first_kill: impl FnMut(),
) -> KillReport {
    let mut report = KillReport::default();
    let mut warned = false;
    for round in 0..KILL_ROUNDS {
        if round > 0 {
            std::thread::sleep(KILL_ROUND_GAP);
        }
        let members = match group_members(pgid) {
            Ok(m) => m,
            Err(_) => {
                report.left = vec![pgid];
                continue;
            }
        };
        let mut complete = true;
        let mut found = Vec::new();
        let mut unreadable = Vec::new();
        for pid in members {
            let start = match start_time(pid) {
                ProcRead::Found(s) => Some(s),
                ProcRead::Gone | ProcRead::Zombie => continue,
                ProcRead::Failed => None,
            };
            let env = match environment(pid) {
                ProcRead::Found(e) if !e.is_empty() => Some(e),
                ProcRead::Gone | ProcRead::Zombie => continue,
                _ => None,
            };
            if matches(pid, start.as_ref(), env.as_deref()) {
                found.push(pid);
            } else if env.is_none() {
                complete = false;
                unreadable.push(pid);
            }
        }
        if !found.is_empty() {
            report.matched = true;
            if !warned {
                before_first_kill();
                warned = true;
            }
            for pid in &found {
                if !report.killed.iter().any(|(p, _)| p == pid) {
                    report.killed.push((*pid, exe_path(*pid)));
                }
                // SAFETY: kill has no memory-safety preconditions.
                unsafe {
                    libc::kill(*pid, libc::SIGKILL);
                }
            }
        }
        if complete && found.is_empty() {
            report.left.clear();
            return report;
        }
        report.left = found.into_iter().chain(unreadable).collect();
    }
    report
}

/// Kill what is left of a worker's group: the worker itself (pid and start
/// time) and every member whose environment has `AUTOBAHN_WORKER=<id>`.
pub fn kill_worker_group(
    worker_pid: i32,
    worker_start: &StartTime,
    job_id: &str,
    before_first_kill: impl FnMut(),
) -> KillReport {
    let entry = format!("{}={job_id}", crate::dispatch::WORKER_ENV);
    kill_group_matching(
        worker_pid,
        |pid, start, env| {
            (pid == worker_pid && start == Some(worker_start))
                || env.is_some_and(|e| has_entry(e, &entry))
        },
        before_first_kill,
    )
}

/// Kill the members of a dead owner's group whose environment has
/// `AUTOBAHN_SUPERVISOR=<id>`. Skipped on Linux when `owner_start` was read
/// in another boot.
pub fn kill_owner_group(
    owner_pid: i32,
    owner_start: Option<&StartTime>,
    job_id: &str,
) -> KillReport {
    if let (Some(then), Some(now)) = (owner_start.and_then(|s| s.boot_id()), current_boot_id())
        && then != now
    {
        return KillReport::default();
    }
    let entry = format!("{SUPERVISOR_ENV}={job_id}");
    kill_group_matching(
        owner_pid,
        |_, _, env| env.is_some_and(|e| has_entry(e, &entry)),
        || {},
    )
}

/// A watch on a process that is not this process's child, for recovery's
/// watch of a live worker (docs/design.md, "Stage 2", S6): a kqueue with
/// `EVFILT_PROC`/`NOTE_EXIT` on macOS, a pidfd on Linux.
pub struct ExitWatch {
    fd: OwnedFd,
}

/// What opening an [`ExitWatch`] found.
pub enum WatchOpen {
    Watching(ExitWatch),
    /// The process with that pid and start time has exited.
    Exited,
}

impl ExitWatch {
    /// Watch `pid` if it is the process that started at `start`. The watch
    /// is registered first, then the start time is read and compared, then
    /// the watch is polled: an exit already pending means the start time
    /// read was a reused pid's. On Linux, a `start` from another boot is
    /// exited without any call.
    pub fn open(pid: i32, start: &StartTime) -> io::Result<WatchOpen> {
        if let (Some(then), Some(now)) = (start.boot_id(), current_boot_id())
            && then != now
        {
            return Ok(WatchOpen::Exited);
        }
        let w = match Self::register(pid)? {
            Some(w) => w,
            None => return Ok(WatchOpen::Exited),
        };
        match start_time(pid) {
            ProcRead::Found(s) if &s == start => {}
            _ => return Ok(WatchOpen::Exited),
        }
        if w.wait(Duration::ZERO)? {
            return Ok(WatchOpen::Exited);
        }
        Ok(WatchOpen::Watching(w))
    }

    #[cfg(target_os = "macos")]
    fn register(pid: i32) -> io::Result<Option<Self>> {
        // SAFETY: kqueue has no preconditions; the descriptor is owned below.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `kq` is a new descriptor this function owns.
        let fd = unsafe { OwnedFd::from_raw_fd(kq) };
        let _ = set_cloexec(kq);
        let ev = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change, no events out.
        let r = unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        Ok(Some(Self { fd }))
    }

    #[cfg(target_os = "linux")]
    fn register(pid: i32) -> io::Result<Option<Self>> {
        // SAFETY: pidfd_open takes a pid and flags and returns a descriptor.
        let r = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        let raw = r as i32;
        let _ = set_cloexec(raw);
        // SAFETY: `raw` is a new descriptor this function owns.
        Ok(Some(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        }))
    }

    /// Wait up to `timeout` for the process to exit. Returns whether it has.
    #[cfg(target_os = "macos")]
    pub fn wait(&self, timeout: Duration) -> io::Result<bool> {
        let ts = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        // SAFETY: all-zero bytes are a valid kevent.
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: no changes, at most one event out.
            let n =
                unsafe { libc::kevent(self.fd.as_raw_fd(), std::ptr::null(), 0, &mut out, 1, &ts) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(n > 0);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn wait(&self, timeout: Duration) -> io::Result<bool> {
        let mut p = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one pollfd.
            let n =
                unsafe { libc::poll(&mut p, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(n > 0);
        }
    }
}

/// Whether a Linux kernel `release` (`uname -r`) is 5.3 or later, the first
/// with `pidfd_open` (S11). Major and minor are compared as numbers.
pub fn kernel_has_pidfd(release: &str) -> bool {
    let mut it = release
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u64>().unwrap_or(0));
    let major = it.next().unwrap_or(0);
    let minor = it.next().unwrap_or(0);
    (major, minor) >= (5, 3)
}

/// On Linux, refuse a kernel older than 5.3: recovery could not watch the
/// job's worker. `Ok` elsewhere.
pub fn check_kernel() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: all-zero bytes are a valid utsname, which uname fills.
        let mut u: libc::utsname = unsafe { std::mem::zeroed() };
        // SAFETY: uname writes one utsname.
        if unsafe { libc::uname(&mut u) } == 0 {
            // SAFETY: uname NUL-terminates `release`.
            let release = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            if !kernel_has_pidfd(&release) {
                anyhow::bail!(
                    "autobahn-client needs Linux 5.3 or later for pidfd_open; this kernel is \
                     {release}"
                );
            }
        }
    }
    Ok(())
}

/// Set in the environment of a job's supervisor and recovery processes to
/// the job id.
pub const SUPERVISOR_ENV: &str = "AUTOBAHN_SUPERVISOR";

/// Open (creating it) and try to lock `path` with `flock(LOCK_EX |
/// LOCK_NB)` through a new open file description. `Ok(None)` when another
/// open file description holds the lock.
pub fn try_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    // SAFETY: flock has no memory-safety preconditions.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(f));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(e)
    }
}

/// Like [`try_lock`] for an existing file only: `Ok(None)` also when the
/// file does not exist. Opens the file read-only (`flock` does not need
/// write access), so a sandboxed worker, which may not write the state
/// directory, can still ask whether a job's supervisor is alive (AB-87).
pub fn try_lock_existing(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // SAFETY: flock has no memory-safety preconditions.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(f));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(e)
    }
}

/// Block until `f` holds an exclusive `flock`.
pub fn lock_blocking(f: &File) -> io::Result<()> {
    loop {
        // SAFETY: flock has no memory-safety preconditions.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Set `FD_CLOEXEC` on `fd`.
pub fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl has no memory-safety preconditions.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A pipe whose ends are both close-on-exec: (read, write).
pub fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors into `fds`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and are owned here.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    set_cloexec(r.as_raw_fd())?;
    set_cloexec(w.as_raw_fd())?;
    Ok((r, w))
}

/// Descriptors moved to 10 or above, ready to be placed at their targets in
/// a child by [`FdPlacement::pre_exec`]. Dropping it closes the moved
/// copies, which the parent does once `spawn` has returned.
pub struct FdPlacement {
    moved: Vec<(OwnedFd, RawFd)>,
}

impl FdPlacement {
    /// Duplicate each source to a descriptor of 10 or above with
    /// `F_DUPFD_CLOEXEC`. The move guarantees that no source equals its
    /// target and that placing one target cannot overwrite another source,
    /// so each `dup2` in the child clears `FD_CLOEXEC` on its target.
    pub fn new(pairs: &[(RawFd, RawFd)]) -> io::Result<Self> {
        let mut moved = Vec::new();
        for (source, target) in pairs {
            // SAFETY: fcntl has no memory-safety preconditions.
            let fd = unsafe { libc::fcntl(*source, libc::F_DUPFD_CLOEXEC, 10) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` was just created and is owned here.
            moved.push((unsafe { OwnedFd::from_raw_fd(fd) }, *target));
        }
        Ok(Self { moved })
    }

    /// The closure to run in the child before `exec`: `dup2` each moved
    /// copy to its target.
    pub fn pre_exec(&self) -> impl FnMut() -> io::Result<()> + Send + Sync + 'static {
        let pairs: Vec<(RawFd, RawFd)> = self
            .moved
            .iter()
            .map(|(fd, target)| (fd.as_raw_fd(), *target))
            .collect();
        move || {
            for (fd, target) in &pairs {
                // SAFETY: dup2 is async-signal-safe and has no memory-safety
                // preconditions.
                if unsafe { libc::dup2(*fd, *target) } < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }
    }
}

/// The working directory of every process this user can read, as (pid,
/// cwd). A process whose cwd cannot be read (another user's, or one that
/// exited meanwhile) is left out. An error means the process list itself
/// could not be read.
pub fn process_cwds() -> io::Result<Vec<(i32, std::path::PathBuf)>> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut out = Vec::new();
        for (pid, _, _) in all_processes()? {
            // SAFETY: a zeroed proc_vnodepathinfo is a valid value, and the
            // size passed is its size.
            let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDVNODEPATHINFO,
                    0,
                    (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                    size,
                )
            };
            if got != size {
                continue;
            }
            // `vip_path` is a MAXPATHLEN buffer split into 32 rows.
            let bytes: Vec<u8> = info
                .pvi_cdir
                .vip_path
                .iter()
                .flatten()
                .map(|c| *c as u8)
                .take_while(|b| *b != 0)
                .collect();
            if !bytes.is_empty() {
                out.push((
                    pid,
                    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)),
                ));
            }
        }
        Ok(out)
    }
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        for e in std::fs::read_dir("/proc")?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if let Ok(cwd) = std::fs::read_link(e.path().join("cwd")) {
                out.push((pid, cwd));
            }
        }
        Ok(out)
    }
}

/// The processes whose working directory is `dir` or inside it, this one
/// included. `dir` is compared after resolving symlinks (on macOS `/var`
/// is `/private/var`, and the kernel reports the resolved path).
pub fn pids_with_cwd_under(dir: &Path) -> io::Result<Vec<i32>> {
    let real = dir.canonicalize()?;
    Ok(process_cwds()?
        .into_iter()
        .filter(|(_, cwd)| cwd.starts_with(&real))
        .map(|(pid, _)| pid)
        .collect())
}

/// Whether `pid` exists (`kill(pid, 0)` does not fail with `ESRCH`).
pub fn pid_exists(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Whether `kill(pid, 0)` fails with `EPERM`: the pid exists and belongs to
/// a process this user may not signal, so it is another user's process.
pub fn pid_not_ours(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only checks.
    let r = unsafe { libc::kill(pid, 0) };
    r != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// 4 random bytes as 8 hex digits, from the OS's entropy source.
pub fn random_hex() -> String {
    let mut b = [0u8; 4];
    // SAFETY: getentropy writes `b.len()` bytes into `b`.
    let ok = unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) } == 0;
    if !ok {
        // Never expected; fall back to the clock's nanoseconds.
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        b = n.to_ne_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S49: pid 1 runs as root, so for any other user it is another
    /// user's process; this process is not.
    #[test]
    fn another_users_pid_is_not_ours() {
        assert!(!pid_not_ours(std::process::id() as i32));
        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } != 0 {
            assert!(pid_not_ours(1));
        }
    }

    /// S30: kernel releases are compared by number, not as text.
    #[test]
    fn kernel_releases_are_compared_by_number() {
        assert!(!kernel_has_pidfd("5.2.21"));
        for r in ["5.3.0", "5.10.0-foo", "6.1.0"] {
            assert!(kernel_has_pidfd(r), "{r}");
        }
    }

    /// S21: a start time recorded in another boot is not this process,
    /// even with this process's pid and ticks.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_start_time_from_another_boot_has_exited() {
        let pid = std::process::id() as i32;
        let ProcRead::Found(StartTime::Linux { ticks, .. }) = start_time(pid) else {
            panic!("no start time for this process");
        };
        let other = StartTime::Linux {
            ticks,
            boot_id: "00000000-0000-0000-0000-000000000000".into(),
        };
        assert!(matches!(
            ExitWatch::open(pid, &other).unwrap(),
            WatchOpen::Exited
        ));
        // The identity test itself (recovery's `same_process`, the group
        // kills) compares the whole value, boot id included.
        let ProcRead::Found(now) = start_time(pid) else {
            panic!("no start time for this process");
        };
        assert_ne!(now, other);
    }

    /// A worker group 100 (worker 100, MCP server 101), a tool call 110 in
    /// group 110 under the worker, its grandchild 111 that moved to group
    /// 120 with an orphaned member 121 (parent init), an unrelated group
    /// 200, and the caller 50 in group 40 whose parent 30 is in group 20.
    /// The caller's own group is `getpgrp()`, so the test's real group is
    /// never used as a pid here.
    #[test]
    fn outside_groups_follows_descendants_and_skips_the_callers_groups() {
        let all = [
            (30, 1, 20),
            (50, 30, 40),
            (100, 50, 100),
            (101, 100, 100),
            (110, 100, 110),
            (111, 110, 120),
            (121, 1, 120),
            (200, 1, 200),
        ];
        let o = outside_groups_in(&all, 100, 50, started_at_pid);
        assert_eq!(o.pgids, vec![110, 120]);
        assert_eq!(o.pids.get(&111), Some(&at(111)));
        let mut pids: Vec<i32> = o.pids.into_keys().collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![110, 111, 121]);
    }

    /// A descendant in the caller's group (40), its parent's group (20) or
    /// group 1 is never returned.
    #[test]
    fn outside_groups_never_returns_the_callers_or_its_ancestors_groups() {
        let all = [
            (30, 1, 20),
            (50, 30, 40),
            (100, 50, 100),
            (110, 100, 40),
            (111, 100, 20),
            (112, 100, 1),
        ];
        let o = outside_groups_in(&all, 100, 50, started_at_pid);
        assert!(o.pgids.is_empty(), "{o:?}");
    }

    /// A start time named after `n`.
    fn at(n: i32) -> StartTime {
        StartTime::Macos(format!("{n}.0"))
    }

    fn started_at_pid(pid: i32) -> ProcRead<StartTime> {
        ProcRead::Found(at(pid))
    }

    /// Group 110 was recorded with its leader 110 started at time 110. A
    /// group whose only member now is pid 110 started at another time (the
    /// pid and group id were reused) is not matched; the same process is.
    #[test]
    fn outside_groups_matches_a_member_by_pid_and_start_time() {
        let o = OutsideGroups {
            pgids: vec![110],
            pids: [(110, at(110))].into_iter().collect(),
        };
        assert!(o.has_recorded_member(&[110], started_at_pid));
        assert!(!o.has_recorded_member(&[110], |_| ProcRead::Found(at(999))));
        assert!(!o.has_recorded_member(&[110], |_| ProcRead::Gone));
        assert!(!o.has_recorded_member(&[111], started_at_pid));
    }

    #[test]
    fn procargs2_parses_the_environment_after_argv() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/bin/sh\0\0\0\0sh\0-c\0A=1\0AUTOBAHN_WORKER=x-1\0\0ptr_munge=\0");
        let env = parse_procargs2(&b);
        assert!(has_entry(&env, "AUTOBAHN_WORKER=x-1"));
        assert!(!has_entry(&env, "AUTOBAHN_WORKER=x-10"));
        assert!(!has_entry(&env, "-c"));
    }

    #[test]
    fn own_start_time_is_stable() {
        let me = std::process::id() as i32;
        let a = start_time(me);
        let b = start_time(me);
        assert!(matches!(a, ProcRead::Found(_)), "{a:?}");
        assert_eq!(a, b);
    }
}

// ---------------------------------------------------------------------------
// Who sent a signal.

/// The sender a `SA_SIGINFO` handler saw: `si_pid` and `si_uid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalSender {
    pub pid: i32,
    pub uid: u32,
    /// The sender's executable path, if it could still be read. Never its
    /// arguments.
    #[serde(default)]
    pub exe: Option<String>,
}

impl SignalSender {
    /// `pid 123 (uid 501: /path/to/cmd)`.
    pub fn describe(&self) -> String {
        match &self.exe {
            Some(c) => format!("pid {} (uid {}: {c})", self.pid, self.uid),
            None => format!("pid {} (uid {})", self.pid, self.uid),
        }
    }
}

const SENDER_UNSET: u64 = u64::MAX;

/// One slot per signal, written by the handler and read outside it.
/// Packed as `pid << 32 | uid`; the first sender stays.
pub struct SenderSlot(std::sync::atomic::AtomicU64);

impl SenderSlot {
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicU64::new(SENDER_UNSET))
    }

    /// Async-signal-safe: one atomic compare-exchange.
    fn store(&self, pid: i32, uid: u32) {
        use std::sync::atomic::Ordering;
        let v = ((pid as u32 as u64) << 32) | uid as u64;
        let _ = self
            .0
            .compare_exchange(SENDER_UNSET, v, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// The recorded sender, with its executable path resolved now. A signal
    /// with `si_pid` 0 (sent by the kernel or the terminal) has no sender.
    pub fn get(&self) -> Option<SignalSender> {
        let v = self.0.load(std::sync::atomic::Ordering::SeqCst);
        if v == SENDER_UNSET {
            return None;
        }
        let pid = (v >> 32) as u32 as i32;
        if pid <= 0 {
            return None;
        }
        Some(SignalSender {
            pid,
            uid: v as u32,
            exe: exe_path(pid),
        })
    }
}

impl Default for SenderSlot {
    fn default() -> Self {
        Self::new()
    }
}

pub static SIGTERM_SENDER: SenderSlot = SenderSlot::new();
pub static SIGINT_SENDER: SenderSlot = SenderSlot::new();

static PREV_TERM: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PREV_INT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static PREV_TERM_INFO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PREV_INT_INFO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn sender_handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    use std::sync::atomic::Ordering::SeqCst;
    let (slot, prev, has_info) = if sig == libc::SIGTERM {
        (&SIGTERM_SENDER, &PREV_TERM, &PREV_TERM_INFO)
    } else {
        (&SIGINT_SENDER, &PREV_INT, &PREV_INT_INFO)
    };
    if !info.is_null() {
        // SAFETY: with SA_SIGINFO the kernel passes a valid siginfo_t.
        let (pid, uid) = unsafe { ((*info).si_pid(), (*info).si_uid()) };
        slot.store(pid, uid);
    }
    let p = prev.load(SeqCst);
    // 0 is SIG_DFL and 1 is SIG_IGN; neither is a function to call.
    if p > 1 {
        // SAFETY: `p` was the handler installed before ours, with the
        // signature its SA_SIGINFO flag says.
        unsafe {
            if has_info.load(SeqCst) {
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    std::mem::transmute(p);
                f(sig, info, ctx);
            } else {
                let f: extern "C" fn(libc::c_int) = std::mem::transmute(p);
                f(sig);
            }
        }
    }
}

/// Wrap the current SIGTERM and SIGINT handlers (tokio's, installed first)
/// with one that records `si_pid` and `si_uid` and then calls them. Calling
/// it twice installs once.
pub fn install_sender_capture() -> io::Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DONE.swap(true, SeqCst) {
        return Ok(());
    }
    for (sig, prev, has_info) in [
        (libc::SIGTERM, &PREV_TERM, &PREV_TERM_INFO),
        (libc::SIGINT, &PREV_INT, &PREV_INT_INFO),
    ] {
        // SAFETY: plain sigaction calls on zeroed structs.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            prev.store(old.sa_sigaction, SeqCst);
            has_info.store(old.sa_flags & libc::SA_SIGINFO != 0, SeqCst);
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = sender_handler as *const () as usize;
            new.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut new.sa_mask);
            if libc::sigaction(sig, &new, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// The longest executable path stored in a `SignalSender`, in bytes.
pub const EXE_CAP: usize = 256;

/// `s` cut to at most `cap` bytes at a char boundary.
pub fn truncate_at_boundary(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// A process's executable path, best effort: `None` if it is gone or
/// unreadable. Never its arguments, which can hold secrets.
pub fn exe_path(pid: i32) -> Option<String> {
    let p = exe_path_raw(pid)?;
    if p.is_empty() {
        return None;
    }
    Some(truncate_at_boundary(&p, EXE_CAP))
}

#[cfg(target_os = "linux")]
fn exe_path_raw(pid: i32) -> Option<String> {
    let p = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(p.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn exe_path_raw(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: proc_pidpath writes at most the buffer size.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exe_path_raw(_pid: i32) -> Option<String> {
    None
}

#[cfg(test)]
mod engine_tests {
    use super::*;

    #[test]
    fn engines_are_recognised_by_command_line() {
        let is = |args: &[&str]| {
            let args: Vec<Vec<u8>> = args.iter().map(|a| a.as_bytes().to_vec()).collect();
            runs_engine_module(&args)
        };
        for yes in [
            &["python3", "-m", "vllm.entrypoints.openai.api_server"][..],
            &["python", "/venv/bin/vllm", "serve", "some/model"],
            &["vllm", "serve"],
            &["python", "-u", "-m", "mlx_lm.server", "--port", "1"],
            &["/opt/py/bin/python", "/opt/py/bin/mlx_lm.server"],
            &["python", "-m", "sglang.launch_server"],
        ] {
            assert!(is(yes), "{yes:?}");
        }
        for no in [
            &["pip", "install", "vllm"][..],
            &["grep", "-r", "vllm", "."],
            &["python", "-m", "vllm_tests"],
            &["python", "-m", "mlx_lm.generate"],
            &["python", "server.py", "--root", "/src/vllm"],
            &["cargo", "test", "sglang.launch_server"],
        ] {
            assert!(!is(no), "{no:?}");
        }
    }

    #[test]
    fn a_listening_socket_is_reported_with_its_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let me = std::process::id() as i32;
        assert!(listening_ports(me).contains(&port));
        drop(l);
        assert!(!listening_ports(me).contains(&port));
    }
}

#[cfg(test)]
mod sender_tests {
    use super::*;

    #[test]
    fn exe_path_is_capped_at_a_char_boundary() {
        let long = "é".repeat(300);
        let t = truncate_at_boundary(&long, EXE_CAP);
        assert_eq!(t.len(), 256);
        assert_eq!(truncate_at_boundary(&long, 255).len(), 254);
        assert_eq!(truncate_at_boundary("abc", 256), "abc");
        assert_eq!(
            truncate_at_boundary(&"a".repeat(400), EXE_CAP).len(),
            EXE_CAP
        );
    }

    /// `exe_path` caps a real process's path, not only the helper.
    #[test]
    fn exe_path_caps_a_long_executable_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut long = dir.path().to_path_buf();
        while long.as_os_str().len() <= EXE_CAP + 20 {
            long.push("d".repeat(40));
        }
        std::fs::create_dir_all(&long).unwrap();
        let bin = long.join("sleeper");
        // Copied by a `cp` child: during `std::fs::copy`, a child forked by
        // another test thread inherits the write descriptor until its own
        // exec, and the exec below fails with ETXTBSY while it does
        // (AB-1281, AB-1307).
        let st = std::process::Command::new("cp")
            .arg("/bin/sleep")
            .arg(&bin)
            .status()
            .unwrap();
        assert!(st.success(), "cp: {st}");
        let mut child = std::process::Command::new(&bin).arg("20").spawn().unwrap();
        // On Linux with glibc, spawn uses posix_spawn, whose CLONE_VM|CLONE_VFORK
        // child releases this process inside execve, before the child switches
        // to its new mm. Until it does, /proc/<pid>/exe names this test binary.
        // If the child is preempted after waking us (likely when CPUs are
        // oversubscribed), the switch waits until it runs again, so the first
        // read can see our own path. Poll until a readable path that is not
        // ours appears (bounded).
        let own = exe_path(std::process::id() as i32);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let got = loop {
            let got = exe_path(child.id() as i32);
            if (got.is_some() && got != own) || std::time::Instant::now() >= deadline {
                break got;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let _ = child.kill();
        let _ = child.wait();
        let got = got.expect("the child's path");
        assert!(got.len() <= EXE_CAP, "{} bytes", got.len());
        // The real path may be canonicalised (/private/var on macOS).
        let real = std::fs::canonicalize(&bin).unwrap();
        let real = real.to_string_lossy();
        assert!(real.len() > EXE_CAP);
        assert!(
            real.starts_with(&got) || bin.to_string_lossy().starts_with(&got),
            "{got} is not a prefix of {real}"
        );
    }

    #[test]
    fn a_signal_from_pid_zero_records_no_sender() {
        let slot = SenderSlot::new();
        slot.store(0, 0);
        assert_eq!(slot.get(), None);
    }

    #[test]
    fn a_sender_records_pid_uid_and_path() {
        let slot = SenderSlot::new();
        let me = std::process::id() as i32;
        slot.store(me, 77);
        let s = slot.get().unwrap();
        assert_eq!((s.pid, s.uid), (me, 77));
        assert!(s.exe.is_some());
    }
}
