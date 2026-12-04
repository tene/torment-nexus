//! Events: the records that make up the akashic record (design §4.1).

use serde::{Deserialize, Serialize};

use crate::ids::{BranchId, EntityId, EventId, LlmCallId};
use crate::state::StateOp;
use crate::time::{WorldDuration, WorldTime};

/// One immutable record. Events are never edited; changing history means a branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: EventId,
    pub branch: BranchId,
    /// Position in the branch's lineage. Gapless, and continues from the fork point.
    pub seq: u64,
    pub world_time: WorldTime,
    pub location: Option<EntityId>,
    pub actor: Option<EntityId>,
    pub kind: EventKind,
    pub visibility: Visibility,
    pub caused_by: Option<EventId>,
    pub source: Source,
    /// Wall-clock milliseconds since the Unix epoch when it was written.
    pub created_at_ms: i64,
}

/// An event before the store assigns its id and sequence number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventDraft {
    pub world_time: WorldTime,
    pub location: Option<EntityId>,
    pub actor: Option<EntityId>,
    pub kind: EventKind,
    pub visibility: Visibility,
    pub caused_by: Option<EventId>,
    pub source: Source,
}

impl EventDraft {
    /// A draft with no location, actor or cause, written by the engine.
    pub fn new(world_time: WorldTime, kind: EventKind, visibility: Visibility) -> Self {
        Self {
            world_time,
            location: None,
            actor: None,
            kind,
            visibility,
            caused_by: None,
            source: Source::Engine,
        }
    }

    pub fn at(mut self, location: impl Into<EntityId>) -> Self {
        self.location = Some(location.into());
        self
    }

    pub fn by(mut self, actor: impl Into<EntityId>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    pub fn caused_by(mut self, cause: EventId) -> Self {
        self.caused_by = Some(cause);
        self
    }

    pub fn source(mut self, source: Source) -> Self {
        self.source = source;
        self
    }
}

/// What an event records.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EventKind {
    // Mind output.
    /// What a character tried to do. Not yet true.
    Intent(Intent),
    /// Reasoning a mind emitted.
    Thought {
        text: String,
    },
    /// A private note a character wrote for itself.
    Note {
        title: String,
        body: String,
    },
    /// Consolidated memory (design §7.3): a rolling summary of everything up to
    /// `through_seq`, or one durable memory worth keeping.
    Memory {
        text: String,
        through_seq: u64,
        summary: bool,
    },
    /// A post to an in-world channel.
    Message {
        channel: EntityId,
        text: String,
    },

    // World output.
    /// What actually happened, as ruled by the resolver.
    Outcome {
        summary: String,
        public_text: String,
        hidden_truth: Option<String>,
        duration: Option<WorldDuration>,
    },
    Speech {
        speaker: EntityId,
        text: String,
        volume: Volume,
        to: Option<EntityId>,
    },
    /// The only way entity state changes.
    StateChange(Vec<StateOp>),
    DiceRoll {
        expr: String,
        result: i64,
        reason: String,
    },
    /// A precedent: a non-obvious ruling and its sources.
    Ruling {
        question: String,
        answer: String,
        sources: Vec<String>,
    },
    /// Canon established during play or world generation.
    LoreFact(LoreFact),

    // Out-of-world.
    Meta(MetaEvent),
}

impl EventKind {
    /// A short, stable name for filtering and indexing.
    pub fn tag(&self) -> &'static str {
        match self {
            EventKind::Intent(_) => "intent",
            EventKind::Thought { .. } => "thought",
            EventKind::Note { .. } => "note",
            EventKind::Memory { .. } => "memory",
            EventKind::Message { .. } => "message",
            EventKind::Outcome { .. } => "outcome",
            EventKind::Speech { .. } => "speech",
            EventKind::StateChange(_) => "state_change",
            EventKind::DiceRoll { .. } => "dice_roll",
            EventKind::Ruling { .. } => "ruling",
            EventKind::LoreFact(_) => "lore_fact",
            EventKind::Meta(_) => "meta",
        }
    }
}

/// Something a mind wants its character to do. A world tool call becomes one of these.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Intent {
    Say {
        text: String,
        to: Option<EntityId>,
        #[serde(default)]
        volume: Volume,
    },
    /// Look around, or at one thing or person.
    Look {
        at: Option<EntityId>,
    },
    /// Freeform action, ruled on by the resolver.
    Act {
        description: String,
    },
    Move {
        exit: EntityId,
    },
    /// Move within the place: to a spot ("the bar"), or to someone or
    /// something there.
    Approach {
        to: String,
    },
    Take {
        item: EntityId,
    },
    Drop {
        item: EntityId,
    },
    Give {
        item: EntityId,
        to: EntityId,
    },
    Use {
        item: EntityId,
        target: Option<EntityId>,
        description: Option<String>,
    },
    Equip {
        item: EntityId,
        slot: String,
    },
    Unequip {
        item: EntityId,
    },
    Wait {
        duration: WorldDuration,
        /// What ends the wait early.
        #[serde(default)]
        until: WaitUntil,
    },
    Message {
        channel: EntityId,
        text: String,
    },
    /// Make a pending development choice (design §11.2): pick options, or
    /// spend points on them.
    Choose {
        choice: String,
        #[serde(default)]
        picks: Vec<String>,
        #[serde(default)]
        points: std::collections::BTreeMap<String, i64>,
        #[serde(default)]
        reasoning: String,
    },
    /// Make a save point to come back to (time travellers only).
    SavePoint {
        #[serde(default)]
        label: String,
    },
    /// Go back in time to a save point (time travellers only).
    Return {
        save: String,
    },
}

/// What wakes a waiting character before their time is up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitUntil {
    /// Anything they perceive: someone arriving or leaving, speech, an action.
    #[default]
    Anything,
    /// Only being disturbed: addressed, named, shouted at or messaged.
    Disturbed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Volume {
    Whisper,
    #[default]
    Normal,
    Shout,
}

/// Who may see an event when building an *agent's* prompt. The human reader can
/// always see everything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Visibility {
    /// Reaches minds only through perception records.
    Perceivable,
    /// Only the author: thoughts, notes, memory.
    Private { owner: EntityId },
    /// Direct messages, telepathy.
    Targeted { audience: Vec<EntityId> },
    /// Resolver and the human only: hidden truths, secret rolls.
    Referee,
    /// Engine bookkeeping.
    System,
}

impl Visibility {
    pub fn private(owner: impl Into<EntityId>) -> Self {
        Visibility::Private {
            owner: owner.into(),
        }
    }

    /// The entities that receive this event directly, without perception.
    pub fn audience(&self) -> Vec<EntityId> {
        match self {
            Visibility::Private { owner } => vec![owner.clone()],
            Visibility::Targeted { audience } => audience.clone(),
            _ => Vec::new(),
        }
    }

    pub fn tag(&self) -> &'static str {
        match self {
            Visibility::Perceivable => "perceivable",
            Visibility::Private { .. } => "private",
            Visibility::Targeted { .. } => "targeted",
            Visibility::Referee => "referee",
            Visibility::System => "system",
        }
    }
}

/// Which part of the system wrote an event, and the LLM call behind it if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Source {
    Engine,
    /// Loaded from a world file.
    Import,
    Human,
    Mind {
        actor: EntityId,
        call: Option<LlmCallId>,
    },
    Resolver {
        call: Option<LlmCallId>,
    },
    Worldbuilder {
        call: Option<LlmCallId>,
    },
    Narrator {
        call: Option<LlmCallId>,
    },
    Watcher {
        watcher: String,
    },
    Director {
        call: Option<LlmCallId>,
    },
    /// A faction's offscreen turn (design §12.1).
    Faction {
        faction: EntityId,
        call: Option<LlmCallId>,
    },
}

impl Source {
    pub fn call(&self) -> Option<LlmCallId> {
        match self {
            Source::Mind { call, .. }
            | Source::Resolver { call }
            | Source::Worldbuilder { call }
            | Source::Narrator { call }
            | Source::Director { call }
            | Source::Faction { call, .. } => *call,
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoreFact {
    pub text: String,
    pub subjects: Vec<EntityId>,
    pub location: Option<EntityId>,
    pub region: Option<EntityId>,
    pub tags: Vec<String>,
}

/// Out-of-world events: branching, human levers, budget pauses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "meta", rename_all = "snake_case")]
pub enum MetaEvent {
    BranchCreated {
        label: String,
    },
    HumanEdit {
        replaced: EventId,
        note: String,
    },
    /// Always presented to the character as coming from outside.
    Whisper {
        to: EntityId,
        text: String,
    },
    Inject {
        note: String,
    },
    BudgetPause {
        scope: String,
        reason: String,
    },
    ScenarioEnd {
        reason: String,
    },
    Comment {
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_kind_round_trips_through_json() {
        let kinds = vec![
            EventKind::Intent(Intent::Say {
                text: "hi".into(),
                to: None,
                volume: Volume::Whisper,
            }),
            EventKind::Intent(Intent::Wait {
                duration: WorldDuration::secs(5),
                until: WaitUntil::Disturbed,
            }),
            EventKind::Meta(MetaEvent::Whisper {
                to: "mara".into(),
                text: "look up".into(),
            }),
            EventKind::Outcome {
                summary: "s".into(),
                public_text: "p".into(),
                hidden_truth: Some("h".into()),
                duration: None,
            },
        ];
        for k in kinds {
            let json = serde_json::to_string(&k).unwrap();
            let back: EventKind = serde_json::from_str(&json).unwrap();
            assert_eq!(k, back, "{json}");
        }
    }

    #[test]
    fn audience() {
        assert_eq!(
            Visibility::private("a").audience(),
            vec![EntityId::from("a")]
        );
        assert!(Visibility::Perceivable.audience().is_empty());
    }
}
