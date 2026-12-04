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
const PROMPT_VERSION: u32 = 2;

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
    #[serde(default)]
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
             - Never write speech that isn't in the items: if nobody answered, nobody answered. Never have anyone open, lock, \
             move, eat, drink or handle anything the items don't show, and don't add people or objects that aren't mentioned.\n\
             - No invented backstory or memories for anyone. Keep places as described (doors, directions, furniture).\n\
             - Cover every item, in order, and keep the prose in proportion: a glance or a repeated look is a clause, not a paragraph.\n\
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
        // Who's who, for people named in this scene: keeps names, sexes and
        // looks straight. Only how they look; nothing the character doesn't know.
        let all_items = items.join("\n");
        let cast: Vec<String> = state
            .entities
            .values()
            .filter(|c| c.kind == tn_core::EntityKind::Character)
            .filter(|c| c.id == me.id || all_items.contains(&c.name))
            .map(|c| {
                let looks = c
                    .prop_str("looks")
                    .or_else(|| c.prop_str("description"))
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if c.id == me.id {
                    format!("- {} (the viewpoint character): {looks}", c.name)
                } else {
                    format!("- {}: {looks}", c.name)
                }
            })
            .collect();
        let user = format!(
            "Previous prose (for continuity; do not repeat it):\n{}\n\nWho's who (use these for names, pronouns and looks; don't introduce anyone else):\n{}\n\nThis scene, at {place}:\n{}",
            if previous.trim().is_empty() {
                "(this is the beginning)"
            } else {
                previous.trim()
            },
            cast.join("\n"),
            all_items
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
        let (paragraphs, fell_back) = paragraphs_from(&out.response, scene);
        if fell_back {
            tracing::warn!(call = %out.id, "narrator did not call write_scene; using its plain text");
        }
        render.paragraphs = paragraphs;
        Ok(render)
    }
}

fn item_index(v: &Value, len: usize) -> Option<usize> {
    let n = v
        .as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))?;
    let i = (n as usize).checked_sub(1)?;
    (i < len).then_some(i)
}

/// Turn the narrator's reply into paragraphs linked to events, tolerating what
/// smaller models do: a paragraph split into a text-only and an items-only half,
/// paragraphs without item numbers, or no tool call at all. Returns whether the
/// plain-text fallback was used.
pub(crate) fn paragraphs_from(
    resp: &tn_llm::CompletionResponse,
    scene: &Scene,
) -> (Vec<Paragraph>, bool) {
    let len = scene.items.len();
    let written = resp
        .tool_uses()
        .find(|(_, n, _)| *n == "write_scene")
        .and_then(|(_, _, input)| serde_json::from_value::<Written>(unstring(input.clone())).ok());
    let Some(w) = written else {
        let all: Vec<_> = scene.items.iter().map(|i| i.event).collect();
        let ps = resp
            .text()
            .split("\n\n")
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| Paragraph {
                text: t.to_owned(),
                events: all.clone(),
            })
            .collect();
        return (ps, true);
    };

    // (text, item indices or None when the model gave none)
    let mut raw: Vec<(String, Option<Vec<usize>>)> = Vec::new();
    let mut carry: Vec<usize> = Vec::new();
    for p in w.paragraphs {
        let items: Vec<usize> = p.items.iter().filter_map(|v| item_index(v, len)).collect();
        let text = p.text.trim().to_owned();
        if text.is_empty() {
            // Items without text belong to the paragraph before (or the next one).
            match raw.last_mut() {
                Some((_, Some(prev))) => prev.extend(items),
                Some((_, slot @ None)) => *slot = Some(items),
                None => carry.extend(items),
            }
            continue;
        }
        let mut items = std::mem::take(&mut carry)
            .into_iter()
            .chain(items)
            .collect::<Vec<_>>();
        items.sort_unstable();
        items.dedup();
        raw.push((text, (!items.is_empty()).then_some(items)));
    }
    // A paragraph without items covers the items between its neighbours'.
    let mut out = Vec::new();
    for i in 0..raw.len() {
        let items = match &raw[i].1 {
            Some(v) => v.clone(),
            None => {
                let after = raw[..i]
                    .iter()
                    .filter_map(|(_, v)| v.as_ref()?.iter().max())
                    .max()
                    .map_or(0, |m| m + 1);
                let before = raw[i + 1..]
                    .iter()
                    .filter_map(|(_, v)| v.as_ref()?.iter().min())
                    .min()
                    .copied()
                    .unwrap_or(len);
                (after..before.max(after)).collect()
            }
        };
        out.push(Paragraph {
            text: raw[i].0.clone(),
            events: items.iter().map(|&j| scene.items[j].event).collect(),
        });
    }
    (out, false)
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
            // An empty render is never cached: try twice, then leave the scene
            // unrendered so a later run tries again.
            for attempt in 0..2 {
                let r = n
                    .render_scene(branch, &me, &state, &scene, &previous, style, profile)
                    .await?;
                if r.paragraphs.is_empty() {
                    tracing::warn!(attempt, scene = scene.index, call = ?r.call, "narrator returned no prose");
                    continue;
                }
                store.put_render(&r).await?;
                render = Some(r);
                break;
            }
            rendered += 1;
        }
        previous = render.as_ref().map(|r| tail(r, 3)).unwrap_or_default();
        out.push(StoryScene { scene, render });
    }
    Ok(out)
}
