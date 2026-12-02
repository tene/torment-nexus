//! Perception records (design §6.1).
//!
//! When an event is written, the engine records who perceived it and what they
//! perceived. Character prompts are built only from these records plus the
//! character's own private events.

use serde::{Deserialize, Serialize};

use crate::ids::{BranchId, EntityId, EventId};
use crate::time::WorldTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sense {
    Sight,
    Sound,
    Touch,
    Smell,
    Message,
    Magic,
    /// The character's own action, reflected back to them.
    Proprioception,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fidelity {
    Full,
    Partial,
    Muffled,
}

/// One observer's perception of one event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Perception {
    pub event: EventId,
    pub branch: BranchId,
    pub seq: u64,
    pub observer: EntityId,
    pub world_time: WorldTime,
    pub channel: Sense,
    pub fidelity: Fidelity,
    /// What this observer perceived, in their terms.
    pub text: String,
}

/// A perception before its event has been written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerceptionDraft {
    pub observer: EntityId,
    pub channel: Sense,
    pub fidelity: Fidelity,
    pub text: String,
}

impl PerceptionDraft {
    pub fn full(observer: impl Into<EntityId>, channel: Sense, text: impl Into<String>) -> Self {
        Self {
            observer: observer.into(),
            channel,
            fidelity: Fidelity::Full,
            text: text.into(),
        }
    }
}
