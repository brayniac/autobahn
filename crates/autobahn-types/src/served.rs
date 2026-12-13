//! The models that actually served a worker's turns, as pi writes them.
//!
//! pi records, on each assistant message, a `responseModel` when the model
//! the API named differs from the model that was requested (see
//! docs/inference-gateway.md, A3: the gateway endpoint is expected to echo
//! the requested model, so a differing `responseModel` is the anomaly to
//! flag). The distinct values, as bare model ids (the part after
//! `<provider>/`), are recorded on the attempt (`served_models`) and
//! compared with the requested model by `training-export`.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::PI_SESSION;

/// The bare model id of `<provider>/<model>`: the part after the first
/// `/`, or the whole value when it holds no `/`.
pub fn bare_model_id(id: &str) -> &str {
    match id.split_once('/') {
        Some((_, model)) => model,
        None => id,
    }
}

/// The distinct `responseModel` values of a pi session, fed one line at a
/// time, so a caller can read the trajectory from a file without holding it
/// in memory. Memory use is one line.
#[derive(Default)]
pub struct ServedModels {
    models: BTreeSet<String>,
}

impl ServedModels {
    pub fn new() -> Self {
        Self::default()
    }

    /// One line of the trajectory, without its newline. Lines that are not
    /// assistant messages, or that carry no `responseModel`, add nothing.
    pub fn feed(&mut self, line: &str) {
        // Cheap pre-check: skip parsing lines that cannot be a message.
        if !line.contains("responseModel") {
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v["type"] == "message"
            && v["message"]["role"] == "assistant"
            && let Some(m) = v["message"]["responseModel"].as_str()
            && !m.is_empty()
        {
            self.models.insert(bare_model_id(m).to_string());
        }
    }

    /// The distinct bare model ids seen, sorted.
    pub fn finish(self) -> Vec<String> {
        self.models.into_iter().collect()
    }
}

/// The distinct `responseModel` values of a `format` trajectory, as bare
/// model ids, or `None` if the format is not pi-session-jsonl (only pi
/// records `responseModel`). An empty vector means the trajectory reported
/// none: every response named the requested model.
pub fn extract(format: Option<&str>, trajectory: &str) -> Option<Vec<String>> {
    if format != Some(PI_SESSION) {
        return None;
    }
    let mut e = ServedModels::new();
    for line in trajectory.lines() {
        e.feed(line);
    }
    Some(e.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_ids() {
        assert_eq!(bare_model_id("local-mac/qwen3.8-27b"), "qwen3.8-27b");
        assert_eq!(bare_model_id("qwen3.8-27b"), "qwen3.8-27b");
    }

    #[test]
    fn served_models_are_distinct_and_bare() {
        let session = [
            r#"{"type":"session","version":3,"id":"s"}"#,
            r#"{"type":"message","id":"1","parentId":null,"message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#,
            // Served the model that was asked for.
            r#"{"type":"message","id":"2","parentId":"1","message":{"role":"assistant","responseModel":"local-mac/qwen3.8-27b","content":[{"type":"text","text":"ok"}]}}"#,
            // The gateway served a different model on another turn.
            r#"{"type":"message","id":"3","parentId":"2","message":{"role":"assistant","responseModel":"gateway/qwen3.8-27b-q8_0","content":[{"type":"text","text":"ok"}]}}"#,
            // The same model again, and a bare id of another.
            r#"{"type":"message","id":"4","parentId":"3","message":{"role":"assistant","responseModel":"local-mac/qwen3.8-27b","content":[{"type":"text","text":"ok"}]}}"#,
            r#"{"type":"message","id":"5","parentId":"4","message":{"role":"assistant","responseModel":"other-model","content":[{"type":"text","text":"ok"}]}}"#,
            // Not an assistant message: its responseModel does not count.
            r#"{"type":"message","id":"6","parentId":"5","message":{"role":"toolResult","toolCallId":"c","toolName":"bash","content":[]}}"#,
        ]
        .join("\n");
        assert_eq!(
            extract(Some(crate::PI_SESSION), &session),
            Some(vec![
                "other-model".to_string(),
                "qwen3.8-27b".to_string(),
                "qwen3.8-27b-q8_0".to_string()
            ])
        );
    }

    #[test]
    fn a_session_without_response_models_has_none() {
        let session =
            r#"{"type":"message","id":"1","parentId":null,"message":{"role":"user","content":"go"}}"#;
        assert_eq!(
            extract(Some(crate::PI_SESSION), session),
            Some(Vec::new())
        );
        // A format that does not record responseModel has none recorded.
        assert_eq!(extract(Some("claude-stream-json"), session), None);
        assert_eq!(extract(None, session), None);
    }

    #[test]
    fn unparseable_lines_add_nothing() {
        let mut e = ServedModels::new();
        e.feed("not json");
        e.feed(r#"{"type":"message""#);
        e.feed(
            r#"{"type":"message","id":"1","parentId":null,"message":{"role":"assistant","responseModel":42}}"#,
        );
        assert_eq!(e.finish(), Vec::<String>::new());
    }
}