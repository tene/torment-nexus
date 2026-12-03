//! The director (design §12.2): an optional story-planning agent.
//!
//! Every so often (by the world's `director` intensity) it reads the
//! omniscient view (everyone's situation and goals, what has happened
//! lately, factions' plans, and whose stories readers follow) and nudges the
//! world toward a more interesting story. It only has the human's levers:
//! inject an event at a place, whisper to a character, add a character with
//! goals that cut across others', offer a quest, or add a goal. Every action
//! is recorded as a `Meta` event from the director, so a reader can always
//! tell what was planned from what emerged.

use std::sync::Arc;

use serde_json::{Value, json};
use tn_core::{EntityId, LlmCallId, WorldTime};
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmError, ToolDef};

/// Roles tried for the director, in order.
const ROLES: &[&str] = &["director", "narrator", "worldbuild", "resolver", "player"];

/// What the director sees.
pub struct View {
    pub now: WorldTime,
    /// One block per character: who, where, goals, quests.
    pub characters: Vec<String>,
    /// What happened lately, world-wide, oldest first.
    pub recent: Vec<String>,
    /// Factions and their plans.
    pub factions: Vec<String>,
    /// "Name [id]" of every place.
    pub places: Vec<String>,
    /// Quests it can offer: "id: title".
    pub quests: Vec<String>,
    /// Whose stories readers follow, most-read first.
    pub attention: Vec<String>,
    /// Its notes from last time.
    pub notes: String,
    /// The most actions allowed this time.
    pub max_actions: usize,
}

/// A lever the director pulls.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Something happens at a place, perceived by everyone there.
    Inject {
        location: EntityId,
        text: String,
    },
    Whisper {
        to: EntityId,
        text: String,
    },
    Create {
        name: String,
        description: String,
        sheet: String,
        goals: String,
        location: EntityId,
    },
    OfferQuest {
        to: EntityId,
        quest: String,
    },
    AddGoal {
        to: EntityId,
        goal: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub notes: String,
    pub actions: Vec<Action>,
    pub call: Option<LlmCallId>,
}

#[derive(Clone)]
pub struct Director {
    gateway: Arc<Gateway>,
    ctx: CallContext,
    rules: String,
    tone: String,
}

impl Director {
    pub fn new(gateway: Arc<Gateway>, rules: String, tone: String, ctx: CallContext) -> Self {
        Self {
            gateway,
            ctx,
            rules,
            tone,
        }
    }

    pub async fn plan(&self, view: &View) -> Result<Plan, LlmError> {
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("director".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let or_none = |v: &[String]| {
            if v.is_empty() {
                "(none)".to_owned()
            } else {
                v.join("\n")
            }
        };
        let system = format!(
            "You are the director of a shared story world: an unseen hand that keeps the story interesting. \
             Agents play the characters and decide everything they do; you never control them. You can only \
             nudge: inject an event at a place (weather, a noise, a letter arriving, a stranger at the door), \
             whisper to a character from outside the story, bring in a new character whose goals cut across \
             others', offer a quest, or add a goal. Readers can see that these came from you.\n\n\
             Good direction is sparing and specific. Look for stories that have stalled, characters with \
             nothing to push against, threads readers follow that could use pressure, and setups that could \
             pay off. Prefer complications that grow out of what is already there over new arrivals. Never \
             resolve a conflict for the characters, and do nothing if the story is moving well.\n\n\
             The world:\n{}\n\nTone:\n{}",
            self.rules.trim(),
            self.tone.trim()
        );
        let user = format!(
            "It is {}.\n\nYour notes from last time:\n{}\n\nCharacters:\n{}\n\nWhat happened lately:\n{}\n\n\
             Factions:\n{}\n\nWhose stories readers follow:\n{}\n\nQuests you can offer:\n{}\n\nPlaces:\n{}\n\n\
             Call direct once: notes for next time, and at most {} action(s), or none.",
            view.now,
            if view.notes.trim().is_empty() {
                "(none)"
            } else {
                view.notes.trim()
            },
            or_none(&view.characters),
            or_none(&view.recent),
            or_none(&view.factions),
            or_none(&view.attention),
            or_none(&view.quests),
            or_none(&view.places),
            view.max_actions
        );
        let s = |d: &str| json!({"type": "string", "description": d});
        let req = CompletionRequest::new()
            .system_cached(system)
            .user(user)
            .tool(ToolDef {
                name: "direct".into(),
                description: "Your notes and the levers you pull.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "notes": s("Private notes for next time: what you're building toward, what to watch."),
                        "actions": {"type": "array", "items": {"type": "object", "properties": {
                            "kind": {"type": "string", "enum": ["inject", "whisper", "create_character", "offer_quest", "add_goal"]},
                            "location": s("inject, create_character: a place id."),
                            "to": s("whisper, offer_quest, add_goal: a character id."),
                            "text": s("inject: what happens, as everyone there perceives it. whisper: the message."),
                            "name": s("create_character: their name."),
                            "description": s("create_character: what others see; start with a short look."),
                            "sheet": s("create_character: who they are and what they can do."),
                            "goals": s("create_character: what they want, second person."),
                            "quest": s("offer_quest: a quest id."),
                            "goal": s("add_goal: the new goal, second person.")
                        }, "required": ["kind"]}}
                    },
                    "required": ["notes"]
                }),
            })
            .max_tokens(2500);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = Some(LlmCallId(out.id));
        let Some(input) = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "direct")
            .map(|(_, _, i)| crate::resolver::unstring(i.clone()))
        else {
            return Ok(Plan {
                notes: view.notes.clone(),
                call,
                ..Default::default()
            });
        };
        let text = |v: &Value, k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let id = |v: &Value, k: &str| EntityId::from(text(v, k).as_str());
        let actions = input
            .get("actions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|a| {
                let need = |k: &str| Some(text(a, k)).filter(|t| !t.is_empty());
                Some(match text(a, "kind").as_str() {
                    "inject" => Action::Inject {
                        location: id(a, "location"),
                        text: need("text")?,
                    },
                    "whisper" => Action::Whisper {
                        to: id(a, "to"),
                        text: need("text")?,
                    },
                    "create_character" => Action::Create {
                        name: need("name")?,
                        description: text(a, "description"),
                        sheet: text(a, "sheet"),
                        goals: need("goals")?,
                        location: id(a, "location"),
                    },
                    "offer_quest" => Action::OfferQuest {
                        to: id(a, "to"),
                        quest: need("quest")?,
                    },
                    "add_goal" => Action::AddGoal {
                        to: id(a, "to"),
                        goal: need("goal")?,
                    },
                    _ => return None,
                })
            })
            .take(view.max_actions)
            .collect();
        Ok(Plan {
            notes: text(&input, "notes"),
            actions,
            call,
        })
    }
}
