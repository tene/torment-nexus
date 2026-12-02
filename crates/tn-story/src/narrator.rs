//! The narrator (design §10): renders scenes of one character's perspective as
//! prose, in a given style and under the world's content profile.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tn_core::{BranchId, EntityId, WorldState};
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmError, ToolDef};
use tn_store::{Paragraph, Render, Store, StoreError};

use crate::scenes::{Scene, SceneRules, scenes};

#[derive(Debug, thiserror::Error)]
pub enum StoryError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error("no character {0}")]
    NoCharacter(EntityId),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Person {
    First,
    #[default]
    Third,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tense {
    #[default]
    Past,
    Present,
}

/// How much of the character's thinking the prose shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interiority {
    Low,
    #[default]
    Medium,
    High,
}

/// Style settings (design §10.1).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Style {
    pub person: Person,
    pub tense: Tense,
    pub interiority: Interiority,
    /// Free-form guidance: voice, pacing, authors to echo.
    pub guide: String,
}

/// Bump when the narrator prompt changes enough that old renders should not be
/// reused.
const PROMPT_VERSION: u32 = 1;

/// A stable key for a style and content profile, for the render cache.
pub fn style_key(style: &Style, profile: &str) -> String {
    let text = format!(
        "v{PROMPT_VERSION}\n{}\n{profile}",
        serde_json::to_string(style).unwrap_or_default()
    );
    // FNV-1a: stable across builds and platforms, unlike DefaultHasher.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn write_scene_tool() -> ToolDef {
    ToolDef {
        name: "write_scene".into(),
        description: "Deliver the scene as prose paragraphs.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "paragraphs": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "description": "One paragraph of prose."},
                            "items": {"type": "array", "items": {"type": "integer"}, "description": "The numbers of the items this paragraph is drawn from."}
                        },
                        "required": ["text", "items"]
                    }
                }
            },
            "required": ["paragraphs"]
        }),
    }
}

#[derive(Debug, Deserialize)]
struct Written {
    paragraphs: Vec<WrittenParagraph>,
}

#[derive(Debug, Deserialize)]
struct WrittenParagraph {
    text: String,
    #[serde(default)]
    items: Vec<Value>,
}

/// Decode arrays some models send as JSON strings.
fn unstring(v: Value) -> Value {
    match v {
        Value::String(s) if s.trim_start().starts_with(['[', '{']) => {
            match serde_json::from_str::<Value>(&s) {
                Ok(inner) => unstring(inner),
                Err(_) => Value::String(s),
            }
        }
        Value::Array(a) => Value::Array(a.into_iter().map(unstring).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, unstring(v))).collect()),
        other => other,
    }
}

pub struct Narrator {
    gateway: Arc<Gateway>,
    ctx: CallContext,
}

impl Narrator {
    pub fn new(gateway: Arc<Gateway>, ctx: CallContext) -> Self {
        Self {
            gateway,
            ctx: CallContext {
                role: "narrator".into(),
                ..ctx
            },
        }
    }

    fn system_prompt(style: &Style, profile: &str, me: &tn_core::Entity) -> String {
        let person = match style.person {
            Person::First => format!("first person, as {} (\"I\")", me.name),
            Person::Third => format!("close third person, following {}", me.name),
        };
        let tense = match style.tense {
            Tense::Past => "past tense",
            Tense::Present => "present tense",
        };
        let interiority = match style.interiority {
            Interiority::Low => "Show little of their thinking: mostly what they see, hear and do.",
            Interiority::Medium => "Weave in their thoughts where they matter.",
            Interiority::High => {
                "Stay close inside their head; their thoughts and feelings carry the prose."
            }
        };
        let field = |k: &str| me.prop_str(k).unwrap_or("").trim().to_owned();
        format!(
            "You are a novelist turning one character's experience in a shared story world into prose.\n\n\
             Write in {person}, {tense}. {interiority}\n{guide}\n\n\
             The character: {name}. {desc}\n{sheet}\n\n\
             Content profile (follow it; anything beyond it is summarized tastefully rather than described):\n{profile}\n\n\
             Rules:\n\
             - Use only what is in the numbered items: what {name} perceived, did, thought and wrote. Don't add events, \
             dialogue, or knowledge {name} doesn't have, and don't reveal what others think.\n\
             - Keep spoken words as given. Things perceived only partly stay partial (a whisper not overheard stays unheard).\n\
             - A voice from outside the story is not {name}'s own thought; leave it out unless {name} reacts to it.\n\
             - Continue smoothly from the previous prose, without repeating it.\n\
             - Write a few paragraphs, and for each list the item numbers it draws on.\n\
             Call write_scene once.",
            guide = style.guide.trim(),
            name = me.name,
            desc = field("description"),
            sheet = field("sheet"),
            profile = if profile.trim().is_empty() {
                "(none given)"
            } else {
                profile.trim()
            },
        )
    }

    /// Render one scene. `previous` is the end of the prose before it.
    #[allow(clippy::too_many_arguments)]
    pub async fn render_scene(
        &self,
        branch: BranchId,
        me: &tn_core::Entity,
        state: &WorldState,
        scene: &Scene,
        previous: &str,
        style: &Style,
        profile: &str,
    ) -> Result<Render, StoryError> {
        let key = style_key(style, profile);
        let place = scene
            .location
            .as_ref()
            .and_then(|l| state.get(l))
            .map(|l| l.name.clone())
            .unwrap_or_else(|| "somewhere".into());
        let items: Vec<String> = scene
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| format!("[{}] {} {}", i + 1, it.time, it.line()))
            .collect();
        let user = format!(
            "Previous prose (for continuity; do not repeat it):\n{}\n\nThis scene, at {place}:\n{}",
            if previous.trim().is_empty() {
                "(this is the beginning)"
            } else {
                previous.trim()
            },
            items.join("\n")
        );
        let req = CompletionRequest::new()
            .system_cached(Self::system_prompt(style, profile, me))
            .user(user)
            .tool(write_scene_tool())
            .max_tokens(4000);
        let out = self.gateway.complete(&self.ctx, &req).await?;

        let mut render = Render::new(
            branch,
            me.id.clone(),
            &key,
            scene.first_seq(),
            scene.last_seq(),
        );
        render.call = Some(out.id);
        let all_events: Vec<_> = scene.items.iter().map(|i| i.event).collect();
        let written = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "write_scene")
            .and_then(|(_, _, input)| {
                serde_json::from_value::<Written>(unstring(input.clone())).ok()
            });
        render.paragraphs = match written {
            Some(w) => w
                .paragraphs
                .into_iter()
                .filter(|p| !p.text.trim().is_empty())
                .map(|p| {
                    let mut events: Vec<_> = p
                        .items
                        .iter()
                        .filter_map(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        })
                        .filter_map(|n| scene.items.get((n as usize).checked_sub(1)?))
                        .map(|i| i.event)
                        .collect();
                    events.dedup();
                    Paragraph {
                        text: p.text.trim().to_owned(),
                        events,
                    }
                })
                .collect(),
            // No usable tool call: take plain text, split at blank lines.
            None => out
                .response
                .text()
                .split("\n\n")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| Paragraph {
                    text: t.to_owned(),
                    events: all_events.clone(),
                })
                .collect(),
        };
        Ok(render)
    }
}

/// Text of the last few paragraphs, for continuity.
fn tail(r: &Render, n: usize) -> String {
    let ps = &r.paragraphs;
    ps[ps.len().saturating_sub(n)..]
        .iter()
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A scene and its render, if there is one in the requested style.
pub struct StoryScene {
    pub scene: Scene,
    pub render: Option<Render>,
}

/// The character's story on `branch`: every scene, with cached renders. With a
/// narrator, missing scenes are rendered in order (up to `max_new`) and cached.
pub async fn story(
    store: &Store,
    narrator: Option<&Narrator>,
    branch: BranchId,
    character: &EntityId,
    style: &Style,
    profile: &str,
    max_new: usize,
) -> Result<Vec<StoryScene>, StoryError> {
    let key = style_key(style, profile);
    let (_, state) = store.head_state(branch).await?;
    let me = state
        .get(character)
        .cloned()
        .ok_or_else(|| StoryError::NoCharacter(character.clone()))?;
    let mut out = Vec::new();
    let mut previous = String::new();
    let mut rendered = 0;
    for scene in scenes(store, branch, character, &SceneRules::default()).await? {
        let mut render = store
            .render(
                branch,
                character,
                Some(&key),
                scene.first_seq(),
                scene.last_seq(),
            )
            .await?;
        if render.is_none()
            && rendered < max_new
            && let Some(n) = narrator
        {
            let r = n
                .render_scene(branch, &me, &state, &scene, &previous, style, profile)
                .await?;
            store.put_render(&r).await?;
            rendered += 1;
            render = Some(r);
        }
        previous = render.as_ref().map(|r| tail(r, 3)).unwrap_or_default();
        out.push(StoryScene { scene, render });
    }
    Ok(out)
}
