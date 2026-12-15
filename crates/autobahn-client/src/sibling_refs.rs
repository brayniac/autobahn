//! Which other jobs of an attempt group a job's trajectory mentions, and
//! how each mention got there (docs/design.md, "Attempts are not
//! independent").
//!
//! A job's id is in its branch name and in the path of its job directory, so
//! a worker that fetched, listed or read another job's work has that job's
//! id in its trajectory. The search reads the trajectory files as the agent
//! wrote them and runs in the supervisor, because the server keeps no
//! trajectory for a project that is not opted in to training.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Read};
use std::path::PathBuf;

use autobahn_types::SiblingRef;
use serde_json::Value;

/// The longest line parsed. The rest of a longer one is searched unparsed.
const MAX_LINE: u64 = 64 * 1024 * 1024;

/// How an id got into a trajectory. In the order `sources` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    /// In the input of a tool call that is not to an autobahn MCP server.
    Input,
    /// In the result of an autobahn MCP server's tool.
    Server,
    /// In the result of any other tool.
    Other,
    /// In the model's own text with no earlier tool result containing it,
    /// or in a record the client has no rule for.
    Unclassified,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Input => "input",
            Source::Server => "server",
            Source::Other => "other",
            Source::Unclassified => "unclassified",
        }
    }
}

struct Search<'a> {
    siblings: &'a [String],
    /// `mcp__<server>__`, with `-` as `_`.
    prefixes: Vec<String>,
    found: BTreeMap<&'a str, BTreeSet<Source>>,
    /// The ids a tool result has contained so far.
    seen: BTreeSet<&'a str>,
    /// Claude Code: the tool of each `tool_use` id.
    tools: HashMap<String, String>,
    /// pi: the input of each `codemode` call whose result, which lists the
    /// tools the script called, has not come yet.
    scripts: HashMap<String, String>,
}

impl<'a> Search<'a> {
    fn ids_in(&self, text: &str) -> Vec<&'a str> {
        self.siblings
            .iter()
            .map(String::as_str)
            .filter(|id| text.contains(id))
            .collect()
    }

    fn add(&mut self, id: &'a str, s: Source) {
        self.found.entry(id).or_default().insert(s);
    }

    /// Whether `tool` is one of an autobahn MCP server's.
    fn is_server(&self, tool: &str) -> bool {
        let t = tool.replace('-', "_");
        self.prefixes.iter().any(|p| t.starts_with(p))
    }

    /// Text the model wrote, or a record with no rule: `unclassified`
    /// unless a tool result before it has the id.
    fn own(&mut self, text: &str) {
        for id in self.ids_in(text) {
            if !self.seen.contains(id) {
                self.add(id, Source::Unclassified);
            }
        }
    }

    fn input(&mut self, text: &str, server: bool) {
        if server {
            return self.own(text);
        }
        for id in self.ids_in(text) {
            self.add(id, Source::Input);
        }
    }

    fn result(&mut self, text: &str, server: bool) {
        let s = if server {
            Source::Server
        } else {
            Source::Other
        };
        for id in self.ids_in(text) {
            self.add(id, s);
            self.seen.insert(id);
        }
    }

    /// A line of Claude Code's `--output-format stream-json`.
    fn claude(&mut self, v: &Value) {
        let blocks = v["message"]["content"].as_array();
        match (v["type"].as_str(), blocks) {
            // Parts of a message that follows whole.
            (Some("stream_event"), _) => {}
            (Some("assistant" | "user"), Some(blocks)) => {
                for b in blocks {
                    match b["type"].as_str() {
                        Some("tool_use") => {
                            let name = b["name"].as_str().unwrap_or_default().to_string();
                            let server = self.is_server(&name);
                            if let Some(id) = b["id"].as_str() {
                                self.tools.insert(id.to_string(), name);
                            }
                            self.input(&b["input"].to_string(), server);
                        }
                        Some("tool_result") => {
                            let server = b["tool_use_id"]
                                .as_str()
                                .and_then(|i| self.tools.get(i))
                                .is_some_and(|n| self.is_server(n));
                            self.result(&b["content"].to_string(), server);
                        }
                        _ => self.own(&b.to_string()),
                    }
                }
            }
            _ => self.own(&v.to_string()),
        }
    }

    /// A line of a pi session file (pi 1.5.0, captured in
    /// `tests/fixtures/pi-mcp-tool-calls.jsonl`). A tool result carries its
    /// tool's name, `mcp__<server>__<tool>` for an MCP tool. With pi's
    /// default exposure the model reaches MCP tools only from `codemode`
    /// scripts, whose result lists the tools the script called in
    /// `details.calls`: it counts as the server's when every one is an
    /// autobahn server's.
    fn pi(&mut self, v: &Value) {
        let m = &v["message"];
        match (v["type"].as_str(), m["role"].as_str()) {
            (Some("message"), Some("assistant")) => {
                for b in m["content"].as_array().into_iter().flatten() {
                    if b["type"] != "toolCall" {
                        self.own(&b.to_string());
                        continue;
                    }
                    let name = b["name"].as_str().unwrap_or_default();
                    let input = b["arguments"].to_string();
                    match b["id"].as_str() {
                        Some(id) if name == "codemode" => {
                            self.scripts.insert(id.to_string(), input);
                        }
                        _ => {
                            let server = self.is_server(name);
                            self.input(&input, server);
                        }
                    }
                }
            }
            (Some("message"), Some("toolResult")) => {
                let name = m["toolName"].as_str().unwrap_or_default();
                let mut server = self.is_server(name);
                if name == "codemode" {
                    let calls: Vec<&Value> = m["details"]["calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .collect();
                    let of_server =
                        |c: &&Value| c["name"].as_str().is_some_and(|n| self.is_server(n));
                    server = !calls.is_empty() && calls.iter().all(of_server);
                    // An id the script computed is only in the call it made.
                    let nested: String = calls
                        .iter()
                        .filter(|c| !of_server(c))
                        .map(|c| c["args"].to_string())
                        .collect();
                    let script = m["toolCallId"]
                        .as_str()
                        .and_then(|i| self.scripts.remove(i))
                        .unwrap_or_default();
                    self.input(&script, server);
                    self.input(&nested, false);
                }
                self.result(&m["content"].to_string(), server);
            }
            // The prompt, which every job of the group has.
            (Some("message"), Some("user" | "system")) => {}
            _ => self.own(&v.to_string()),
        }
    }
}

/// Search the trajectory `files` for `siblings`, the ids of the group's
/// other jobs. `servers` are the names the worker's agent has the autobahn
/// MCP servers under. One entry per id found. `None` when there is no
/// trajectory to search or a file cannot be read.
pub fn search(
    files: &[PathBuf],
    format: Option<&str>,
    siblings: &[String],
    servers: &[String],
) -> Option<Vec<SiblingRef>> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut s = Search {
        siblings,
        prefixes: servers
            .iter()
            .map(|n| format!("mcp__{}__", n.replace('-', "_")))
            .collect(),
        found: BTreeMap::new(),
        seen: BTreeSet::new(),
        tools: HashMap::new(),
        scripts: HashMap::new(),
    };
    let mut any = false;
    for path in files {
        // The worker controls the directory: regular files only.
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !f.metadata().ok()?.file_type().is_file() {
            return None;
        }
        let mut r = std::io::BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = (&mut r).take(MAX_LINE).read_until(b'\n', &mut buf).ok()?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            if line.trim().is_empty() {
                continue;
            }
            any = true;
            match (format, serde_json::from_str::<Value>(&line)) {
                (Some("claude-stream-json"), Ok(v)) => s.claude(&v),
                (Some("pi-session-jsonl"), Ok(v)) => s.pi(&v),
                _ => s.own(&line),
            }
        }
    }
    // Scripts with no result: what they called is not known.
    for script in std::mem::take(&mut s.scripts).into_values() {
        s.input(&script, false);
    }
    any.then(|| {
        s.found
            .iter()
            .map(|(id, sources)| SiblingRef {
                job: id.to_string(),
                sources: sources.iter().map(|s| s.as_str().to_string()).collect(),
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The sibling id in the captured pi session.
    const SIB: &str = "68f0a1b2-41200-0-5d3c9a7e";
    const OWN: &str = "68f0b000-41200-1-0badcafe";
    const GROUP: &str = "g68f0a1a0-41200-0-11223344";
    const PI: &str = include_str!("../tests/fixtures/pi-mcp-tool-calls.jsonl");

    fn run_with(format: Option<&str>, text: &str, servers: &[&str]) -> Option<Vec<SiblingRef>> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ab-sibling-refs-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&p, text).unwrap();
        let servers: Vec<String> = servers.iter().map(|s| s.to_string()).collect();
        let r = search(
            std::slice::from_ref(&p),
            format,
            &[SIB.to_string()],
            &servers,
        );
        std::fs::remove_file(&p).unwrap();
        r
    }

    /// The sources recorded for `SIB`; empty when it was not found.
    fn sources(format: &str, text: &str, servers: &[&str]) -> Vec<String> {
        let r = run_with(Some(format), text, servers).unwrap();
        assert!(r.len() <= 1 && r.iter().all(|x| x.job == SIB), "{r:?}");
        r.into_iter().next().map(|x| x.sources).unwrap_or_default()
    }

    const DEFAULT: &[&str] = &["autobahn", "autobahn-client"];

    fn claude(lines: &[Value]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": id, "name": name, "input": input}]}})
    }

    fn result(id: &str, text: &str) -> Value {
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": [{"type": "text", "text": text}]}]}})
    }

    fn says(text: &str) -> Value {
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "text", "text": text}]}})
    }

    fn get_task(tool: &str) -> Vec<Value> {
        vec![
            call("t1", tool, json!({"task": "WEB-7"})),
            result("t1", &format!("{{\"session_id\":\"{SIB}\"}}")),
        ]
    }

    const C: &str = "claude-stream-json";
    const P: &str = "pi-session-jsonl";

    #[test]
    fn an_id_read_from_the_server_and_restated_is_server_only() {
        let mut l = get_task("mcp__autobahn__get_task");
        l.push(says(&format!("Job {SIB} ran first.")));
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["server"]);
        // The client's server, whose name has a hyphen.
        let l = get_task("mcp__autobahn-client__job_status");
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["server"]);
    }

    #[test]
    fn a_get_task_then_a_git_show_is_server_and_input() {
        let mut l = get_task("mcp__autobahn__get_task");
        l.push(call(
            "t2",
            "Bash",
            json!({"command": format!("git show origin/task/web-7-{GROUP}-{SIB}:src/x.rs")}),
        ));
        l.push(result("t2", "fn main() {}"));
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["input", "server"]);
    }

    #[test]
    fn a_fetch_that_prints_the_branch_is_other() {
        let l = [
            call("t1", "Bash", json!({"command": "git fetch"})),
            result("t1", &format!(" * [new branch] task/web-7-{GROUP}-{SIB}")),
        ];
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["other"]);
    }

    #[test]
    fn the_jobs_own_branch_is_nothing() {
        let l = [
            call("t1", "Bash", json!({"command": "git status"})),
            result("t1", &format!("On branch task/web-7-{GROUP}-{OWN}")),
            says(&format!("I am on task/web-7-{GROUP}-{OWN}.")),
        ];
        assert_eq!(
            run_with(Some(C), &claude(&l), DEFAULT),
            Some(Vec::new()),
            "the search ran and found nothing"
        );
        assert_eq!(run_with(Some(C), "", DEFAULT), None, "no trajectory");
    }

    #[test]
    fn a_server_under_another_name_counts_once_listed() {
        let text = claude(&get_task("mcp__tracker__get_task"));
        assert_eq!(sources(C, &text, DEFAULT), ["other"]);
        assert_eq!(sources(C, &text, &["tracker"]), ["server"]);
        // A name that only starts the same is another server.
        let text = claude(&get_task("mcp__autobahnx__get_task"));
        assert_eq!(sources(C, &text, DEFAULT), ["other"]);
    }

    #[test]
    fn an_id_from_nowhere_or_an_unknown_format_is_unclassified() {
        let mut l = vec![says(&format!("Job {SIB}."))];
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["unclassified"]);
        // Asking an autobahn server about an id no result gave it.
        l[0] = call(
            "t1",
            "mcp__autobahn-client__job_status",
            json!({"job": SIB}),
        );
        assert_eq!(sources(C, &claude(&l), DEFAULT), ["unclassified"]);
        let l = get_task("mcp__autobahn__get_task");
        assert_eq!(
            run_with(Some("other-format"), &claude(&l), DEFAULT).unwrap()[0].sources,
            ["unclassified"]
        );
        assert_eq!(
            run_with(None, &claude(&l), DEFAULT).unwrap()[0].sources,
            ["unclassified"]
        );
    }

    /// The captured session: the records up to each tool result, by the
    /// number of results.
    fn pi_until(results: usize) -> String {
        let mut n = 0;
        PI.lines()
            .take_while(|l| {
                let go = n < results;
                n += usize::from(l.contains("\"role\":\"toolResult\""));
                go
            })
            .map(|l| format!("{l}\n"))
            .collect()
    }

    /// The last tool call of `pi_until(results)` and its result, alone.
    fn pi_step(results: usize) -> String {
        let t = pi_until(results);
        let l: Vec<&str> = t.lines().collect();
        l[l.len() - 2..].iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn a_pi_mcp_call_is_server_declared_or_from_a_script() {
        assert_eq!(sources(P, &pi_step(1), DEFAULT), ["server"]);
        assert_eq!(sources(P, &pi_step(2), DEFAULT), ["server"]);
        for step in [1, 2] {
            assert_eq!(sources(P, &pi_step(step), &["elsewhere"]), ["other"]);
        }
        // pi writes a server's `-` as `_`.
        let t = pi_step(1).replace("mcp__autobahn__", "mcp__autobahn_client__");
        assert_eq!(sources(P, &t, &["autobahn-client"]), ["server"]);
    }

    #[test]
    fn a_pi_shell_command_is_input_and_other_declared_or_from_a_script() {
        assert_eq!(sources(P, &pi_step(3), DEFAULT), ["input", "other"]);
        assert_eq!(sources(P, &pi_step(4), DEFAULT), ["input", "other"]);
    }

    #[test]
    fn the_whole_pi_session_has_no_unclassified_restatement() {
        assert!(PI.trim_end().lines().last().unwrap().contains(SIB));
        assert_eq!(sources(P, &pi_until(2), DEFAULT), ["server"]);
        assert_eq!(sources(P, PI, DEFAULT), ["input", "server", "other"]);
        let last = PI.trim_end().lines().last().unwrap();
        assert_eq!(sources(P, last, DEFAULT), ["unclassified"]);
    }
}
