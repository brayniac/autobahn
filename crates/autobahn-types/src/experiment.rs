//! Experiment tasks' park lines (docs/design.md, "Experiments"): a worker
//! parks its task on SystemsLab experiments by writing
//! `autobahn-park: systemslab <id>` lines in its handoff. autobahn-client's
//! resume pass and the server's `lead_demand` both read them.

/// A park line in a handoff: this prefix, then one experiment id.
pub const PARK_PREFIX: &str = "autobahn-park: systemslab ";

/// A SystemsLab experiment id: a UUID, 8-4-4-4-12 hex digits.
pub fn is_experiment_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A line that says on purpose that a parked task's factory role should go
/// (AB-4670). It counts only in a handoff written by a trusted actor that may
/// accept tasks, with no job token; the server stores that as the handoff's
/// `drops_role` (docs/design.md, "Resuming a parked role job").
pub const DROP_ROLE_LINE: &str = "autobahn-role: none";

/// The lines of a markdown body outside fenced code blocks (opened by a line
/// starting with ```` ``` ```` or `~~~`), trimmed.
fn lines_outside_fences(body: &str) -> Vec<&str> {
    let mut out = Vec::new();
    // The open fence's character and length; it closes on a line of at
    // least as many of the same character (CommonMark).
    let mut fence: Option<(u8, usize)> = None;
    for l in body.lines() {
        let t = l.trim();
        let run = |c: u8| t.bytes().take_while(|&b| b == c).count();
        match fence {
            Some((c, n)) => {
                if run(c) >= n && t.bytes().all(|b| b == c) {
                    fence = None;
                }
                continue;
            }
            None => {
                let (bt, tl) = (run(b'`'), run(b'~'));
                if bt >= 3 {
                    fence = Some((b'`', bt));
                    continue;
                }
                if tl >= 3 {
                    fence = Some((b'~', tl));
                    continue;
                }
            }
        }
        out.push(t);
    }
    out
}

/// The experiment ids in a handoff's park lines, in order, without
/// duplicates. A park line is a line that, trimmed, starts with
/// [`PARK_PREFIX`] and is followed by one experiment id; any other line is
/// ignored, so a malformed id does not park the task. Lines inside a fenced
/// code block (opened by a line starting with ```` ``` ```` or `~~~`) are
/// not park lines, so a handoff that quotes one does not park.
pub fn parked_experiments(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in lines_outside_fences(body) {
        if let Some(id) = t.strip_prefix(PARK_PREFIX) {
            let id = id.trim().to_ascii_lowercase();
            if is_experiment_id(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Whether a handoff body has [`DROP_ROLE_LINE`] as a line of its own,
/// outside fenced code blocks, as [`parked_experiments`] reads park lines.
/// Whether it counts is the server's to say (`Handoff::drops_role`).
pub fn has_drop_role_line(body: &str) -> bool {
    lines_outside_fences(body).contains(&DROP_ROLE_LINE)
}
