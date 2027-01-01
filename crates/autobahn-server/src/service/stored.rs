//! Stored values this server has no variant for (AB-5331).
//!
//! A group state, slot state, attempt outcome or review verdict is read
//! from the database as a string. The CHECK constraints keep any other
//! value out, so one can only be there if a newer server's migration let it
//! in and this older server now reads it. Such a value used to get a
//! default meaning: a group read as `abandoned` (or `open` in the training
//! export), a slot as `replaced`, an outcome as `failed` and a verdict as
//! `reject`. Now it gets none:
//!
//! - A request about the thing that holds the value refuses with an error
//!   that names it ([`stored`]): an action on a group or slot, a selection,
//!   a group or attempt view, and the training export. Acting on, choosing
//!   or exporting with a guessed meaning would be wrong.
//! - A request that lists many things, or shows the value as one part of
//!   something larger, leaves it out and logs a warning once per value
//!   ([`listed`], [`stored_or_warn`]): `list_groups` leaves the group out,
//!   `list_attempts` the attempt or review, `get_task` the group and the
//!   handoff's review, a knowledge hit its verdict, and the derived stage the
//!   group. One unknown value does not take down a listing or a page.

use std::collections::HashSet;
use std::sync::Mutex;

use autobahn_types::{AttemptOutcome, Verdict};

use crate::error::{Error, Result};
use crate::model::{GroupState, SlotState};

/// A value kind read from a text column.
pub(crate) trait Stored: Sized {
    /// What the value is, for messages: "group state".
    const WHAT: &'static str;
    fn parse_stored(s: &str) -> Option<Self>;
}

impl Stored for GroupState {
    const WHAT: &'static str = "group state";
    fn parse_stored(s: &str) -> Option<Self> {
        GroupState::parse(s)
    }
}

impl Stored for SlotState {
    const WHAT: &'static str = "slot state";
    fn parse_stored(s: &str) -> Option<Self> {
        SlotState::parse(s)
    }
}

impl Stored for AttemptOutcome {
    const WHAT: &'static str = "attempt outcome";
    fn parse_stored(s: &str) -> Option<Self> {
        AttemptOutcome::parse(s)
    }
}

impl Stored for Verdict {
    const WHAT: &'static str = "review verdict";
    fn parse_stored(s: &str) -> Option<Self> {
        Verdict::parse(s)
    }
}

/// The error for an unknown stored value, kept apart from other errors so
/// that [`listed`] can leave out only these.
#[derive(Debug, thiserror::Error)]
#[error(
    "{of} has the {what} {value:?}, which this server does not know; the database was \
     written by a newer server"
)]
pub(crate) struct UnknownStored {
    of: String,
    what: &'static str,
    value: String,
}

/// `raw` as a `T`, or an error (HTTP 500) that names `of`, the thing that
/// holds it, and the value.
pub(crate) fn stored<T: Stored>(of: impl FnOnce() -> String, raw: &str) -> Result<T> {
    T::parse_stored(raw).ok_or_else(|| {
        Error::Other(anyhow::Error::new(UnknownStored {
            of: of(),
            what: T::WHAT,
            value: raw.to_string(),
        }))
    })
}

/// `raw` as a `T`, or None after a warning, for a value that is one part of
/// a larger answer.
pub(crate) fn stored_or_warn<T: Stored>(of: impl FnOnce() -> String, raw: &str) -> Option<T> {
    listed(stored(of, raw)).ok().flatten()
}

/// For one row of a listing: an unknown stored value leaves the row out
/// (None) and logs a warning the first time this process sees that value.
/// Any other error passes through.
pub(crate) fn listed<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(Error::Other(e)) if e.downcast_ref::<UnknownStored>().is_some() => {
            let u = e.downcast_ref::<UnknownStored>().expect("checked above");
            warn_once(u);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn warn_once(u: &UnknownStored) {
    static SEEN: Mutex<Option<HashSet<(&'static str, String)>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if seen
        .get_or_insert_with(HashSet::new)
        .insert((u.what, u.value.clone()))
    {
        tracing::warn!("{u}; left out of the answer (logged once per value)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_value_parses_and_an_unknown_one_is_an_error() {
        let g: GroupState = stored(|| "group g1".into(), "finished").unwrap();
        assert_eq!(g, GroupState::Finished);
        let e = stored::<SlotState>(|| "slot 2 of group g1".into(), "paused").unwrap_err();
        assert_eq!(e.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let text = e.to_string();
        assert!(text.contains("slot 2 of group g1"), "{text}");
        assert!(text.contains("slot state \"paused\""), "{text}");
        assert_eq!(
            stored::<Verdict>(|| "review r1".into(), "accept").unwrap(),
            Verdict::Accept
        );
        assert_eq!(
            stored::<AttemptOutcome>(|| "attempt a1".into(), "failed").unwrap(),
            AttemptOutcome::Failed
        );
    }

    #[test]
    fn a_listing_leaves_out_only_an_unknown_value() {
        assert_eq!(
            listed(stored::<Verdict>(|| "review r1".into(), "abstain")).unwrap(),
            None
        );
        assert_eq!(
            stored_or_warn::<AttemptOutcome>(|| "attempt a1".into(), "timed_out"),
            None
        );
        assert_eq!(listed(Ok(3)).unwrap(), Some(3));
        assert!(listed::<()>(Err(Error::Conflict("x".into()))).is_err());
        assert!(listed::<()>(Err(Error::Other(anyhow::anyhow!("x")))).is_err());
    }
}
