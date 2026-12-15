//! Markdown helpers shared by the server (attention items) and the client
//! (brief job status).

/// The text under the `#` heading named `name` (case-insensitive, optional
/// trailing colon and closing `#`s), up to the next heading of the same or a
/// higher level. A line of only `#`s is a heading with no text. Setext
/// headings are not recognised, and a line indented more than three spaces or
/// by a tab is not a heading or label. Only if there is
/// no such `#` heading, a bold label counts as one, below every `#` level: a
/// line that is only `**Name**` or `**Name:**`, or that starts with
/// `**Name:**` or `**Name**:` followed by text, which is the first line of the
/// section. A bold-label section ends at the next heading or bold label.
/// Lines inside fenced code blocks are not headings; a fence closes only on a
/// line of the same character, at least as long, with nothing after it. None
/// if there is no such heading.
pub fn section(body: &str, name: &str) -> Option<String> {
    section_in(body, name, false).or_else(|| section_in(body, name, true))
}

fn section_in(body: &str, name: &str, bold_labels: bool) -> Option<String> {
    let mut level = None;
    let mut out: Vec<&str> = Vec::new();
    // The open fence's character and length.
    let mut fence: Option<(char, usize)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        // Lines inside a fenced code block are never headings.
        let marker = fence_marker(line);
        let in_code = match (fence, marker) {
            (Some((c, n)), Some((mc, mn, closes))) if mc == c && mn >= n && closes => {
                fence = None;
                true
            }
            (Some(_), _) => true,
            (None, Some((mc, mn, _))) => {
                fence = Some((mc, mn));
                true
            }
            (None, None) => false,
        };
        if in_code {
            if level.is_some() {
                out.push(line);
            }
            continue;
        }
        // More than three spaces or a tab of indent is code, not a bold label
        // (atx_heading applies the same rule to `#` headings).
        let indent = line.len() - line.trim_start_matches(' ').len();
        let indented = indent > 3 || line[indent..].starts_with('\t');
        let atx = atx_heading(line);
        let mut heading = atx.is_some();
        let mut hashes = atx.map_or(0, |(h, _)| h);
        let mut text = atx.map_or("", |(_, t)| t);
        // A bold label, `**Open questions:**`, optionally followed by text.
        // Text after the label counts only when a colon ends the label.
        let mut rest = "";
        if bold_labels
            && !indented
            && !heading
            && let Some(after) = trimmed.strip_prefix("**")
            && let Some(close) = after.find("**")
        {
            let label = after[..close].trim();
            let tail = &after[close + 2..];
            let colon = label.ends_with(':') || tail.starts_with(':');
            let tail = tail.strip_prefix(':').unwrap_or(tail).trim();
            let inner = label.trim_end_matches(':').trim();
            if !inner.is_empty() && !inner.starts_with('*') && (tail.is_empty() || colon) {
                heading = true;
                hashes = 7;
                text = inner;
                rest = tail;
            }
        }
        if heading {
            match level {
                Some(l) if hashes <= l => break,
                Some(_) => {}
                None => {
                    let text = text.trim_end_matches(':').trim();
                    if text.eq_ignore_ascii_case(name) {
                        level = Some(hashes);
                        if !rest.is_empty() {
                            out.push(rest);
                        }
                    }
                    continue;
                }
            }
        }
        if level.is_some() {
            out.push(line);
        }
    }
    level.map(|_| out.join("\n").trim().to_string())
}

/// An ATX heading line: up to three spaces of indent, one or more '#', then a
/// space, a tab or the end of the line. Returns the level and the text, without
/// surrounding whitespace or an optional closing '#' sequence (spaces or tabs,
/// then only '#'s). A bare `##` is a heading with empty text.
pub fn atx_heading(line: &str) -> Option<(usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.chars().take_while(|&c| c == '#').count();
    let after = &rest[hashes..];
    if hashes == 0 || !(after.is_empty() || after.starts_with([' ', '\t'])) {
        return None;
    }
    let t = after.trim();
    let text = match t.trim_end_matches('#') {
        s if s.len() < t.len() && (s.is_empty() || s.ends_with([' ', '\t'])) => s.trim_end(),
        _ => t,
    };
    Some((hashes, text))
}

/// A code fence line: up to three spaces, then three or more '`' or '~'.
/// Returns the character, the run length, and whether nothing follows the run
/// (only such a line closes a fence). A '`' run followed by text containing
/// '`' is not a fence.
pub fn fence_marker(line: &str) -> Option<(char, usize, bool)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let s = &line[indent..];
    let c = s.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = s.chars().take_while(|&x| x == c).count();
    if n < 3 {
        return None;
    }
    let rest = &s[n..];
    if c == '`' && rest.contains('`') {
        return None;
    }
    Some((c, n, rest.trim().is_empty()))
}
