//! Whether a pickup would take a lease another session of the caller's own
//! actor holds (AB-3660). The server separates leases by actor, and by job
//! for a dispatched job's lease; two agent sessions under one actor token
//! (an attended lead and an unattended one, say) look the same to it, so
//! the client compares the lease's session id with the caller's.

use serde_json::Value;

/// A live lease the caller's actor holds in another, non-job session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherSession {
    pub holder: String,
    pub session_id: String,
    /// The newest progress note by the holder's actor since that session's
    /// newest claim, if any. Progress events do not record a session, so a
    /// note is attributed by its actor and its place after the claim.
    pub latest_note: Option<String>,
}

impl OtherSession {
    /// The pickup's refusal.
    pub fn refusal(&self, task: &str) -> String {
        let note = match &self.latest_note {
            Some(n) => format!("its latest progress note: {n:?}"),
            None => "it has logged no progress note since its claim".to_string(),
        };
        format!(
            "{task} is leased by your actor {} in another session, {}; {note}. \
             Leave it to that session, or, if that session has stopped (or \
             is this one before /clear), call pickup again with take_over: \
             true to claim it anyway",
            self.holder, self.session_id
        )
    }

    /// The progress note a takeover records.
    pub fn takeover_note(&self) -> String {
        format!(
            "pickup with take_over: took the lease from session {} of the \
             same actor",
            self.session_id
        )
    }
}

/// The other session holding `detail`'s task (a `get_task` response), if
/// its lease is live (`lease_expires_at` after `now_ms`), held by `me` (an
/// actor's display name), and in a session that is not `my_session` and is
/// not a dispatched job's. A job's lease is the server's to refuse, and a
/// lease with no session id cannot be told apart from the caller's.
pub fn other_session(
    detail: &Value,
    me: &str,
    my_session: Option<&str>,
    now_ms: i64,
) -> Option<OtherSession> {
    let t = &detail["task"];
    if t["lease_holder"].as_str() != Some(me) {
        return None;
    }
    let expires = chrono::DateTime::parse_from_rfc3339(t["lease_expires_at"].as_str()?)
        .ok()?
        .timestamp_millis();
    if expires <= now_ms {
        return None;
    }
    let session = t["lease_session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if autobahn_types::is_job_id(session) || my_session.map(str::trim) == Some(session) {
        return None;
    }
    Some(OtherSession {
        holder: me.to_string(),
        session_id: session.to_string(),
        latest_note: latest_note(detail, me, session),
    })
}

fn latest_note(detail: &Value, me: &str, session: &str) -> Option<String> {
    let history = detail["history"].as_array()?;
    let claim = history.iter().rposition(|e| {
        matches!(e["kind"].as_str(), Some("task_claimed" | "lease_renewed"))
            && e["data"]["agent"]["session_id"].as_str() == Some(session)
    })?;
    history[claim + 1..]
        .iter()
        .rev()
        .find(|e| e["kind"] == "progress" && e["actor"].as_str() == Some(me))
        .and_then(|e| e["data"]["note"].as_str())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn detail(session: Option<&str>, expires_ms: i64, history: Vec<Value>) -> Value {
        let exp = chrono::DateTime::from_timestamp_millis(expires_ms)
            .unwrap()
            .to_rfc3339();
        json!({
            "task": {
                "lease_holder": "me/claude-code",
                "lease_expires_at": exp,
                "lease_session_id": session,
            },
            "history": history,
        })
    }

    fn claim(session: &str) -> Value {
        json!({ "kind": "task_claimed", "actor": "me/claude-code",
                "data": { "agent": { "session_id": session } } })
    }

    fn progress(note: &str) -> Value {
        json!({ "kind": "progress", "actor": "me/claude-code", "data": { "note": note } })
    }

    #[test]
    fn another_session_of_my_actor_with_its_latest_note() {
        let d = detail(
            Some("sess-a"),
            NOW + 60_000,
            vec![
                progress("before the claim"),
                claim("sess-a"),
                progress("first"),
                progress("round-2 verification in progress"),
            ],
        );
        let o = other_session(&d, "me/claude-code", Some("sess-b"), NOW).unwrap();
        assert_eq!(o.session_id, "sess-a");
        assert_eq!(
            o.latest_note.as_deref(),
            Some("round-2 verification in progress")
        );
        // No session of mine counts as another session too.
        assert!(other_session(&d, "me/claude-code", None, NOW).is_some());
    }

    #[test]
    fn no_note_since_the_claim() {
        let d = detail(
            Some("sess-a"),
            NOW + 60_000,
            vec![progress("old"), claim("sess-a")],
        );
        let o = other_session(&d, "me/claude-code", Some("sess-b"), NOW).unwrap();
        assert_eq!(o.latest_note, None);
        assert!(o.refusal("WEB-1").contains("no progress note"));
    }

    #[test]
    fn not_another_session() {
        let live = NOW + 60_000;
        // My own session.
        let d = detail(Some("sess-a"), live, vec![]);
        assert_eq!(
            other_session(&d, "me/claude-code", Some("sess-a"), NOW),
            None
        );
        // Another actor's lease: the server refuses that.
        assert_eq!(
            other_session(&d, "other/claude-code", Some("sess-b"), NOW),
            None
        );
        // A lapsed lease.
        let d = detail(Some("sess-a"), NOW, vec![]);
        assert_eq!(
            other_session(&d, "me/claude-code", Some("sess-b"), NOW),
            None
        );
        // A lease with no session id.
        let d = detail(None, live, vec![]);
        assert_eq!(
            other_session(&d, "me/claude-code", Some("sess-b"), NOW),
            None
        );
        // A dispatched job's lease: the server's job check refuses that.
        let d = detail(Some("19a2b3c4-100-1-0a1b2c3d"), live, vec![]);
        assert!(autobahn_types::is_job_id("19a2b3c4-100-1-0a1b2c3d"));
        assert_eq!(
            other_session(&d, "me/claude-code", Some("sess-b"), NOW),
            None
        );
    }
}
