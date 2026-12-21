//! The factory roles and what the server lets each do (docs/design.md,
//! "Tokens and authorization by role").
//!
//! Setting an actor's role writes [`Policy`]'s `held`, `can_accept`,
//! `can_claim` and `files_flags` into the actor's columns, so every reader of
//! those columns reads the role's values. `can_review` and `can_complete`
//! have no column and are checked from the role. The `flag.` label
//! authorization of the design's table is rollout stage 12 and is not here.

use schemars::JsonSchema;
use serde::Serialize;

use crate::error::{Error, Result};

/// The kind of work an actor does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Lead,
    Researcher,
    Maintainer,
    SecurityAuditor,
    Worker,
    Reviewer,
    SecurityReviewer,
    Integrator,
    Experimenter,
    PerfEngineer,
    Planner,
    ReleaseOperator,
    Auditor,
}

/// One row of the role table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Intake `held` rather than `trusted`.
    pub held: bool,
    /// Take a lease with `claim_task`.
    pub can_claim: bool,
    /// Accept or decline proposed tasks.
    pub can_accept: bool,
    /// Record reviews.
    pub can_review: bool,
    /// `complete_task`, even on a task it holds the lease of.
    pub can_complete: bool,
    pub files_flags: bool,
}

impl Role {
    pub const ALL: [Role; 13] = [
        Role::Lead,
        Role::Researcher,
        Role::Maintainer,
        Role::SecurityAuditor,
        Role::Worker,
        Role::Reviewer,
        Role::SecurityReviewer,
        Role::Integrator,
        Role::Experimenter,
        Role::PerfEngineer,
        Role::Planner,
        Role::ReleaseOperator,
        Role::Auditor,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Lead => "lead",
            Role::Researcher => "researcher",
            Role::Maintainer => "maintainer",
            Role::SecurityAuditor => "security_auditor",
            Role::Worker => "worker",
            Role::Reviewer => "reviewer",
            Role::SecurityReviewer => "security_reviewer",
            Role::Integrator => "integrator",
            Role::Experimenter => "experimenter",
            Role::PerfEngineer => "perf_engineer",
            Role::Planner => "planner",
            Role::ReleaseOperator => "release_operator",
            Role::Auditor => "auditor",
        }
    }

    pub fn parse(s: &str) -> Result<Role> {
        Role::ALL
            .into_iter()
            .find(|r| r.as_str() == s)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown role {s:?}; the roles are {}",
                    Role::ALL.map(Role::as_str).join(", ")
                ))
            })
    }

    pub fn policy(self) -> Policy {
        match self {
            Role::Lead => Policy {
                held: false,
                can_claim: true,
                can_accept: true,
                can_review: true,
                can_complete: true,
                files_flags: false,
            },
            Role::Researcher => Policy {
                held: true,
                can_claim: false,
                can_accept: false,
                can_review: false,
                can_complete: false,
                files_flags: true,
            },
            Role::Maintainer
            | Role::SecurityAuditor
            | Role::Worker
            | Role::Reviewer
            | Role::SecurityReviewer
            | Role::Integrator
            | Role::Experimenter
            | Role::PerfEngineer
            | Role::Planner
            | Role::ReleaseOperator
            | Role::Auditor => Policy {
                held: true,
                can_claim: true,
                can_accept: false,
                can_review: false,
                can_complete: false,
                files_flags: false,
            },
        }
    }

    /// Whether this role's work runs as dispatched jobs, each with its own
    /// job tokens: every role that can claim but `lead`, whose leases are its
    /// sessions'. A role token of such a role only mints and revokes.
    pub fn runs_jobs(self) -> bool {
        self != Role::Lead && self.policy().can_claim
    }
}
