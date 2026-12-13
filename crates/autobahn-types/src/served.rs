//! The models that served a worker's turns, as pi writes them.
//!
//! pi records, on an assistant message, a `responseModel` when the model the
//! API named differs from the model that was requested (see
//! docs/inference-gateway.md, A3). It copies the API's `model` string with no
//! provider prefix added, so the distinct values are recorded verbatim on the
//! attempt (`served_models`). `training-export` compares them with the
//! requested model after removing that model's `<provider>/` prefix.

use std::collections::BTreeSet;

use serde_json::Value;

/// Served models kept per attempt, at most.
pub const MAX_SERVED_MODELS: usize = 16;
/// Bytes kept of one served model id, at most.
pub const MAX_SERVED_MODEL_BYTES: usize = 256;

/// The requested model id of `<provider>/<model>`: the part after the first
/// `/`, or the whole value when it holds no `/`. The model part may itself
/// hold `/` (`Qwen/Qwen3-8B`). Only for the requested model: a served id has
/// no provider prefix.
pub fn bare_model_id(id: &str) -> &str {
    match id.split_once('/') {
        Some((_, model)) => model,
        None => id,
    }
}

/// `id` cut to at most [`MAX_SERVED_MODEL_BYTES`], on a character boundary.
fn truncated(id: &str) -> &str {
    let mut end = id.len().min(MAX_SERVED_MODEL_BYTES);
    while !id.is_char_boundary(end) {
        end -= 1;
    }
    &id[..end]
}

/// `models` as they are stored: each truncated to
/// [`MAX_SERVED_MODEL_BYTES`], then distinct, sorted, and at most the first
/// [`MAX_SERVED_MODELS`].
pub fn clamp(models: Vec<String>) -> Vec<String> {
    let distinct: BTreeSet<&str> = models.iter().map(|m| truncated(m)).collect();
    distinct
        .into_iter()
        .take(MAX_SERVED_MODELS)
        .map(String::from)
        .collect()
}

/// The distinct `responseModel` values of a pi session, fed one line at a
/// time, so a caller can read the trajectory from a file without holding it
/// in memory. Memory use is one line plus the capped set.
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
        // Cheap pre-check: skip parsing lines that cannot name one.
        if !line.contains("responseModel") {
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v["type"] == "message"
            && v["message"]["role"] == "assistant"
            && let Some(m) = v["message"]["responseModel"].as_str()
            && !m.is_empty()
        {
            self.models.insert(truncated(m).to_string());
            if self.models.len() > MAX_SERVED_MODELS {
                self.models.pop_last();
            }
        }
    }

    /// The distinct ids seen, sorted, within the caps of [`clamp`].
    pub fn finish(self) -> Vec<String> {
        self.models.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(role: &str, response_model: &str) -> String {
        serde_json::json!({
            "type": "message",
            "message": { "role": role, "responseModel": response_model },
        })
        .to_string()
    }

    fn served(lines: &[String]) -> Vec<String> {
        let mut s = ServedModels::new();
        for l in lines {
            s.feed(l);
        }
        s.finish()
    }

    #[test]
    fn only_the_provider_is_removed_from_a_requested_model() {
        assert_eq!(bare_model_id("local-mac/qwen3.8-27b"), "qwen3.8-27b");
        assert_eq!(bare_model_id("local/Qwen/Qwen3-8B"), "Qwen/Qwen3-8B");
        assert_eq!(bare_model_id("qwen3.8-27b"), "qwen3.8-27b");
    }

    #[test]
    fn served_models_are_distinct_and_verbatim() {
        let lines = [
            turn("assistant", "qwen3.8-27b-q8_0"),
            turn("assistant", "Qwen/Qwen3-8B"),
            turn("assistant", "qwen3.8-27b-q8_0"),
            // Not an assistant message: its responseModel does not count.
            turn("toolResult", "other-model"),
        ];
        assert_eq!(served(&lines), ["Qwen/Qwen3-8B", "qwen3.8-27b-q8_0"]);
    }

    #[test]
    fn served_models_are_capped_and_truncated() {
        // Multi-byte, so the cut has to move back to a character boundary.
        let long = format!("a{}", "é".repeat(200));
        let cut = format!("a{}", "é".repeat(127));
        assert_eq!(
            served(&[turn("assistant", &long)]),
            std::slice::from_ref(&cut)
        );
        assert_eq!(clamp(vec![long]), [cut]);

        let ids: Vec<String> = (10..27).map(|i| format!("m{i}")).collect();
        let lines: Vec<String> = ids.iter().map(|i| turn("assistant", i)).collect();
        assert_eq!(served(&lines), ids[..16]);
        assert_eq!(clamp(ids.clone()), ids[..16]);
    }

    #[test]
    fn unparseable_lines_add_nothing() {
        let lines = [
            "not json responseModel".to_string(),
            r#"{"type":"message","message":{"role":"assistant","responseModel":42}}"#.to_string(),
        ];
        assert!(served(&lines).is_empty());
    }
}
