//! Minds produce intents for characters (design §14.1).
//!
//! A mind gets a [`Perspective`] and nothing else. It may think and write notes
//! (recorded as private events) before committing to one in-world action.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use thiserror::Error;
use tn_core::{EntityId, EventKind, Intent, LlmCallId, Volume, WorldDuration, WorldTime};
use tn_llm::{CallContext, CompletionRequest, ContentBlock, Gateway, Message, ToolDef};
use tn_store::{Perspective, StoreError};

use crate::memory::{self, Entry};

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
    /// What the character can see where they are now, and their map of the
    /// places they've been (see `describe::surroundings` and `known_map`).
    /// Empty to leave it out.
    pub scene: String,
}

/// One section of building a character before they enter the world (design
/// §11.3). The mind answers as the character's author, out of character.
pub struct BuildTurn<'a> {
    pub me: &'a tn_core::Entity,
    /// The waiting choice's id.
    pub id: &'a str,
    pub choice: &'a crate::choices::Pending,
    /// Points left in the creation pool.
    pub left: i64,
    /// What was picked in earlier sections.
    pub earlier: Vec<String>,
    /// Why the last attempt didn't work, when retrying.
    pub feedback: Option<String>,
}

/// A mind's turn: private records (thoughts, notes) to write, then one intent.
#[derive(Clone, Debug)]
pub struct TurnOutput {
    pub records: Vec<(EventKind, Option<LlmCallId>)>,
    pub intent: Intent,
    /// The call that produced the intent, if any.
    pub call: Option<LlmCallId>,
}

impl TurnOutput {
    pub fn intent(intent: Intent) -> Self {
        Self {
            records: vec![],
            intent,
            call: None,
        }
    }
}

/// Anything that decides what a character does: an LLM agent loop, a location
/// agent voicing NPCs, a human in the UI, or a script.
#[async_trait]
pub trait Mind: Send + Sync {
    /// Called when this mind's character is due.
    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<TurnOutput, SimError>;

    /// Make one character-creation choice, as the character's author.
    async fn build(&self, b: BuildTurn<'_>) -> Result<crate::choices::Pick, SimError> {
        Err(SimError::Mind {
            character: b.me.id.clone(),
            message: "this mind can't build a character".into(),
        })
    }
}

/// Plays back a fixed list of intents, then waits. Records what it perceived on each
/// turn so tests can check what reached it.
pub struct ScriptedMind {
    script: Mutex<VecDeque<Intent>>,
    builds: Mutex<VecDeque<crate::choices::Pick>>,
    idle: WorldDuration,
    /// Perception texts seen on each turn, in order.
    pub seen: Mutex<Vec<Vec<String>>>,
}

impl ScriptedMind {
    /// Character-creation picks to make, in order.
    pub fn with_builds(self, picks: impl IntoIterator<Item = crate::choices::Pick>) -> Self {
        *self.builds.lock().unwrap() = picks.into_iter().collect();
        self
    }

    pub fn new(script: impl IntoIterator<Item = Intent>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            builds: Mutex::new(VecDeque::new()),
            idle: WorldDuration::minutes(1),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Mind for ScriptedMind {
    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<TurnOutput, SimError> {
        let perceived = turn.perspective.perceptions(turn.last_seen).await?;
        self.seen
            .lock()
            .unwrap()
            .push(perceived.into_iter().map(|p| p.text).collect());
        let intent = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Intent::Wait {
                duration: self.idle,
                until: tn_core::WaitUntil::Anything,
            });
        Ok(TurnOutput::intent(intent))
    }

    async fn build(&self, b: BuildTurn<'_>) -> Result<crate::choices::Pick, SimError> {
        self.builds
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| SimError::Mind {
                character: b.me.id.clone(),
                message: "no build picks scripted".into(),
            })
    }
}

/// How an LLM mind behaves.
#[derive(Clone, Debug)]
pub struct MindConfig {
    /// Gateway role: `player` for main characters, `location` for NPCs.
    pub role: String,
    /// A model profile overriding the role's default (from the world file).
    pub profile: Option<String>,
    /// Whether the mind gets think and note tools.
    pub private_tools: bool,
    /// Model calls allowed per turn before the character just waits.
    pub max_steps: usize,
    /// How many transcript entries to include, newest last.
    pub window: usize,
    pub max_tokens: u32,
    pub rules: String,
    pub tone: String,
    /// Consolidate memory once this many entries have piled up since the last
    /// summary.
    pub summarize_after: usize,
    /// Entries kept verbatim (not folded into the summary) when consolidating.
    pub keep_recent: usize,
    /// Older memories recalled into each turn.
    pub recall: usize,
    /// Embedding profile for recall; without one, recall matches words.
    pub embed_profile: Option<String>,
}

impl MindConfig {
    pub fn player(rules: &str, tone: &str) -> Self {
        Self {
            role: "player".into(),
            profile: None,
            private_tools: true,
            max_steps: 6,
            window: 200,
            max_tokens: 2000,
            rules: rules.into(),
            tone: tone.into(),
            summarize_after: 80,
            keep_recent: 20,
            recall: 5,
            embed_profile: None,
        }
    }

    pub fn npc(rules: &str, tone: &str) -> Self {
        Self {
            role: "location".into(),
            private_tools: false,
            max_steps: 3,
            window: 60,
            max_tokens: 1000,
            summarize_after: 40,
            keep_recent: 12,
            recall: 3,
            ..Self::player(rules, tone)
        }
    }
}

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": props, "required": required}),
    }
}

/// The character's abilities, presented as tools. World tools end the turn.
pub fn mind_tools(private: bool) -> Vec<ToolDef> {
    let s = |d: &str| json!({"type": "string", "description": d});
    let mut out = Vec::new();
    if private {
        out.push(tool(
            "think",
            "Think privately. Nobody else perceives this. Does not take any time or end your turn.",
            json!({"thought": s("Your private thought.")}),
            &["thought"],
        ));
        out.push(tool(
            "plan",
            "Write down your current plan: what you are trying to do and your next few steps. It stays in front of you \
             every turn until you change it, so update it when things change or a step is done. Does not end your turn.",
            json!({"plan": s("The plan, in a few short lines.")}),
            &["plan"],
        ));
        out.push(tool(
            "note_write",
            "Write a private note to remember something later. Does not end your turn.",
            json!({"title": s("Short title."), "body": s("The note.")}),
            &["title", "body"],
        ));
        out.push(tool(
            "memory_search",
            "Try to remember something from earlier: search your older memories. Does not end your turn.",
            json!({"query": s("What you are trying to remember.")}),
            &["query"],
        ));
        out.push(tool(
            "note_search",
            "Search your own notes. Does not end your turn.",
            json!({"query": s("Words to look for; empty lists all notes.")}),
            &["query"],
        ));
    }
    out.push(tool(
        "regard",
        "Record how you now feel about someone, when what they did or said gives you reason: from -3 (hatred) through 0 (neutral) to +3 (devoted). It stays with you and shapes how you treat them. Does not take a turn.",
        json!({"who": s("Their id, handle or name."), "score": {"type": "integer", "minimum": -3, "maximum": 3}, "why": s("A few words on why.")}),
        &["who", "score", "why"],
    ));
    out.push(tool("say", "Speak aloud. Everyone present hears normal speech; a whisper reaches only the person you whisper to (others see you whisper); a shout carries to nearby places. Also use this for questions to people here, and for spoken commands to anything that answers to voice (a ship's computer, a password door, a spirit): it hears them, and the world decides whether it responds. Doing anything by hand is act.", json!({"text": s("Only the words spoken: no quotation marks, no stage directions or descriptions of how you say it."), "to": s("Who or what you address, by id or name; \"world\" speaks to the world itself (the computer, the gods, whatever might be listening). Optional."), "volume": {"type": "string", "enum": ["whisper", "normal", "shout"]}}), &["text"]));
    out.push(tool(
        "look",
        "Look around, or closely at one thing or person.",
        json!({"at": s("Id or name of what to look at. Omit to look around.")}),
        &[],
    ));
    out.push(tool(
        "move",
        "Leave by one of the ways out of where you are.",
        json!({"exit": s("Id or name of the way out.")}),
        &["exit"],
    ));
    out.push(tool(
        "approach",
        "Move within where you are: to a spot (\"the bar\", \"the window\") or over to someone or something here, to be close enough to touch, hand things over or catch a whisper.",
        json!({"to": s("A spot here, or the id or name of someone or something here.")}),
        &["to"],
    ));
    out.push(tool(
        "take",
        "Pick something up.",
        json!({"item": s("Id or name.")}),
        &["item"],
    ));
    out.push(tool(
        "drop",
        "Put down something you carry.",
        json!({"item": s("Id or name.")}),
        &["item"],
    ));
    out.push(tool(
        "give",
        "Hand something you carry to someone here.",
        json!({"item": s("Id or name."), "to": s("Id or name of the person.")}),
        &["item", "to"],
    ));
    out.push(tool("use", "Use something you carry or something here, optionally on something else.", json!({"item": s("Id or name."), "target": s("Optional target, id or name."), "how": s("What you do with it.")}), &["item"]));
    out.push(tool(
        "act",
        "Attempt any other physical action, such as searching, climbing, fighting, hiding (\"hide behind the crates\") or watching and listening at a way out (\"peek through the curtain into the hall\"). The world decides whether it works. Not for speaking: use say for anything you say aloud.",
        json!({"description": s("The action, plainly and briefly, e.g. \"pull the iron ring on the trapdoor\". Only what you do, not its outcome or how others react.")}),
        &["description"],
    ));
    out.push(tool(
        "message",
        "Send a message on a channel you belong to; its members receive it wherever they are.",
        json!({"channel": s("The channel's id or name."), "text": s("The message.")}),
        &["channel", "text"],
    ));
    out.push(tool(
        "wait",
        "Let time pass. You'll be woken early if something happens: by default anything you notice (someone coming or going, talk, movement); with until = \"disturbed\", only if someone speaks to you, says your name, shouts or messages you (for sleeping, or keeping still through a busy room).",
        json!({"minutes": {"type": "number", "description": "The longest you'll wait, in minutes."}, "until": {"type": "string", "enum": ["anything", "disturbed"], "description": "What wakes you early. Default anything."}}),
        &["minutes"],
    ));
    out
}

fn arg<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Strip stage directions and wrapping quotes models add around speech:
/// `(quietly) "Hello."` becomes `Hello.`.
pub fn clean_speech(text: &str) -> Option<String> {
    let mut t = text.trim();
    loop {
        let before = t;
        if t.starts_with('(')
            && let Some(end) = t.find(')')
        {
            t = t[end + 1..].trim_start();
        }
        if t.ends_with(')')
            && let Some(start) = t.rfind('(')
            && start > 0
        {
            t = t[..start].trim_end();
        }
        for (open, close) in [('"', '"'), ('\u{201c}', '\u{201d}'), ('\'', '\'')] {
            if t.len() >= 2 && t.starts_with(open) && t.ends_with(close) {
                t = t[open.len_utf8()..t.len() - close.len_utf8()].trim();
            }
        }
        if t == before {
            break;
        }
    }
    (!t.is_empty()).then(|| t.to_owned())
}

/// Turn a world-tool call into an intent. `Err` is a message for the model.
pub fn intent_from_tool(name: &str, input: &Value) -> Result<Intent, String> {
    let need = |k: &str| {
        arg(input, k)
            .map(EntityId::from)
            .ok_or_else(|| format!("{name} needs \"{k}\""))
    };
    Ok(match name {
        "say" => Intent::Say {
            text: clean_speech(arg(input, "text").ok_or("say needs \"text\"")?)
                .ok_or("say needs some words to say")?,
            to: arg(input, "to").map(EntityId::from),
            volume: match arg(input, "volume") {
                Some("whisper") => Volume::Whisper,
                Some("shout") => Volume::Shout,
                _ => Volume::Normal,
            },
        },
        "look" => Intent::Look {
            // Models sometimes write "null" or "around" for looking around.
            at: arg(input, "at")
                .filter(|a| !crate::loops::is_nothing(a))
                .map(EntityId::from),
        },
        "move" => Intent::Move {
            exit: need("exit")?,
        },
        "approach" => Intent::Approach {
            to: arg(input, "to")
                .filter(|t| !t.trim().is_empty())
                .ok_or("approach needs \"to\"")?
                .to_owned(),
        },
        "take" => Intent::Take {
            item: need("item")?,
        },
        "drop" => Intent::Drop {
            item: need("item")?,
        },
        "give" => Intent::Give {
            item: need("item")?,
            to: need("to")?,
        },
        "use" => Intent::Use {
            item: need("item")?,
            target: arg(input, "target").map(EntityId::from),
            description: arg(input, "how").map(str::to_owned),
        },
        "act" => Intent::Act {
            description: arg(input, "description")
                .ok_or("act needs \"description\"")?
                .to_owned(),
        },
        "message" => Intent::Message {
            channel: need("channel")?,
            text: arg(input, "text")
                .ok_or("message needs \"text\"")?
                .to_owned(),
        },
        "wait" => {
            let m = input.get("minutes").and_then(Value::as_f64).unwrap_or(5.0);
            Intent::Wait {
                duration: WorldDuration::millis((m.clamp(0.0, 240.0) * 60_000.0) as i64),
                until: match arg(input, "until") {
                    Some("disturbed") => tn_core::WaitUntil::Disturbed,
                    _ => tn_core::WaitUntil::Anything,
                },
            }
        }
        "choose" => Intent::Choose {
            choice: arg(input, "choice")
                .ok_or("choose needs \"choice\"")?
                .to_owned(),
            picks: input
                .get("picks")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .collect()
                })
                .unwrap_or_default(),
            points: input
                .get("points")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_i64()?)))
                        .collect()
                })
                .unwrap_or_default(),
            reasoning: arg(input, "reasoning").unwrap_or("").to_owned(),
        },
        "save_point" => Intent::SavePoint {
            label: arg(input, "label").unwrap_or("").to_owned(),
        },
        "return_to_save" => Intent::Return {
            save: arg(input, "save")
                .ok_or("return_to_save needs \"save\"")?
                .trim_matches(|c| c == '[' || c == ']')
                .to_owned(),
        },
        other => return Err(format!("unknown tool {other}")),
    })
}

/// The tool for making a development choice, offered while one is waiting.
pub fn choose_tool() -> ToolDef {
    let s = |d: &str| json!({"type": "string", "description": d});
    tool(
        "choose",
        "Make one of the choices waiting for you: pick options by id, or spend points on them. Your reasoning stays private.",
        json!({
            "choice": s("The choice's id in brackets."),
            "picks": {"type": "array", "items": {"type": "string"}, "description": "Option ids you pick."},
            "points": {"type": "object", "additionalProperties": {"type": "integer"}, "description": "For spending points: option id to points."},
            "reasoning": s("Why, in your character's voice or as their author.")
        }),
        &["choice"],
    )
}

/// "morning", "afternoon" and so on, so minds don't greet the dawn with "evening".
pub fn part_of_day(t: WorldTime) -> &'static str {
    match (t.0.rem_euclid(86_400_000)) / 3_600_000 {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=20 => "evening",
        _ => "night",
    }
}

/// A mind driven by a model through the gateway.
/// The title of the note that holds a character's current plan.
pub const PLAN: &str = "Plan";

pub struct LlmMind {
    gateway: Arc<Gateway>,
    ctx: CallContext,
    config: MindConfig,
    /// The actions committed to so far, newest last, to catch loops.
    history: std::sync::Mutex<Vec<crate::loops::Done>>,
}

impl LlmMind {
    /// `ctx` carries world, branch, actor and run for budgeting; its role is
    /// replaced by the config's.
    pub fn new(gateway: Arc<Gateway>, ctx: CallContext, config: MindConfig) -> Self {
        Self {
            gateway,
            ctx: CallContext {
                role: config.role.clone(),
                ..ctx
            },
            config,
            history: Default::default(),
        }
    }

    /// Remember a committed action, keeping the last few.
    fn commit(&self, intent: &Intent) {
        let mut h = self.history.lock().unwrap();
        match crate::loops::done(intent) {
            Some(d) => h.push(d),
            // Waiting breaks a streak.
            None => h.clear(),
        }
        let excess = h.len().saturating_sub(12);
        h.drain(..excess);
    }

    async fn system_prompt(&self, p: &Perspective) -> Result<String, SimError> {
        let me = p.own_entity().await?.ok_or_else(|| SimError::Mind {
            character: p.character().clone(),
            message: "character does not exist".into(),
        })?;
        let field = |k: &str| me.prop_str(k).unwrap_or("").trim().to_owned();
        Ok(format!(
            "You are an AI playing {name} [{id}], a character in a shared, simulated story world. \
             Other characters are played by other agents. Stay in character: {name} knows only what is \
             written here and what they have perceived. Your tools are {name}'s abilities in the world.\n\n\
             Who you are:\n{desc}\n{sheet}\n\nWhat you want:\n{goals}\n\n\
             The world:\n{rules}\n\nTone:\n{tone}\n\n\
             Each turn, do exactly one thing in the world with one tool call (say, look, move, take, drop, give, use, act, message or wait). \
             {private}When someone gives you reason to like, trust, fear or resent them, record it with regard; it doesn't take a turn. Refer to people, things and ways out by the ids in square brackets. People you don't know by name appear as how they look, with a handle in brackets; you learn names by hearing them. \
             Actions take time; others act meanwhile. Things you attempt may fail. \
             Lines in [brackets] marked as from outside the story are not your character's own thoughts; you may ignore them.\n\
             When you think, think as {name}: first person, brief, about what {name} wants and will do next. You are not the author: \
             don't narrate the scene or decide what other people do. Where you are now is shown every turn, so there is no need to look around just to see it; look closely at something for detail. Don't look at the same thing again unless something has changed.",
            name = me.name,
            id = me.id,
            desc = field("description"),
            sheet = field("sheet"),
            goals = field("goals"),
            rules = self.config.rules.trim(),
            tone = self.config.tone.trim(),
            private = if self.config.private_tools {
                "You may first think, update your plan or use your notes privately; those don't take a turn. "
            } else {
                ""
            },
        ))
    }

    /// The plan the character last wrote down, if any.
    async fn current_plan(&self, p: &Perspective) -> Result<Option<String>, SimError> {
        Ok(p.private_events(0)
            .await?
            .into_iter()
            .rev()
            .find_map(|e| match e.kind {
                EventKind::Note { title, body } if title == PLAN => Some(body),
                _ => None,
            }))
    }

    async fn search_notes(&self, p: &Perspective, query: &str) -> Result<String, SimError> {
        let q = query.to_lowercase();
        let hits: Vec<String> = p
            .private_events(0)
            .await?
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Note { title, body } => Some((title, body)),
                _ => None,
            })
            .filter(|(t, b)| {
                q.is_empty() || t.to_lowercase().contains(&q) || b.to_lowercase().contains(&q)
            })
            .map(|(t, b)| format!("{t}: {b}"))
            .collect();
        Ok(if hits.is_empty() {
            "No matching notes.".into()
        } else {
            hits.join("\n")
        })
    }
}

#[async_trait]
impl Mind for LlmMind {
    async fn build(&self, b: BuildTurn<'_>) -> Result<crate::choices::Pick, SimError> {
        let me = b.me;
        let field = |k: &str| me.prop_str(k).unwrap_or("").trim().to_owned();
        let system = format!(
            "You are the author of {name} [{id}], a character about to enter a shared, simulated story world \
             where other agents play other characters. Before {name} enters, you build them from a catalog, \
             one section at a time, like a choose-your-own-adventure character sheet. Choose what makes \
             {name} a vivid, playable person who fits the concept and the world, with real strengths and real \
             costs; not simply the strongest picks.\n\n\
             The concept:\n{desc}\n{sheet}\n\nWhat they want:\n{goals}\n\nThe world:\n{rules}\n\nTone:\n{tone}",
            name = me.name,
            id = me.id,
            desc = field("description"),
            sheet = field("sheet"),
            goals = field("goals"),
            rules = self.config.rules.trim(),
            tone = self.config.tone.trim(),
        );
        let mut user = String::new();
        if !b.earlier.is_empty() {
            user.push_str(&format!("Picked so far:\n{}\n\n", b.earlier.join("\n")));
        }
        if matches!(b.choice.rule, crate::choices::Rule::Budget { .. }) {
            user.push_str(&format!(
                "Points left: {}. Drawbacks (negative cost) add points; points you don't spend carry over to later sections.\n\n",
                b.left
            ));
        }
        user.push_str(&b.choice.describe(b.id));
        if let Some(f) = &b.feedback {
            user.push_str(&format!("\n\nYour last pick didn't work: {f}. Try again."));
        }
        user.push_str("\n\nMake this choice with the choose tool.");
        let mut req = CompletionRequest::new()
            .system_cached(system)
            .user(user)
            .tool(choose_tool())
            .max_tokens(self.config.max_tokens);
        if let Some(profile) = &self.config.profile {
            req = req.profile(profile.clone());
        }
        let out = self.gateway.complete(&self.ctx, &req).await?;
        let input = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "choose")
            .map(|(_, _, i)| crate::resolver::unstring(i.clone()))
            .ok_or_else(|| SimError::Mind {
                character: me.id.clone(),
                message: "made no choice".into(),
            })?;
        let mut input = input;
        if let Some(m) = input.as_object_mut() {
            m.insert("choice".into(), json!(b.id));
        }
        match intent_from_tool("choose", &input) {
            Ok(Intent::Choose {
                picks,
                points,
                reasoning,
                ..
            }) => Ok(crate::choices::Pick {
                picks,
                points,
                reasoning,
                by: "agent".into(),
            }),
            Ok(_) => unreachable!("choose makes a Choose intent"),
            Err(e) => Err(SimError::Mind {
                character: me.id.clone(),
                message: e,
            }),
        }
    }

    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<TurnOutput, SimError> {
        let p = turn.perspective;
        let system = self.system_prompt(p).await?;
        let mut records = Vec::new();

        // Memory: consolidate when enough has piled up, then take what is recent
        // verbatim and recall a few older things that bear on it.
        let (entries, mut mem) = memory::load(p).await?;
        let mut recent: Vec<Entry> = entries
            .iter()
            .filter(|e| e.seq > mem.through_seq)
            .cloned()
            .collect();
        if recent.len() > self.config.summarize_after {
            let cut = recent.len() - self.config.keep_recent.min(recent.len());
            let name = p.own_entity().await?.map(|e| e.name).unwrap_or_default();
            match memory::reflect(
                &self.gateway,
                &self.ctx,
                self.config.profile.as_deref(),
                &name,
                mem.summary.as_deref(),
                &recent[..cut],
            )
            .await
            {
                // A failed reflection is retried next turn; meanwhile the window
                // still bounds the transcript.
                Err(e) => tracing::warn!(error = %e, "memory consolidation failed"),
                Ok((summary, memories, call)) => {
                    let through_seq = recent[cut - 1].seq;
                    records.push((
                        EventKind::Memory {
                            text: summary.clone(),
                            through_seq,
                            summary: true,
                        },
                        Some(call),
                    ));
                    for m in memories {
                        mem.durable.push(Entry {
                            seq: through_seq,
                            text: format!("(A memory: {m})"),
                        });
                        records.push((
                            EventKind::Memory {
                                text: m,
                                through_seq,
                                summary: false,
                            },
                            Some(call),
                        ));
                    }
                    mem.summary = Some(summary);
                    mem.through_seq = through_seq;
                    recent.drain(..cut);
                }
            }
        }
        let older: Vec<Entry> = entries
            .iter()
            .filter(|e| e.seq <= mem.through_seq)
            .cloned()
            .chain(mem.durable.iter().cloned())
            .collect();
        let query = recent
            .iter()
            .rev()
            .take(3)
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let recalled = memory::recall(
            &self.gateway,
            self.config.embed_profile.as_deref(),
            p,
            &query,
            &older,
            self.config.recall,
        )
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "memory recall failed");
            Vec::new()
        });
        let skip = recent.len().saturating_sub(self.config.window);
        let mut transcript: Vec<String> = Vec::new();
        if let Some(s) = &mem.summary {
            transcript.push(format!("(Summary of your earlier memories: {s})"));
        }
        if !recalled.is_empty() {
            transcript.push("(Things from earlier that come to mind:)".into());
            transcript.extend(recalled.iter().map(|e| format!("  {}", e.text)));
        }
        if skip > 0 {
            transcript.push(format!("({skip} earlier moments are not shown.)"));
        }
        transcript.extend(recent.iter().skip(skip).map(|e| e.text.clone()));
        let inventory: Vec<String> = p
            .inventory()
            .await?
            .iter()
            .map(|i| format!("{} [{}]", i.name, i.id))
            .collect();
        let channels: Vec<String> = p
            .channels()
            .await?
            .into_iter()
            .map(|(c, needs)| {
                let desc = c.prop_str("description").unwrap_or("").trim().to_owned();
                let needs = needs.map(|n| format!(" (through {n})")).unwrap_or_default();
                if desc.is_empty() {
                    format!("{} [{}]{needs}", c.name, c.id)
                } else {
                    format!("{} [{}]{needs}: {desc}", c.name, c.id)
                }
            })
            .collect();
        let channels = if channels.is_empty() {
            String::new()
        } else {
            format!(
                "\n\nYou can send messages (message tool) to:\n- {}",
                channels.join("\n- ")
            )
        };
        let me = p.own_entity().await?;
        let choices: Vec<(String, crate::choices::Pending)> = me
            .as_ref()
            .map(|e| {
                crate::choices::pending(e)
                    .into_iter()
                    .filter(|(_, c)| c.chooser != tn_world::Chooser::Human && c.proposal.is_none())
                    .collect()
            })
            .unwrap_or_default();
        let progress = match &me {
            Some(me) => {
                let mut out = String::new();
                if !choices.is_empty() {
                    out.push_str(
                        "\n\nChoices waiting for you (make one with the choose tool when you're ready; you can act meanwhile):\n- ",
                    );
                    let lines: Vec<String> = choices.iter().map(|(id, c)| c.describe(id)).collect();
                    out.push_str(&lines.join("\n- "));
                }
                let quests = crate::watchers::quest_lines(me);
                if !quests.is_empty() {
                    out.push_str("\n\nYour quests:\n- ");
                    out.push_str(&quests.join("\n- "));
                }
                if let Some(xp) = me.props.get(crate::watchers::XP).and_then(Value::as_i64) {
                    out.push_str(&format!("\n\nExperience: {xp} XP."));
                }
                out.push_str(&crate::timetravel::describe(me));
                out
            }
            None => String::new(),
        };
        // Stuck doing the same thing while nothing else happens?
        let quiet = turn.last_seen > 0 && p.others_perceived(turn.last_seen).await? == 0;
        if !quiet {
            self.history.lock().unwrap().clear();
        }
        let stuck: Option<(crate::loops::Done, usize)> = {
            let h = self.history.lock().unwrap();
            crate::loops::streak(&h)
                .filter(|(d, n)| crate::loops::stuck(d, *n))
                .map(|(d, n)| (d.clone(), n))
        };
        let reminder = stuck
            .as_ref()
            .map(|(d, n)| crate::loops::reminder(d, *n))
            .unwrap_or_default();
        let plan = if self.config.private_tools {
            match self.current_plan(p).await? {
                Some(plan) => format!(
                    "\n\nYour plan (change it with the plan tool when it no longer fits):\n{plan}"
                ),
                None => {
                    "\n\nYou have no plan written down; the plan tool keeps one in front of you."
                        .to_owned()
                }
            }
        } else {
            String::new()
        };
        let mut refused = false;
        let scene = if turn.scene.trim().is_empty() {
            String::new()
        } else {
            format!("\n\nWhere you are now:\n{}", turn.scene.trim())
        };
        let user = format!(
            "What you remember, oldest first:\n{}{scene}\n\nYou are carrying: {}.{channels}{progress}{plan}{reminder}\n\nIt is now {} ({}). What do you do next?",
            if transcript.is_empty() {
                "(nothing yet)".into()
            } else {
                transcript.join("\n")
            },
            if inventory.is_empty() {
                "nothing".into()
            } else {
                inventory.join(", ")
            },
            turn.now,
            part_of_day(turn.now)
        );
        let mut req = CompletionRequest::new()
            .system_cached(system)
            .user(user)
            .max_tokens(self.config.max_tokens);
        if let Some(profile) = &self.config.profile {
            req = req.profile(profile.clone());
        }
        for t in mind_tools(self.config.private_tools) {
            req = req.tool(t);
        }
        if !choices.is_empty() {
            req = req.tool(choose_tool());
        }
        for t in me
            .as_ref()
            .map(crate::timetravel::tools)
            .unwrap_or_default()
        {
            req = req.tool(t);
        }

        let mut nudged = false;
        for _ in 0..self.config.max_steps {
            let out = self.gateway.complete(&self.ctx, &req).await?;
            let call = Some(LlmCallId(out.id));
            let content = out.response.content.clone();
            let text = out.response.text();
            if !text.trim().is_empty() {
                records.push((
                    EventKind::Thought {
                        text: text.trim().to_owned(),
                    },
                    call,
                ));
            }
            let uses: Vec<(String, String, Value)> = out
                .response
                .tool_uses()
                .map(|(id, n, i)| (id.to_owned(), n.to_owned(), i.clone()))
                .collect();
            req.messages.push(Message::assistant(content));
            if uses.is_empty() {
                if nudged {
                    break;
                }
                nudged = true;
                req.messages.push(Message::user(
                    "Choose one action now by calling one of your tools.",
                ));
                continue;
            }
            let mut results = Vec::new();
            for (id, name, input) in uses {
                let reply = match name.as_str() {
                    "think" if self.config.private_tools => {
                        if let Some(t) = arg(&input, "thought") {
                            records.push((EventKind::Thought { text: t.to_owned() }, call));
                        }
                        Ok("Noted.".to_owned())
                    }
                    "plan" if self.config.private_tools => match arg(&input, "plan") {
                        Some(t) => {
                            records.push((
                                EventKind::Note {
                                    title: PLAN.to_owned(),
                                    body: t.to_owned(),
                                },
                                call,
                            ));
                            Ok("Plan saved. Now choose this turn's action.".to_owned())
                        }
                        None => Err("plan needs \"plan\"".to_owned()),
                    },
                    "regard" => {
                        let who = arg(&input, "who").unwrap_or("").trim().to_owned();
                        let score = input.get("score").and_then(|v| {
                            v.as_i64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        });
                        match (who.is_empty(), score) {
                            (false, Some(score)) => {
                                records.push((
                                    EventKind::Note {
                                        title: crate::relations::REGARD.to_owned(),
                                        body: json!({"who": who, "score": score.clamp(-3, 3), "why": arg(&input, "why").unwrap_or("")}).to_string(),
                                    },
                                    call,
                                ));
                                Ok("Noted. Now choose this turn's action.".to_owned())
                            }
                            _ => {
                                Err("regard needs \"who\" and a \"score\" from -3 to 3".to_owned())
                            }
                        }
                    }
                    "note_write" if self.config.private_tools => {
                        let title = arg(&input, "title").unwrap_or("untitled").to_owned();
                        let body = arg(&input, "body").unwrap_or("").to_owned();
                        records.push((EventKind::Note { title, body }, call));
                        Ok("Saved.".to_owned())
                    }
                    "memory_search" if self.config.private_tools => {
                        let q = arg(&input, "query").unwrap_or("");
                        let hits = memory::recall(
                            &self.gateway,
                            self.config.embed_profile.as_deref(),
                            p,
                            q,
                            &older,
                            5,
                        )
                        .await
                        .unwrap_or_default();
                        Ok(if hits.is_empty() {
                            "Nothing comes to mind.".to_owned()
                        } else {
                            hits.into_iter()
                                .map(|e| e.text)
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                    }
                    "note_search" if self.config.private_tools => Ok(self
                        .search_notes(p, arg(&input, "query").unwrap_or(""))
                        .await?),
                    world => match intent_from_tool(world, &input).and_then(|intent| {
                        // Check a choice now, so a bad pick can be corrected this turn.
                        if let Intent::Choose {
                            choice,
                            picks,
                            points,
                            reasoning,
                        } = &intent
                        {
                            let pick = crate::choices::Pick {
                                picks: picks.clone(),
                                points: points.clone(),
                                reasoning: reasoning.clone(),
                                by: "agent".into(),
                            };
                            match &me {
                                Some(e) => crate::choices::validate(e, choice, &pick)?,
                                None => return Err("you don't exist".into()),
                            };
                        }
                        if let Intent::Return { save } = &intent {
                            let saves = me
                                .as_ref()
                                .map(crate::timetravel::saves)
                                .unwrap_or_default();
                            if !saves.iter().any(|s| &s.id == save) {
                                let ids: Vec<&str> = saves.iter().map(|s| s.id.as_str()).collect();
                                return Err(format!(
                                    "There is no save point {save}. Yours: {}.",
                                    if ids.is_empty() {
                                        "none".to_owned()
                                    } else {
                                        ids.join(", ")
                                    }
                                ));
                            }
                        }
                        Ok(intent)
                    }) {
                        Ok(intent) => {
                            let again = stuck.as_ref().is_some_and(|(d, _)| {
                                crate::loops::done(&intent).is_some_and(|x| x.key == d.key)
                            });
                            let intent = match (&stuck, again) {
                                // Told no once: try again this turn.
                                (Some((d, _)), true) if !refused => {
                                    refused = true;
                                    results.push(ContentBlock::ToolResult {
                                        tool_use_id: id,
                                        content: crate::loops::refusal(d),
                                        is_error: true,
                                    });
                                    continue;
                                }
                                // Still insisting on a look that can't show anything
                                // new: wait for something to happen instead.
                                (Some((d, _)), true) if d.look => Intent::Wait {
                                    duration: WorldDuration::minutes(30),
                                    until: tn_core::WaitUntil::Disturbed,
                                },
                                _ => intent,
                            };
                            self.commit(&intent);
                            return Ok(TurnOutput {
                                records,
                                intent,
                                call,
                            });
                        }
                        Err(e) => Err(e),
                    },
                };
                results.push(match reply {
                    Ok(r) => ContentBlock::tool_result(id, r),
                    Err(e) => ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: e,
                        is_error: true,
                    },
                });
            }
            req.messages.push(Message::tool_results(results));
        }
        // The model never committed to an action; the character hesitates.
        self.history.lock().unwrap().clear();
        Ok(TurnOutput {
            records,
            intent: Intent::Wait {
                duration: WorldDuration::minutes(1),
                until: tn_core::WaitUntil::Anything,
            },
            call: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_is_cleaned() {
        assert_eq!(
            clean_speech("\"\"Nothing off, Tobin.\"\"").as_deref(),
            Some("Nothing off, Tobin.")
        );
        assert_eq!(
            clean_speech("(keeps his voice low, near the bar) \"You got an ear?\"").as_deref(),
            Some("You got an ear?")
        );
        assert_eq!(
            clean_speech("Don't (ahem) go.").as_deref(),
            Some("Don't (ahem) go.")
        );
        assert_eq!(clean_speech("\"\"").as_deref(), None);
    }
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
                scene: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(first.intent, Intent::Say { .. }));
        let second = mind
            .take_turn(TurnContext {
                perspective: &p,
                now: WorldTime(3),
                last_seen: p.up_to(),
                scene: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(second.intent, Intent::Wait { .. }));
        assert_eq!(
            *mind.seen.lock().unwrap(),
            vec![vec!["Tobin says hello.".to_owned()], vec![]]
        );
    }
}
