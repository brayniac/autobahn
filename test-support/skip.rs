//! One line for a test that skips itself, or a failure where the machine is
//! meant to run it (AB-5451).
//!
//! Include it in a test binary (integration test or a crate's unit tests):
//!
//! ```ignore
//! #[path = "../../../test-support/skip.rs"]
//! mod skip;
//! ```
//!
//! [`skip`] prints `test skipped: <test name>: <reason>` on one line, or
//! panics when the variable it is given is `1`. The line is written to the
//! process's stderr past libtest's output capture, so it shows in a plain
//! `cargo test` run of a passing test, without `--nocapture` or
//! `--show-output`.
//!
//! The variables are kept by the scrub in `test-support/hygiene.rs`
//! (`KEPT_VARS` there); a new one must be added to that list.

#![allow(dead_code)]

use std::io::Write as _;

/// `1` makes a Linux sandbox test that would skip fail instead.
pub const REQUIRE_SANDBOX_RUN: &str = "AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN";
/// `1` makes a test that needs tmux and a user systemd fail instead of
/// skipping.
pub const SYSTEMD: &str = "AUTOBAHN_TEST_SYSTEMD";

/// Whether `var` is `1`.
pub fn required(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| v == "1")
}

/// The running test's name: libtest names the thread it runs a test on
/// after the test.
pub fn test_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("<unnamed test>")
        .to_string()
}

/// The skip line for `why`, with its lines joined so it stays one line.
pub fn line(why: &str) -> String {
    let why: Vec<&str> = why
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    format!("test skipped: {}: {}", test_name(), why.join(" / "))
}

/// Skips the running test for `why`: panics if `require` names a variable
/// that is `1`, else prints [`line`] past the output capture. The caller
/// returns from the test after it.
pub fn skip(require: Option<&str>, why: &str) {
    if let Some(var) = require
        && required(var)
    {
        panic!("{var}=1, but {} would skip: {why}", test_name());
    }
    let _ = writeln!(std::io::stderr(), "{}", line(why));
}
