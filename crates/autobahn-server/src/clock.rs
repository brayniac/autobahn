//! The source of every time decision on the server: lease expiry and the
//! timestamps stored with each row.
//!
//! A [`Clock`] is a value carried by [`crate::service::Service`], not a
//! process-global, so two services in one test process can hold different
//! times. This module is the only place the server reads the system clock.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// Unix milliseconds, from the system or from a value a test sets.
#[derive(Clone, Debug, Default)]
pub enum Clock {
    #[default]
    System,
    /// Time moves only through [`Clock::set`] and [`Clock::advance`]. Clones
    /// share one value.
    Manual(Arc<AtomicI64>),
}

impl Clock {
    /// A manual clock reading `start_ms`.
    pub fn manual(start_ms: i64) -> Self {
        Clock::Manual(Arc::new(AtomicI64::new(start_ms)))
    }

    pub fn now(&self) -> i64 {
        match self {
            Clock::System => chrono::Utc::now().timestamp_millis(),
            Clock::Manual(t) => t.load(Ordering::SeqCst),
        }
    }

    /// Move a manual clock forward by `ms`.
    ///
    /// # Panics
    /// On the system clock, so a test that opened its service without a
    /// manual clock fails instead of passing with time unchanged.
    pub fn advance(&self, ms: i64) {
        match self {
            Clock::Manual(t) => {
                t.fetch_add(ms, Ordering::SeqCst);
            }
            Clock::System => panic!("Clock::advance on the system clock"),
        }
    }

    /// Set a manual clock.
    ///
    /// # Panics
    /// On the system clock, as [`Clock::advance`] does.
    pub fn set(&self, ms: i64) {
        match self {
            Clock::Manual(t) => t.store(ms, Ordering::SeqCst),
            Clock::System => panic!("Clock::set on the system clock"),
        }
    }
}
