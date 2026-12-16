//! The closed value sets of a shared memory (docs/memory.md Section 1).
//! The names match the `CHECK` constraints of migration 0024.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }

            /// The value whose stored text is `text`.
            pub fn parse(text: &str) -> Option<Self> {
                match text { $($text => Some($name::$variant),)+ _ => None }
            }
        }
    };
}

text_enum! {
    /// Who a memory is delivered to.
    MemoryScope {
        /// One person, in every customer they work for.
        User = "user",
        Customer = "customer",
        Project = "project",
        /// One repository, within one customer.
        Repository = "repository",
    }
}

text_enum! {
    MemoryType {
        /// A person's role or preferences.
        User = "user",
        /// How agents should or should not work.
        Feedback = "feedback",
        /// Project state, incidents, conventions, constraints.
        Project = "project",
        /// A pointer to an external system.
        Reference = "reference",
    }
}

text_enum! {
    MemoryAuthority {
        /// A person's decision or rule.
        Owner = "owner",
        /// An agent's observation or inference.
        Agent = "agent",
    }
}

text_enum! {
    MemoryStatus {
        /// Waits for a reviewer; delivered to nobody.
        Proposed = "proposed",
        Active = "active",
        /// Replaced by another memory.
        Superseded = "superseded",
        /// Removed or declined, with a reason.
        Retracted = "retracted",
    }
}

text_enum! {
    MemorySourceKind {
        Task = "task",
        Commit = "commit",
        Url = "url",
        Handoff = "handoff",
        Review = "review",
        Doc = "doc",
        Conversation = "conversation",
        Import = "import",
    }
}
