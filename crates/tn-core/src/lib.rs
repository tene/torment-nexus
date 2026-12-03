//! Core types for the Torment Nexus engine.
//!
//! See `docs/design.md`. This crate has no I/O: ids, events, state ops and the
//! state fold, perception records and branches.

pub mod event;
pub mod ids;
pub mod perception;
pub mod state;
pub mod time;

use serde::{Deserialize, Serialize};

pub use event::{
    Event, EventDraft, EventKind, Intent, LoreFact, MetaEvent, Source, Visibility, Volume,
    WaitUntil,
};
pub use ids::{BranchId, EntityId, EventId, LlmCallId, WorldId};
pub use perception::{Fidelity, Perception, PerceptionDraft, Sense};
pub use state::{Entity, EntityKind, ExitTarget, Props, StateError, StateOp, WorldState};
pub use time::{WorldDuration, WorldTime};

/// One timeline of a world (design §4.4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub id: BranchId,
    pub world: WorldId,
    pub parent: Option<BranchId>,
    /// Parent events with `seq <= fork_seq` are inherited.
    pub fork_seq: u64,
    pub label: String,
    /// A paused branch is readable but the scheduler does not advance it.
    pub paused: bool,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct World {
    pub id: WorldId,
    pub name: String,
    pub created_at_ms: i64,
}

/// Wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
