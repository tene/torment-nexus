//! Minds produce intents for characters (design §14.1).

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use thiserror::Error;
use tn_core::{EntityId, Intent, WorldDuration, WorldTime};
use tn_store::{Perspective, StoreError};

#[derive(Debug, Error)]
pub enum SimError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Llm(#[from] tn_llm::LlmError),
    #[error("mind for {character} failed: {message}")]
    Mind {
        character: EntityId,
        message: String,
    },
}

/// What a mind receives when its character is due. The perspective is the only
/// window onto the world it gets.
pub struct TurnContext<'a> {
    pub perspective: &'a Perspective,
    pub now: WorldTime,
    /// The last seq this mind had already seen, so it can ask for what is new.
    pub last_seen: u64,
}

/// Anything that decides what a character does: an LLM agent loop, a location
/// agent voicing NPCs, a human in the UI, or a script.
#[async_trait]
pub trait Mind: Send + Sync {
    /// Called when this mind's character is due. Returns the character's intent.
    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<Intent, SimError>;
}

/// Plays back a fixed list of intents, then waits. Records what it perceived on each
/// turn so tests can check what reached it.
pub struct ScriptedMind {
    script: Mutex<VecDeque<Intent>>,
    idle: WorldDuration,
    /// Perception texts seen on each turn, in order.
    pub seen: Mutex<Vec<Vec<String>>>,
}

impl ScriptedMind {
    pub fn new(script: impl IntoIterator<Item = Intent>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            idle: WorldDuration::minutes(1),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Mind for ScriptedMind {
    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<Intent, SimError> {
        let perceived = turn.perspective.perceptions(turn.last_seen).await?;
        self.seen
            .lock()
            .unwrap()
            .push(perceived.into_iter().map(|p| p.text).collect());
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Intent::Wait {
                duration: self.idle,
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tn_core::*;
    use tn_store::Store;

    #[tokio::test]
    async fn scripted_mind_plays_script_and_sees_only_its_perceptions() {
        let store = Store::open_in_memory().await.unwrap();
        let w = store.create_world("t").await.unwrap();
        let b = store.create_branch(w.id, "main").await.unwrap();
        let mk = |id: &str, kind| StateOp::Create {
            id: id.into(),
            kind,
            name: id.into(),
            container: None,
            props: Props::new(),
        };
        store
            .append(
                b.id,
                EventDraft::new(
                    WorldTime(0),
                    EventKind::StateChange(vec![
                        mk("mara", EntityKind::Character),
                        mk("tobin", EntityKind::Character),
                    ]),
                    Visibility::System,
                ),
                vec![],
            )
            .await
            .unwrap();
        store
            .append(
                b.id,
                EventDraft::new(
                    WorldTime(1),
                    EventKind::Thought {
                        text: "secret".into(),
                    },
                    Visibility::private("tobin"),
                ),
                vec![],
            )
            .await
            .unwrap();
        store
            .append(
                b.id,
                EventDraft::new(
                    WorldTime(2),
                    EventKind::Speech {
                        speaker: "tobin".into(),
                        text: "Hello".into(),
                        volume: Volume::Normal,
                        to: None,
                    },
                    Visibility::Perceivable,
                ),
                vec![PerceptionDraft::full(
                    "mara",
                    Sense::Sound,
                    "Tobin says hello.",
                )],
            )
            .await
            .unwrap();

        let mind = ScriptedMind::new([Intent::Say {
            text: "Hi".into(),
            to: Some("tobin".into()),
            volume: Volume::Normal,
        }]);
        let p = store.perspective(b.id, "mara".into(), None).await.unwrap();
        let first = mind
            .take_turn(TurnContext {
                perspective: &p,
                now: WorldTime(2),
                last_seen: 0,
            })
            .await
            .unwrap();
        assert!(matches!(first, Intent::Say { .. }));
        let second = mind
            .take_turn(TurnContext {
                perspective: &p,
                now: WorldTime(3),
                last_seen: p.up_to(),
            })
            .await
            .unwrap();
        assert!(matches!(second, Intent::Wait { .. }));
        assert_eq!(
            *mind.seen.lock().unwrap(),
            vec![vec!["Tobin says hello.".to_owned()], vec![]]
        );
    }
}
