//! The worker sandbox's self-test, its control run outside the sandbox,
//! and a mutation for each probe: macOS's Seatbelt profile (AB-87) in
//! `sandbox/macos.rs`, Linux's Landlock ruleset under `sandbox-run`
//! (AB-2518) in `sandbox/linux.rs`.

#[path = "../../../test-support/skip.rs"]
mod skip;

#[cfg(target_os = "macos")]
#[path = "sandbox/macos.rs"]
mod macos;

#[cfg(target_os = "linux")]
#[path = "sandbox/linux.rs"]
mod linux;
