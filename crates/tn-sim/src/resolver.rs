//! Resolution: characters intend, the world decides (design §8).
//!
//! Unambiguous intents (speaking, looking, walking through an exit, picking
//! something up) are resolved in plain Rust. Freeform actions go to the LLM
//! resolver in one call per beat, so simultaneous actions are ruled together.
//! Every proposed state change is validated against a working copy of the state
//! before it is returned.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tn_core::{
    EntityId, EntityKind, EventKind, ExitTarget, Intent, LlmCallId, LoreFact, PerceptionDraft,
    StateOp, Visibility, Volume, WorldDuration, WorldState, WorldTime,
};
use tn_llm::{CallContext, CompletionRequest, ContentBlock, Gateway, Message, ToolDef};

use crate::SimError;
use crate::channels;
use crate::describe::{
    description, exists_at, find, is_fixed, is_open_container, location_of, look_around, look_at,
    name_of,
};
use crate::perceive;
use crate::positions;
use crate::recognize;
use crate::visibility;
pub use tn_world::{DicePolicy, Improvise, Ruleset};

use crate::memory::EmbeddingCache;

/// One intent submitted in a beat.
#[derive(Clone, Debug)]
pub struct Submitted {
    pub actor: EntityId,
    pub intent: Intent,
}

/// Something to write: an optional state change, then a narrative event with its
/// perceptions.
#[derive(Clone, Debug)]
pub struct Effect {
    pub actor: EntityId,
    pub ops: Vec<StateOp>,
    pub kind: EventKind,
    pub visibility: Visibility,
    pub perceptions: Vec<PerceptionDraft>,
    pub call: Option<LlmCallId>,
}

#[derive(Clone, Debug, Default)]
pub struct Resolution {
    pub effects: Vec<Effect>,
    pub durations: BTreeMap<EntityId, WorldDuration>,
    pub facts: Vec<(LoreFact, Option<LlmCallId>)>,
    /// Dice the referee rolled, with its reason for each.
    pub rolls: Vec<(crate::dice::Roll, String, Option<LlmCallId>)>,
    /// New precedents: (question, answer, sources).
    pub rulings: Vec<(String, String, Vec<String>, Option<LlmCallId>)>,
    /// Why the ruling was escalated to the review model, if it was.
    pub reviewed: Option<(String, Option<LlmCallId>)>,
    /// Things set to happen later: (place, after how long, what happens).
    pub later: Vec<LaterChange>,
    /// Places, items or people to redescribe: (which, how many recent events
    /// to read, what changed).
    pub redescribe: Vec<(EntityId, usize, String, Option<LlmCallId>)>,
    /// People called into being by these outcomes.
    pub summons: Vec<Summoned>,
}

/// Someone a ruling calls into being, to be created with a mind of their own.
#[derive(Clone, Debug)]
pub struct Summoned {
    /// Who summoned them.
    pub by: EntityId,
    pub location: EntityId,
    pub name: String,
    pub description: String,
    pub sheet: String,
    pub goals: String,
    /// Whom they obey, if anyone.
    pub serves: Option<EntityId>,
    /// How long until they vanish, if they do.
    pub lasts: Option<WorldDuration>,
    /// The place they vanish on leaving, if any (a holodeck).
    pub bound_to: Option<EntityId>,
    pub call: Option<LlmCallId>,
}

fn outcome_kind(
    summary: String,
    public: &str,
    hidden: Option<String>,
    d: WorldDuration,
) -> EventKind {
    EventKind::Outcome {
        summary,
        public_text: public.to_owned(),
        hidden_truth: hidden.filter(|h| !h.trim().is_empty()),
        duration: Some(d),
    }
}

/// Names learned by hearing them: a speaker who says their own name introduces
/// themselves to everyone who hears the words, and someone addressed by name is
/// introduced to the others.
fn speech_introductions(
    state: &WorldState,
    speaker: &EntityId,
    text: &str,
    volume: Volume,
    to: Option<&EntityId>,
) -> Vec<StateOp> {
    let hearers: Vec<EntityId> = match volume {
        Volume::Whisper => to.into_iter().cloned().collect(),
        _ => perceive::bystanders(state, speaker),
    };
    let mut pairs = Vec::new();
    if let Some(me) = state.get(speaker)
        && recognize::mentions(text, &me.name)
    {
        pairs.extend(hearers.iter().map(|h| (h.clone(), speaker.clone())));
    }
    if let Some(t) = to.and_then(|t| state.get(t))
        && recognize::mentions(text, &t.name)
    {
        pairs.extend(
            hearers
                .iter()
                .chain(std::iter::once(speaker))
                .filter(|h| **h != t.id)
                .map(|h| (h.clone(), t.id.clone())),
        );
    }
    recognize::introduce_all(state, &pairs)
}

/// A failed attempt that only the actor notices.
pub fn failure(actor: &EntityId, actor_text: &str, summary: String) -> Effect {
    Effect {
        actor: actor.clone(),
        ops: vec![],
        kind: outcome_kind(summary, "", None, WorldDuration::secs(2)),
        visibility: Visibility::Perceivable,
        perceptions: vec![PerceptionDraft::full(
            actor.clone(),
            tn_core::Sense::Proprioception,
            actor_text,
        )],
        call: None,
    }
}

pub(crate) enum Fast {
    Done(Vec<Effect>, WorldDuration),
    NeedsRuling,
}

fn speech_duration(text: &str) -> WorldDuration {
    let words = text.split_whitespace().count() as i64;
    WorldDuration::millis((words * 400).max(2_000))
}

/// Resolve an unambiguous intent against `state`, updating it.
#[cfg(test)]
pub(crate) fn fast_path(state: &mut WorldState, actor: &EntityId, intent: &Intent) -> Fast {
    fast_path_with(state, actor, intent, Improvise::Mundane)
}

fn fast_path_with(
    state: &mut WorldState,
    actor: &EntityId,
    intent: &Intent,
    improvise: Improvise,
) -> Fast {
    let who = name_of(state, actor);
    let fail = |text: String| {
        Fast::Done(
            vec![failure(actor, &text, format!("{who} failed: {text}"))],
            WorldDuration::secs(2),
        )
    };
    let Some(loc) = location_of(state, actor).map(|l| l.id.clone()) else {
        return fail("You are nowhere.".into());
    };
    let simple = |state: &WorldState, ops: Vec<StateOp>, you: String, them: String, d: i64| {
        let perceptions = perceive::outcome(state, actor, &you, &them, &BTreeMap::new());
        Fast::Done(
            vec![Effect {
                actor: actor.clone(),
                ops,
                kind: outcome_kind(them.clone(), &them, None, WorldDuration::secs(d)),
                visibility: Visibility::Perceivable,
                perceptions,
                call: None,
            }],
            WorldDuration::secs(d),
        )
    };
    match intent {
        Intent::Say { text, to, volume } => {
            let to = to.as_ref().and_then(|t| find(state, actor, t.as_str()));
            // Speaking aloud gives a hidden speaker away; a whisper doesn't.
            let mut ops = if *volume == Volume::Whisper {
                vec![]
            } else {
                visibility::end_hiding(state, actor)
            };
            let _ = state.apply_all(&ops);
            let perceptions = perceive::speech(state, actor, text, *volume, to.as_ref());
            ops.extend(speech_introductions(
                state,
                actor,
                text,
                *volume,
                to.as_ref(),
            ));
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops,
                    kind: EventKind::Speech {
                        speaker: actor.clone(),
                        text: text.clone(),
                        volume: *volume,
                        to,
                    },
                    visibility: Visibility::Perceivable,
                    perceptions,
                    call: None,
                }],
                speech_duration(text),
            )
        }
        Intent::Look { at } => {
            let (text, summary) = match at {
                None => (look_around(state, actor), format!("{who} looks around")),
                Some(r) => match find(state, actor, r.as_str()) {
                    Some(id) => (
                        look_at(state, actor, &id),
                        format!("{who} looks at {}", name_of(state, &id)),
                    ),
                    // Scenery from a description, or something not modelled as an
                    // entity: the referee describes it.
                    None if improvise == Improvise::Strict => {
                        return fail(format!("You don't see \"{r}\" here."));
                    }
                    None => return Fast::NeedsRuling,
                },
            };
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops: vec![],
                    kind: outcome_kind(summary, "", None, WorldDuration::secs(5)),
                    visibility: Visibility::Perceivable,
                    perceptions: vec![PerceptionDraft::full(
                        actor.clone(),
                        tn_core::Sense::Sight,
                        text,
                    )],
                    call: None,
                }],
                WorldDuration::secs(5),
            )
        }
        Intent::Move { exit } => {
            let Some(id) = find(state, actor, exit.as_str()) else {
                return fail(format!("There is no way out called \"{exit}\" here."));
            };
            let e = state.get(&id).expect("found").clone();
            if e.kind != EntityKind::Exit || e.container.as_ref() != Some(&loc) {
                return fail(format!("{} is not a way out of here.", e.name));
            }
            if e.props
                .get("locked")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return fail(format!("{} is locked.", e.name));
            }
            // An unexplored way leads somewhere made when the traveller gets
            // there (see worldbuild).
            let toward = match &e.target {
                Some(ExitTarget::Location { id: dest }) => name_of(state, dest),
                Some(ExitTarget::Stub { hint }) => format!("somewhere unexplored ({hint})"),
                None => return fail(format!("{} leads nowhere you can go yet.", e.name)),
            };
            // The traveller is on the way (inside the exit) until the engine
            // brings them in when the journey ends.
            let before = state.clone();
            // Leaving a hiding place ends the hiding (unseen, as they slip away).
            let mut ops = visibility::end_hiding(state, actor);
            // Taking a hidden way gives it away to whoever sees them go.
            let mut saw: Vec<EntityId> = perceive::bystanders(state, actor)
                .into_iter()
                .filter(|b| visibility::sees(state, b, actor))
                .collect();
            saw.push(actor.clone());
            ops.extend(crate::describe::reveal_exit(&e, &saw));
            if state.get(actor).and_then(positions::spot_of).is_some() {
                ops.push(positions::put(actor, None));
            }
            // Leaving stops any watching at a way out.
            if state
                .get(actor)
                .is_some_and(|a| a.props.contains_key(perceive::WATCHING))
            {
                ops.push(StateOp::SetProp {
                    entity: actor.clone(),
                    key: perceive::WATCHING.into(),
                    value: Value::Null,
                });
            }
            ops.push(StateOp::MoveTo {
                entity: actor.clone(),
                container: id.clone(),
            });
            if state.apply_all(&ops).is_err() {
                return fail("You can't go that way.".into());
            }
            let secs = e
                .props
                .get("travel_secs")
                .and_then(Value::as_i64)
                .unwrap_or(10)
                .max(1);
            let summary = format!("{who} sets off by {} toward {toward}", e.name);
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops,
                    kind: outcome_kind(summary, "", None, WorldDuration::secs(secs)),
                    visibility: Visibility::Perceivable,
                    perceptions: perceive::departure(&before, actor, &e.name),
                    call: None,
                }],
                WorldDuration::secs(secs),
            )
        }
        Intent::Approach { to } => {
            let Some((spot, also)) = positions::target(state, actor, to) else {
                return fail("Move where?".into());
            };
            if state
                .get(actor)
                .and_then(positions::spot_of)
                .is_some_and(|s| s == spot)
            {
                return fail(format!("You are already {spot}."));
            }
            // A spot nobody named yet: the referee says whether it is there in
            // a strict world; otherwise it is, and the place remembers it.
            let new = also.is_none() && !positions::is_listed(state, &loc, &spot);
            let named_here = positions::spots_at(state, &loc).contains(&spot);
            if new && !named_here && improvise == Improvise::Strict {
                return Fast::NeedsRuling;
            }
            // Moving about gives a hidden mover away.
            let mut ops = visibility::end_hiding(state, actor);
            if new && let Some(op) = positions::remember(state, &loc, &spot) {
                ops.push(op);
            }
            ops.push(positions::put(actor, Some(&spot)));
            if let Some(other) = &also {
                ops.push(positions::put(other, Some(&spot)));
            }
            let before = state.clone();
            if state.apply_all(&ops).is_err() {
                return fail("You can't get there.".into());
            }
            simple(
                &before,
                ops,
                format!("You move, and are now {spot}."),
                format!("{who} moves, and is now {spot}."),
                5,
            )
        }
        Intent::Take { item } => {
            let Some(id) = find(state, actor, item.as_str()) else {
                // Something nobody listed: the referee may decide it is there,
                // unless something by that name is already here out of reach.
                if improvise == Improvise::Strict || exists_at(state, &loc, item.as_str()) {
                    return fail(format!("You don't see \"{item}\" here."));
                }
                return Fast::NeedsRuling;
            };
            let e = state.get(&id).expect("found").clone();
            let holder = e.container.as_ref().and_then(|c| state.get(c)).cloned();
            if e.kind != EntityKind::Item {
                return fail(format!("You can't pick up {}.", e.name));
            }
            if holder.as_ref().map(|h| &h.id) == Some(actor) {
                return fail(format!("You already have {}.", e.name));
            }
            if is_fixed(&e) {
                return fail(format!("{} won't budge.", e.name));
            }
            match &holder {
                Some(h) if h.kind == EntityKind::Character => {
                    return fail(format!(
                        "{} has {}. Ask, or try something else.",
                        h.name, e.name
                    ));
                }
                Some(h) if h.id == loc || is_open_container(h) => {}
                _ => return fail(format!("You can't reach {}.", e.name)),
            }
            // Something at another spot: cross to it first.
            let there = holder
                .as_ref()
                .filter(|h| h.id != loc)
                .unwrap_or(&e)
                .clone();
            let cross = positions::spot_of(&there)
                .filter(|s| state.get(actor).and_then(positions::spot_of) != Some(*s))
                .map(str::to_owned);
            let mut ops = vec![StateOp::MoveTo {
                entity: id.clone(),
                container: actor.clone(),
            }];
            if e.props.contains_key(positions::SPOT) {
                ops.push(positions::put(&id, None));
            }
            if let Some(s) = &cross {
                ops.push(positions::put(actor, Some(s)));
            }
            let before = state.clone();
            if state.apply_all(&ops).is_err() {
                return fail(format!("You can't take {}.", e.name));
            }
            let (you, them) = match &cross {
                Some(s) => (
                    format!("You cross the room ({s}) and take {}.", e.name),
                    format!("{who} crosses the room ({s}) and takes {}.", e.name),
                ),
                None => (
                    format!("You take {}.", e.name),
                    format!("{who} takes {}.", e.name),
                ),
            };
            simple(&before, ops, you, them, if cross.is_some() { 6 } else { 3 })
        }
        Intent::Drop { item } => {
            let Some(id) = find(state, actor, item.as_str())
                .filter(|i| state.get(i).and_then(|e| e.container.as_ref()) == Some(actor))
            else {
                return fail(format!("You aren't carrying \"{item}\"."));
            };
            let mut ops = vec![StateOp::MoveTo {
                entity: id.clone(),
                container: loc.clone(),
            }];
            if let Some(s) = state.get(actor).and_then(positions::spot_of) {
                ops.push(positions::put(&id, Some(s)));
            }
            let before = state.clone();
            state.apply_all(&ops).expect("held item can be dropped");
            let name = name_of(state, &id);
            simple(
                &before,
                ops,
                format!("You put down {name}."),
                format!("{who} puts down {name}."),
                2,
            )
        }
        Intent::Give { item, to } => {
            let held = find(state, actor, item.as_str())
                .filter(|i| state.get(i).and_then(|e| e.container.as_ref()) == Some(actor));
            let Some(id) = held else {
                return fail(format!("You aren't carrying \"{item}\"."));
            };
            let Some(rec) = find(state, actor, to.as_str()).filter(|r| {
                state
                    .get(r)
                    .is_some_and(|e| e.kind == EntityKind::Character)
                    && r != actor
            }) else {
                return fail(format!("There is nobody called \"{to}\" here."));
            };
            let (iname, rname) = (name_of(state, &id), name_of(state, &rec));
            // Handing something over gives a hidden giver away.
            let mut ops = visibility::end_hiding(state, actor);
            ops.push(StateOp::MoveTo {
                entity: id,
                container: rec.clone(),
            });
            // Someone at another spot: go over to them first.
            if let Some(s) = state.get(&rec).and_then(positions::spot_of)
                && state.get(actor).and_then(positions::spot_of) != Some(s)
            {
                ops.push(positions::put(actor, Some(s)));
            }
            let before = state.clone();
            state.apply_all(&ops).expect("held item can be given");
            let mut overrides = BTreeMap::new();
            let giver = if visibility::sees(state, &rec, actor) {
                who.clone()
            } else {
                "An unseen hand".into()
            };
            overrides.insert(rec, format!("{giver} gives you {iname}."));
            let perceptions = perceive::outcome_across(
                &before,
                state,
                actor,
                &format!("You give {iname} to {rname}."),
                &format!("{who} gives {iname} to {rname}."),
                &overrides,
            );
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops,
                    kind: outcome_kind(
                        format!("{who} gives {iname} to {rname}"),
                        "",
                        None,
                        WorldDuration::secs(3),
                    ),
                    visibility: Visibility::Perceivable,
                    perceptions,
                    call: None,
                }],
                WorldDuration::secs(3),
            )
        }
        Intent::Equip { item, slot } => {
            let Some(id) = find(state, actor, item.as_str()) else {
                return fail(format!("You aren't carrying \"{item}\"."));
            };
            let ops = vec![StateOp::Equip {
                character: actor.clone(),
                item: id.clone(),
                slot: slot.clone(),
            }];
            let before = state.clone();
            if let Err((_, e)) = state.apply_all(&ops) {
                return fail(format!("You can't: {e}."));
            }
            let n = name_of(state, &id);
            simple(
                &before,
                ops,
                format!("You put on {n}."),
                format!("{who} puts on {n}."),
                5,
            )
        }
        Intent::Unequip { item } => {
            let Some(id) = find(state, actor, item.as_str()) else {
                return fail(format!("You aren't wearing \"{item}\"."));
            };
            let ops = vec![StateOp::Unequip {
                character: actor.clone(),
                item: id.clone(),
            }];
            let before = state.clone();
            if let Err((_, e)) = state.apply_all(&ops) {
                return fail(format!("You can't: {e}."));
            }
            let n = name_of(state, &id);
            simple(
                &before,
                ops,
                format!("You take off {n}."),
                format!("{who} takes off {n}."),
                5,
            )
        }
        Intent::Wait { duration, .. } => {
            let d = WorldDuration(duration.0.clamp(10_000, 2 * 3_600_000));
            Fast::Done(vec![], d)
        }
        Intent::Message { channel, text } => {
            let Some(ch) = channels::find_channel(state, actor, channel.as_str()) else {
                return fail(format!("You have no way to reach \"{channel}\"."));
            };
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops: vec![],
                    kind: EventKind::Message {
                        channel: ch.id.clone(),
                        text: text.clone(),
                    },
                    visibility: Visibility::Perceivable,
                    perceptions: channels::post(state, actor, ch, text),
                    call: None,
                }],
                speech_duration(text),
            )
        }
        Intent::Choose {
            choice,
            picks,
            points,
            reasoning,
        } => {
            let pick = crate::choices::Pick {
                picks: picks.clone(),
                points: points.clone(),
                reasoning: reasoning.clone(),
                by: "agent".into(),
            };
            let Some(pending) = state
                .get(actor)
                .and_then(|e| crate::choices::pending(e).remove(choice))
            else {
                return fail(format!("There is no choice {choice} waiting for you."));
            };
            let d = pending
                .takes_minutes
                .map(|m| m.clamp(0, 24 * 60) * 60)
                .unwrap_or(1)
                .max(1);
            let (ops, you) = match pending.chooser {
                tn_world::Chooser::Human => {
                    return fail("That choice is your author's to make, not yours.".into());
                }
                tn_world::Chooser::AgentProposes => {
                    match crate::choices::propose(state, actor, choice, &pick) {
                        Ok(ops) => (
                            ops,
                            "You settle on your choice; your author will confirm it.".to_owned(),
                        ),
                        Err(e) => return fail(format!("That choice doesn't work: {e}.")),
                    }
                }
                tn_world::Chooser::Agent => {
                    match crate::choices::apply(state, actor, choice, &pick) {
                        Ok((ops, names)) => (ops, format!("You chose: {names}.")),
                        Err(e) => return fail(format!("That choice doesn't work: {e}.")),
                    }
                }
            };
            state.apply_all(&ops).expect("validated choice applies");
            let summary = format!("{who} chose ({}): {you}", pending.prompt.trim());
            Fast::Done(
                vec![Effect {
                    actor: actor.clone(),
                    ops,
                    kind: outcome_kind(summary, "", None, WorldDuration::secs(d)),
                    visibility: Visibility::Perceivable,
                    perceptions: vec![PerceptionDraft::full(
                        actor.clone(),
                        tn_core::Sense::Proprioception,
                        you,
                    )],
                    call: None,
                }],
                WorldDuration::secs(d),
            )
        }
        // The engine handles these for time travellers before resolution.
        Intent::SavePoint { .. } | Intent::Return { .. } => {
            fail("Nothing happens: you have no power over time.".into())
        }
        Intent::Act { .. } | Intent::Use { .. } => Fast::NeedsRuling,
    }
}

/// The LLM resolver's structured answer.
#[derive(Debug, Deserialize)]
struct Ruling {
    outcomes: Vec<RulingOutcome>,
    #[serde(default)]
    facts: Vec<String>,
    #[serde(default)]
    rulings: Vec<Precedent>,
    #[serde(default)]
    later: Vec<Later>,
    #[serde(default)]
    redescribe: Vec<Redescribe>,
    #[serde(default)]
    summon: Vec<Summon>,
    /// Changes put beside the outcomes instead of in one, by mistake.
    #[serde(default)]
    state_changes: Vec<Value>,
}

/// Put changes the referee listed beside the outcomes into the outcome they
/// belong to, when there is only one.
fn fold_stray_changes(ruling: &mut Ruling) -> Result<(), String> {
    if ruling.state_changes.is_empty() {
        return Ok(());
    }
    match ruling.outcomes.as_mut_slice() {
        [only] => {
            only.state_changes.append(&mut ruling.state_changes);
            Ok(())
        }
        _ => Err(
            "state_changes go inside the outcome they belong to, not beside the outcomes".into(),
        ),
    }
}

/// Words saying something is gone.
const GONE: &[&str] = &[
    "dissolves",
    "dissolved",
    "vanishes",
    "vanished",
    "disappears",
    "disappeared",
    "is gone",
    "are gone",
    "was gone",
    "destroyed",
    "deleted",
    "derezzes",
    "derezzed",
    "evaporates",
    "ceases to exist",
    "winks out",
    "blinks out",
    "crumbles to dust",
    "burns away",
    "fades away",
    "fades out",
];

/// A thing here the outcome's text says is gone, though no change removes,
/// moves or touches it: the narration claims what the ruling doesn't do.
fn claimed_gone(
    state: &WorldState,
    actor: &EntityId,
    texts: &[&str],
    ops: &[StateOp],
) -> Option<String> {
    let loc = state.location_of(actor)?;
    let touched = |id: &EntityId| {
        ops.iter().any(|op| {
            serde_json::to_value(op)
                .map(|v| v.to_string().contains(&format!("\"{}\"", id.as_str())))
                .unwrap_or(false)
        })
    };
    let mut stack = vec![loc.clone()];
    let mut things = Vec::new();
    while let Some(c) = stack.pop() {
        for e in state.contents(&c) {
            if e.kind == EntityKind::Item {
                things.push(e);
            }
            if e.kind != EntityKind::Exit {
                stack.push(e.id.clone());
            }
        }
    }
    for text in texts {
        for sentence in text.split(['.', '!', ';']) {
            let s = sentence.to_lowercase();
            if !GONE.iter().any(|g| s.contains(g)) {
                continue;
            }
            for e in &things {
                let name = e.name.to_lowercase();
                let head = name.split_whitespace().last().unwrap_or("");
                if head.len() > 2 && s.contains(head) && !touched(&e.id) {
                    return Some(format!(
                        "the text says {} [{}] is gone, but no state change removes it. If it is gone, add a destroy (or move_to elsewhere); if it isn't, don't say it is.",
                        e.name, e.id
                    ));
                }
            }
        }
    }
    None
}

/// Someone an outcome calls into being.
#[derive(Debug, Deserialize)]
struct Summon {
    #[serde(default)]
    by: Option<String>,
    name: String,
    description: String,
    #[serde(default)]
    sheet: String,
    #[serde(default)]
    goals: String,
    #[serde(default)]
    serves: Option<String>,
    #[serde(default)]
    lasts_seconds: Option<i64>,
    #[serde(default)]
    bound_to_place: bool,
}

/// A place whose description should be rewritten after a ruling.
#[derive(Debug, Deserialize)]
struct Redescribe {
    #[serde(default, alias = "location")]
    entity: Option<String>,
    change: String,
    #[serde(default)]
    events: Option<usize>,
}

/// The prop on a place or thing that hears speech and may act on it: true,
/// or what it is and what it does ("obeys voice commands from the crew").
pub const LISTENS: &str = "listens";

/// Marks an attempt that is only words something listening heard.
const HEARD: &str = " (heard by ";

/// The addressee that means the world itself.
pub const WORLD: &str = "world";

/// What hears words `speaker` says, besides the people present, if anything
/// does: speech to the world itself, to a thing, or where a place, a thing
/// there or the whole world listens.
pub fn listeners(
    state: &WorldState,
    speaker: &EntityId,
    to: Option<&str>,
    volume: Volume,
    world: &str,
) -> Option<String> {
    let listens = |e: &tn_core::Entity| match e.props.get(LISTENS) {
        Some(Value::Bool(true)) => Some(format!("{} [{}]", e.name, e.id)),
        Some(Value::String(s)) if !s.trim().is_empty() => {
            Some(format!("{} [{}] ({})", e.name, e.id, s.trim()))
        }
        _ => None,
    };
    let loc = state.location_of(speaker)?;
    let addressed = to.map(str::trim).filter(|t| !t.is_empty());
    let mut heard = Vec::new();
    // Words to someone here are conversation: only what they're said to
    // hears them as a command.
    let to_person = addressed
        .and_then(|t| find(state, speaker, t))
        .and_then(|id| state.get(&id))
        .is_some_and(|e| e.kind == EntityKind::Character);
    if let Some(t) = addressed {
        let bare = t.trim_start_matches("the ").to_lowercase();
        if bare == WORLD || bare == "system" {
            heard.push(if world.is_empty() {
                "the world itself, addressed directly: decide whether anything in this world would hear and answer".to_owned()
            } else {
                world.to_owned()
            });
        } else if let Some(id) = find(state, speaker, t)
            && let Some(e) = state.get(&id)
            && e.kind != EntityKind::Character
        {
            heard.push(
                listens(e).unwrap_or_else(|| format!("{} [{}], spoken to directly", e.name, e.id)),
            );
        }
    }
    if volume != Volume::Whisper && !to_person {
        if !world.is_empty() && heard.is_empty() {
            heard.push(world.to_owned());
        }
        if let Some(l) = state.get(loc).and_then(listens) {
            heard.push(l);
        }
        let mut stack: Vec<&EntityId> = vec![loc];
        while let Some(c) = stack.pop() {
            for e in state.contents(c) {
                if e.kind != EntityKind::Character
                    && let Some(l) = listens(e)
                    && !heard.contains(&l)
                {
                    heard.push(l);
                }
                if e.kind != EntityKind::Exit {
                    stack.push(&e.id);
                }
            }
        }
    }
    (!heard.is_empty()).then(|| heard.join("; "))
}

/// The prop naming who summoned someone.
pub const SUMMONED_BY: &str = "summoned_by";

/// How many people `who` has summoned who are still here.
pub fn summoned_by(state: &WorldState, who: &EntityId) -> usize {
    state
        .entities
        .values()
        .filter(|e| {
            e.kind == EntityKind::Character && e.prop_str(SUMMONED_BY) == Some(who.as_str())
        })
        .count()
}

/// Something set to happen: where, after how long, what people there
/// perceive, the changes it makes, and the call that ruled it.
pub type LaterChange = (
    EntityId,
    WorldDuration,
    String,
    Vec<StateOp>,
    Option<LlmCallId>,
);

/// Something the world will do later because of this ruling.
#[derive(Debug, Deserialize)]
struct Later {
    #[serde(default = "default_secs")]
    after_seconds: i64,
    #[serde(default)]
    location: Option<String>,
    text: String,
    #[serde(default)]
    state_changes: Vec<Value>,
}

/// A ruling worth keeping, so later ones agree with it.
#[derive(Debug, Deserialize)]
struct Precedent {
    question: String,
    answer: String,
    #[serde(default)]
    sources: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RulingOutcome {
    actor: String,
    #[serde(default)]
    result: String,
    actor_text: String,
    #[serde(default)]
    public_text: String,
    #[serde(default)]
    hidden_truth: Option<String>,
    #[serde(default = "default_secs")]
    duration_seconds: i64,
    #[serde(default)]
    state_changes: Vec<Value>,
    /// Observer id to what they perceive instead; "" means they notice nothing.
    #[serde(default)]
    observers: BTreeMap<String, String>,
    /// Characters who learn the actor's name from this outcome.
    #[serde(default)]
    introduced_to: Vec<String>,
    /// A hidden actor stays hidden (the action was quiet and unseen).
    #[serde(default)]
    stays_hidden: bool,
    /// Temporary conditions this outcome puts on people, or lifts.
    #[serde(default)]
    conditions: Vec<ConditionChange>,
}

/// A condition put on someone (drunk, drugged, hypnotized, under a power),
/// or lifted.
#[derive(Debug, Deserialize)]
struct ConditionChange {
    #[serde(default)]
    who: Option<String>,
    name: String,
    #[serde(default)]
    effect: String,
    #[serde(default)]
    looks: Option<String>,
    #[serde(default)]
    lasts_seconds: Option<i64>,
    #[serde(default)]
    ends_when: Vec<crate::conditions::EndCheck>,
    #[serde(default)]
    ends_text: Option<String>,
    #[serde(default)]
    lift: bool,
}

fn default_secs() -> i64 {
    30
}

fn resolve_tool() -> ToolDef {
    ToolDef {
        name: "resolve".into(),
        description: "Record what actually happens for every attempted action.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "outcomes": {
                    "type": "array",
                    "description": "One entry per attempted action, in the order given.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "actor": {"type": "string", "description": "The acting character's id."},
                            "result": {"type": "string", "enum": ["success", "partial", "failure"]},
                            "actor_text": {"type": "string", "description": "What the actor experiences, second person, past or present tense, 1-3 sentences. On a failure or partial result, say what stopped them as they would notice it (\"the lid won't budge: it's locked\"), so they can try something else."},
                            "public_text": {"type": "string", "description": "What onlookers present see, third person, using the actor's name. Empty if nobody would notice."},
                            "hidden_truth": {"type": "string", "description": "Anything true that nobody present perceives. Optional."},
                            "duration_seconds": {"type": "integer", "description": "How long the action takes in the world."},
                            "state_changes": {
                                "type": "array",
                                "description": "Changes to world state this outcome causes. Use only ids that exist. Ops: {\"op\":\"move_to\",\"entity\":id,\"container\":id} | {\"op\":\"set_prop\",\"entity\":id,\"key\":k,\"value\":v} (value null removes) | {\"op\":\"create\",\"id\":new_id,\"kind\":\"item\",\"name\":n,\"container\":id,\"props\":{\"description\":d}} | {\"op\":\"destroy\",\"entity\":id} | {\"op\":\"rename\",\"entity\":id,\"name\":n} | {\"op\":\"open_way\",\"name\":n,\"to\":existing_place_id,\"back_name\":n,\"direction\":d,\"description\":d} (a new way out of this place into one that exists, with a way back unless \"one_way\":true) | {\"op\":\"open_way\",\"name\":n,\"hint\":what_lies_beyond,\"description\":d} (a way to somewhere new, made when someone first goes through). open_way also takes from (default here), hidden, travel_secs, through.",
                                "items": {"type": "object"}
                            },
                            "observers": {"type": "object", "description": "Optional per-observer text, keyed by character id, overriding public_text. Empty string means that observer notices nothing.", "additionalProperties": {"type": "string"}},
                            "conditions": {"type": "array", "description": "Temporary conditions this outcome puts on people (drunk, drugged, poisoned, hypnotized, mastered, under a spell or a power), or lifts. They see the effect every turn, others see the looks, and the world ends it when its time is up or an ends_when check holds. Optional.", "items": {"type": "object", "properties": {
                                "who": {"type": "string", "description": "Id of who it affects; default the actor."},
                                "name": {"type": "string", "description": "A word or two: \"drunk\", \"under Regent's control\"."},
                                "effect": {"type": "string", "description": "What it does to them, for them and later rulings: \"clumsy, loud, poor judgement\"."},
                                "looks": {"type": "string", "description": "How it shows to others at a glance, if it does: \"swaying, flushed\". Omit if it doesn't show."},
                                "lasts_seconds": {"type": "integer", "description": "How long until it wears off; omit if only an ends_when check or a later ruling ends it."},
                                "ends_when": {"type": "array", "description": "Any of these ends it: {\"apart_from\": id} (no longer in one place with them), {\"entity\": id, \"not_within\": id} (e.g. an amulet no longer on them), {\"entity\": id, \"within\": id}, {\"at\": place id}. entity defaults to the affected person.", "items": {"type": "object"}},
                                "ends_text": {"type": "string", "description": "What they notice when it ends. Optional."},
                                "lift": {"type": "boolean", "description": "true to end this condition now instead (sobering up, a cure, a broken spell)."}
                            }, "required": ["name"]}},
                            "introduced_to": {"type": "array", "items": {"type": "string"}, "description": "Ids of characters who learn the actor's name from this outcome (shown a name tag, told by someone, recognized from a portrait). Optional; hearing someone say a name is handled automatically."},
                            "stays_hidden": {"type": "boolean", "description": "Only for an actor who is hidden: true if they stay hidden because the action was quiet and unseen. Otherwise acting ends their hiding."}
                        },
                        "required": ["actor", "result", "actor_text", "public_text", "duration_seconds"]
                    }
                },
                "later": {"type": "array", "description": "Things the world itself will do later because of these outcomes (a guard due back, a fuse burning down, a pot boiling over). Each is told, when it comes, to whoever is at the place then. Optional.", "items": {"type": "object", "properties": {
                    "after_seconds": {"type": "integer", "description": "How long from now."},
                    "location": {"type": "string", "description": "The place's id; default where these attempts happen."},
                    "text": {"type": "string", "description": "What happens, as people there would perceive it, third person."},
                    "state_changes": {"type": "array", "items": {"type": "object"}, "description": "Changes to the world that happen then, in the same form as an outcome's state_changes (a door locking itself: set_prop locked=true). Optional."}
                }, "required": ["after_seconds", "text"]}},
                "redescribe": {"type": "array", "description": "Places, things or people whose description no longer fits after these outcomes, to be rewritten by the worldbuilder from the old description and recent events: a place burned or flooded, a sword bent and blackened, someone scarred, soaked or transformed. For a small detail, set_prop description yourself instead. Optional.", "items": {"type": "object", "properties": {
                    "entity": {"type": "string", "description": "The id of the place, item or character; default the place where these attempts happen."},
                    "change": {"type": "string", "description": "What changed and how it looks now, briefly."},
                    "events": {"type": "integer", "description": "How many recent events at the place the worldbuilder should read, counting these outcomes. Default 5."}
                }, "required": ["change"]}},
                "summon": {"type": "array", "description": "People an outcome calls into being, only when the world allows summoning and the actor's power, technology or authority really can (a summoning spell, a holodeck program, a cloning vat). Each becomes a real character here with a mind of their own. Optional.", "items": {"type": "object", "properties": {
                    "by": {"type": "string", "description": "The summoner's id; default the first actor."},
                    "name": {"type": "string", "description": "Their name, e.g. \"a hologram of Sherlock Holmes\" or \"Vashti, a fire spirit\"."},
                    "description": {"type": "string", "description": "What others see, starting with a short look."},
                    "sheet": {"type": "string", "description": "Who they are and what they can and can't do, in the second person, for their own mind."},
                    "goals": {"type": "string", "description": "What they want, in the second person."},
                    "serves": {"type": "string", "description": "The id of whom they obey (usually the summoner), or omit for a free agent."},
                    "lasts_seconds": {"type": "integer", "description": "How long until they vanish; omit if they stay."},
                    "bound_to_place": {"type": "boolean", "description": "true if they vanish on leaving this place (a hologram leaving the holodeck)."}
                }, "required": ["name", "description"]}},
                "facts": {"type": "array", "items": {"type": "string"}, "description": "New, lasting facts about the world you established while ruling (names, histories, details). Optional."},
                "rulings": {"type": "array", "description": "Non-obvious rulings later ones should agree with: how a power works, what something costs, what a skill allows. Optional.", "items": {"type": "object", "properties": {
                    "question": {"type": "string", "description": "The general question, e.g. \"Can a Coinshot push on metal inside a person's body?\""},
                    "answer": {"type": "string", "description": "The ruling and the reason."},
                    "sources": {"type": "array", "items": {"type": "string"}, "description": "Rules passages or precedents it rests on. Optional."}
                }, "required": ["question", "answer"]}}
            },
            "required": ["outcomes"]
        }),
    }
}

fn roll_tool() -> ToolDef {
    ToolDef {
        name: "roll".into(),
        description: "Roll dice. Decide the difficulty before rolling, then honour the result."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "expr": {"type": "string", "description": "Dice expression: NdM terms (keep highest/lowest with khK/klK) and numbers joined by + and -, e.g. \"d20+3\", \"2d6+1\", \"2d20kh1+5\"."},
                "reason": {"type": "string", "description": "What the roll decides and what it needs, e.g. \"Ivy picks the lock, DC 15\"."}
            },
            "required": ["expr", "reason"]
        }),
    }
}

fn inspect_tool() -> ToolDef {
    ToolDef {
        name: "inspect".into(),
        description: "Look up anything or anyone anywhere in the world as it stands now: where it is, its properties \
                      and what it holds. Use it to check facts outside this place before ruling."
            .into(),
        input_schema: json!({"type": "object", "properties": {"entity": {"type": "string", "description": "An id, or a name."}}, "required": ["entity"]}),
    }
}

/// The referee's view of one entity anywhere: where it is, its props and
/// what it holds.
pub fn inspect(state: &WorldState, wanted: &str) -> Result<String, String> {
    let w = wanted.trim().trim_matches(|c| c == '[' || c == ']');
    let e = state.get(&w.into()).or_else(|| {
        let lw = crate::describe::normalize(w);
        state
            .entities
            .values()
            .find(|e| crate::describe::normalize(&e.name) == lw)
    });
    let Some(e) = e else {
        return Err(format!("Nothing called {wanted:?} exists."));
    };
    let mut chain = Vec::new();
    let mut at = e.container.clone();
    while let Some(c) = at {
        let Some(ce) = state.get(&c) else { break };
        chain.push(format!("{} [{}]", ce.name, ce.id));
        at = ce.container.clone();
        if chain.len() > 8 {
            break;
        }
    }
    let mut props = e.props.clone();
    props.remove("sheet");
    let mut out = format!(
        "{} [{}] ({:?}){}\n{}",
        e.name,
        e.id,
        e.kind,
        if chain.is_empty() {
            String::new()
        } else {
            format!(" in {}", chain.join(", in "))
        },
        serde_json::to_string(&props).unwrap_or_default()
    );
    if let Some(t) = &e.target {
        out.push_str(&format!("\nLeads to: {t:?}"));
    }
    let inside: Vec<String> = state
        .contents(&e.id)
        .map(|c| format!("{} [{}] ({:?})", c.name, c.id, c.kind))
        .collect();
    if !inside.is_empty() {
        out.push_str(&format!("\nHolds: {}", inside.join(", ")));
    }
    Ok(out)
}

fn review_tool() -> ToolDef {
    ToolDef {
        name: "request_review".into(),
        description: "Hand this ruling to a more careful referee, instead of resolving it yourself. Only for rulings the world marks for review.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"reason": {"type": "string", "description": "Which attempt, and why it needs review."}},
            "required": ["reason"]
        }),
    }
}

fn wiki_tools() -> [ToolDef; 2] {
    [
        ToolDef {
            name: "wiki_search".into(),
            description: "Search a reference wiki. Returns page titles with snippets.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"wiki": {"type": "string", "description": "The wiki's id."}, "query": {"type": "string"}},
                "required": ["wiki", "query"]
            }),
        },
        ToolDef {
            name: "wiki_page".into(),
            description: "Read a page of a reference wiki, by its title.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"wiki": {"type": "string", "description": "The wiki's id."}, "title": {"type": "string"}},
                "required": ["wiki", "title"]
            }),
        },
    ]
}

fn search_tool(name: &str, what: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: format!("Search {what}. Returns the most relevant passages."),
        input_schema: json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        }),
    }
}

/// Extract the ruling from a tool call, or from JSON in the text as a fallback for
/// models with weak tool use.
fn parse_ruling(resp: &tn_llm::CompletionResponse) -> Result<Ruling, String> {
    if let Some((_, _, input)) = resp.tool_uses().find(|(_, n, _)| *n == "resolve") {
        return serde_json::from_value(unstring(input.clone()))
            .map_err(|e| format!("resolve arguments: {e}"));
    }
    let text = resp.text();
    let (Some(a), Some(b)) = (text.find('{'), text.rfind('}')) else {
        return Err("no resolve tool call".into());
    };
    serde_json::from_str(&text[a..=b])
        .map_err(|e| format!("no resolve tool call, and the text is not a ruling: {e}"))
}

/// Some models send nested arrays or objects as JSON-encoded strings. Decode any
/// string that parses as an array or object, recursively.
pub(crate) fn unstring(v: Value) -> Value {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if ((t.starts_with('[') && t.ends_with(']'))
                || (t.starts_with('{') && t.ends_with('}')))
                && let Ok(inner) = serde_json::from_str::<Value>(t)
            {
                return unstring(inner);
            }
            Value::String(s)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(unstring).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, unstring(v))).collect()),
        other => other,
    }
}

/// Models sometimes name things ("The Crooked Lantern") where an id belongs.
/// Replace a reference field's value with the id of the one entity that has that
/// name, when it is not already an id.
fn names_to_ids(mut v: Value, state: &WorldState) -> Value {
    const REFS: &[&str] = &[
        "entity",
        "container",
        "item",
        "character",
        "exit",
        "from",
        "to",
    ];
    if let Value::Object(o) = &mut v {
        for key in REFS {
            let Some(Value::String(r)) = o.get(*key) else {
                continue;
            };
            if state.get(&EntityId::from(r.as_str())).is_some() {
                continue;
            }
            let norm = |s: &str| {
                let s = s.trim().trim_matches(['[', ']']).to_lowercase();
                ["the ", "a ", "an "]
                    .iter()
                    .find_map(|a| s.strip_prefix(a).map(str::to_owned))
                    .unwrap_or(s)
            };
            let want = norm(r);
            let hits: Vec<&EntityId> = state
                .entities
                .values()
                .filter(|e| norm(&e.name) == want)
                .map(|e| &e.id)
                .collect();
            if let [one] = hits.as_slice() {
                o.insert((*key).to_owned(), Value::String(one.as_str().to_owned()));
            }
        }
    }
    v
}

/// A fresh id for something new called `src`: a slug of it, numbered if taken.
fn fresh_id(
    src: &str,
    state: &WorldState,
    taken: &mut std::collections::BTreeSet<String>,
) -> String {
    let slug: String = src
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let slug = slug.trim_matches('_').to_owned();
    let slug = ["a_", "an_", "the_"]
        .iter()
        .find_map(|a| slug.strip_prefix(a).map(str::to_owned))
        .unwrap_or(slug);
    let base = if slug.is_empty() {
        "thing".into()
    } else {
        slug
    };
    let mut id = base.clone();
    let mut n = 2;
    while state.get(&EntityId::from(id.as_str())).is_some() || taken.contains(&id) {
        id = format!("{base}_{n}");
        n += 1;
    }
    taken.insert(id.clone());
    id
}

/// Check and tidy the referee's changes: enforce the world's policy on new
/// things, give each new thing a fresh id (renaming later references to it),
/// and turn each `open_way` into the exits it makes. `here` is where the
/// attempt happens.
fn sanitize_creates(
    changes: &[Value],
    state: &WorldState,
    policy: Improvise,
    here: Option<&EntityId>,
) -> Result<Vec<Value>, String> {
    const REFS: &[&str] = &[
        "entity",
        "container",
        "item",
        "character",
        "exit",
        "from",
        "to",
    ];
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut taken: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for v in changes {
        let mut v = v.clone();
        if let Value::Object(o) = &mut v {
            for key in REFS {
                if let Some(Value::String(r)) = o.get(*key)
                    && let Some(new) = renames.get(r)
                {
                    o.insert((*key).to_owned(), Value::String(new.clone()));
                }
            }
            match o.get("op").and_then(Value::as_str) {
                Some("open_way") => {
                    let o = names_to_ids(Value::Object(o.clone()), state);
                    let asked = o.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                    let made = open_way(&o, state, policy, here, &mut taken)?;
                    if let Some(id) = made.first().and_then(|c| c["id"].as_str())
                        && !asked.trim().is_empty()
                        && asked != id
                    {
                        renames.insert(asked, id.to_owned());
                    }
                    out.extend(made);
                    continue;
                }
                Some("create") => {}
                _ => {
                    out.push(v);
                    continue;
                }
            }
            if policy == Improvise::Strict {
                return Err("this world allows no new objects; rule that it isn't there".into());
            }
            let kind = o.get("kind").and_then(Value::as_str).unwrap_or("item");
            if kind == "exit" {
                return Err("make a new way out with open_way, not create".into());
            }
            if kind != "item" {
                return Err(format!("only items may be created, not {kind}"));
            }
            let name = o
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if name.is_empty() {
                return Err("a created item needs a name".into());
            }
            let asked = o.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let src = if asked.trim().is_empty() {
                name.clone()
            } else {
                asked.clone()
            };
            let id = fresh_id(&src, state, &mut taken);
            if asked != id {
                renames.insert(asked, id.clone());
            }
            o.insert("id".into(), Value::String(id));
            o.insert("kind".into(), Value::String("item".into()));
            let props = o.entry("props").or_insert_with(|| json!({}));
            if !props.is_object() {
                *props = json!({});
            }
            props["improvised"] = Value::Bool(true);
        }
        out.push(v);
    }
    Ok(out)
}

/// The create and link ops for a new way out: from a place to another place
/// that exists (with a way back unless it is one way), or to somewhere new
/// that the worldbuilder makes when someone first goes through.
fn open_way(
    o: &Value,
    state: &WorldState,
    policy: Improvise,
    here: Option<&EntityId>,
    taken: &mut std::collections::BTreeSet<String>,
) -> Result<Vec<Value>, String> {
    let text = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let place = |r: &str, what: &str| -> Result<EntityId, String> {
        match state.get(&EntityId::from(r)) {
            Some(e) if e.kind == EntityKind::Location => Ok(e.id.clone()),
            _ => Err(format!("open_way {what}: {r} is not a place")),
        }
    };
    let from = match text("from") {
        Some(f) => place(f, "from")?,
        None => here
            .cloned()
            .ok_or("open_way needs from: the place the new way leads out of")?,
    };
    let name = text("name").ok_or("open_way needs a name, e.g. \"a ragged hole in the wall\"")?;
    let to = text("to").map(|t| place(t, "to")).transpose()?;
    let hint = text("hint");
    if to.is_none() && hint.is_none() {
        return Err(
            "open_way needs to (an existing place's id) or hint (what lies beyond, for a new place)"
                .into(),
        );
    }
    if to.is_none() && policy == Improvise::Strict {
        return Err(
            "this world allows no new places; a way out can only lead somewhere that exists".into(),
        );
    }
    if to.as_ref() == Some(&from) {
        return Err("open_way to: a way out can't lead back into the same place".into());
    }
    let travel = o
        .get("travel_secs")
        .and_then(Value::as_i64)
        .unwrap_or(if to.is_some() { 10 } else { 60 })
        .clamp(1, 6 * 3600);
    let hidden = o.get("hidden").and_then(Value::as_bool).unwrap_or(false);
    let through = text("through");
    let mut out = Vec::new();
    let mut way = |out: &mut Vec<Value>,
                   id_src: &str,
                   name: &str,
                   from: &EntityId,
                   target: Value,
                   direction: Option<&str>,
                   description: Option<&str>| {
        let id = fresh_id(id_src, state, taken);
        let mut props = json!({"travel_secs": travel, "improvised": true});
        if let Some(d) = direction {
            props["direction"] = json!(d);
        }
        if let Some(d) = description {
            props["description"] = json!(d);
        }
        if let Some(t) = through {
            props["through"] = json!(t);
        }
        if hidden {
            props["hidden"] = json!(true);
            props["revealed_to"] = json!([]);
        }
        out.push(json!({"op": "create", "id": id, "kind": "exit", "name": name, "container": null, "props": props}));
        out.push(json!({"op": "link", "exit": id, "from": from, "to": target}));
    };
    let src = text("id").unwrap_or(name);
    match &to {
        Some(to) => {
            way(
                &mut out,
                src,
                name,
                &from,
                json!({"kind": "location", "id": to}),
                text("direction"),
                text("description"),
            );
            if !o.get("one_way").and_then(Value::as_bool).unwrap_or(false) {
                let from_name = state.get(&from).map(|f| f.name.clone()).unwrap_or_default();
                let back_name = text("back_name")
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("the way through to {from_name}"));
                let back_dir = text("back_direction")
                    .map(str::to_owned)
                    .or_else(|| crate::worldbuild::opposite(text("direction")));
                way(
                    &mut out,
                    &format!("{src}_back"),
                    &back_name,
                    to,
                    json!({"kind": "location", "id": from}),
                    back_dir.as_deref(),
                    text("back_description").or(text("description")),
                );
            }
        }
        None => way(
            &mut out,
            src,
            name,
            &from,
            json!({"kind": "stub", "hint": hint.unwrap_or_default()}),
            text("direction"),
            text("description"),
        ),
    }
    Ok(out)
}

/// Where a ruling stands with the review step.
#[derive(Clone, Copy)]
enum Review<'a> {
    Off,
    /// The referee may escalate.
    Offer,
    /// The review model is ruling, for this reason.
    Reviewing(&'a str),
}

pub struct Resolver {
    improvise: Improvise,
    gateway: Arc<Gateway>,
    rules: String,
    tone: String,
    ctx: CallContext,
    dice: DicePolicy,
    ruleset: Ruleset,
    /// Passages from the world's rulebook, searched by relevance.
    rule_chunks: Vec<String>,
    /// Where embeddings for rules and precedents are cached.
    cache: Option<Arc<dyn EmbeddingCache + Send + Sync>>,
    /// Reference wikis the referee may consult.
    wikis: Option<Arc<crate::wiki::Wikis>>,
    /// Which rulings go to the review model (from the world file).
    review: Option<String>,
    /// How many summoned people one character may have at once.
    summons: u32,
    /// What hears speech everywhere, if anything.
    listens: String,
}

/// Rules passages shown with every ruling, before any search.
const RULES_SHOWN: usize = 4;
/// Past rulings shown with every ruling.
const PRECEDENTS_SHOWN: usize = 5;
/// Model calls allowed for one ruling, counting searches and rolls.
const MAX_STEPS: usize = 8;

/// A compact dump of everything at a location, including hidden things, for the
/// referee only.
fn truth_at(state: &WorldState, loc: &EntityId) -> String {
    fn walk(state: &WorldState, id: &EntityId, depth: usize, out: &mut String) {
        for e in state.contents(id) {
            let mut props = e.props.clone();
            props.remove("sheet");
            props.remove("goals");
            out.push_str(&format!(
                "{}- {} [{}] ({:?}) {}\n",
                "  ".repeat(depth),
                e.name,
                e.id,
                e.kind,
                serde_json::to_string(&props).unwrap_or_default()
            ));
            walk(state, &e.id, depth + 1, out);
        }
    }
    let mut out = String::new();
    if let Some(l) = state.get(loc) {
        out.push_str(&format!(
            "{} [{}]: {}\nContents:\n",
            l.name,
            l.id,
            description(l)
        ));
    }
    let light = match crate::light::light_at(state, loc) {
        crate::light::Light::Bright => "bright",
        crate::light::Light::Dim => "dim",
        crate::light::Light::Dark => "dark (nobody sees anyone without a light or darkvision)",
    };
    let sky = crate::light::sky_line(state, loc);
    out.insert_str(
        out.rfind("Contents:").unwrap_or(out.len()),
        &format!("Light: {light}. {sky}\n"),
    );
    walk(state, loc, 0, &mut out);
    let concealed = visibility::summary_at(state, loc);
    if !concealed.is_empty() {
        out.push_str("Hidden from view:\n");
        for c in concealed {
            out.push_str(&format!("- {c}\n"));
        }
    }
    let people: Vec<&tn_core::Entity> = crate::describe::characters_at(state, loc);
    let feel = crate::relations::among(state, &people);
    if !feel.is_empty() {
        out.push_str("How the people here feel about each other (their own view; weigh it when one tries to persuade, bargain with, deceive or rely on another):\n");
        for f in feel {
            out.push_str(&format!("- {f}\n"));
        }
    }
    let watchers = perceive::watchers(state, loc);
    if !watchers.is_empty() {
        out.push_str("Watching or listening in from elsewhere (they perceive this place's public_text as far as their way allows; give them observers text keyed by id to say otherwise):\n");
        for (w, exit, t) in watchers {
            let lets = match (t.sight, t.sound) {
                (true, Some(_)) => "sight and sound",
                (true, None) => "sight only",
                (false, Some(tn_core::Fidelity::Muffled)) => "muffled sound",
                (false, _) => "sound",
            };
            out.push_str(&format!(
                "- {} [{}] at {} [{}] ({lets})\n",
                w.name, w.id, exit.name, exit.id
            ));
        }
    }
    out
}

impl Resolver {
    pub fn new(gateway: Arc<Gateway>, rules: String, tone: String, ctx: CallContext) -> Self {
        Self {
            gateway,
            rules,
            tone,
            improvise: Improvise::default(),
            ctx: CallContext {
                role: "resolver".into(),
                ..ctx
            },
            dice: DicePolicy::default(),
            ruleset: Ruleset::default(),
            rule_chunks: Vec::new(),
            cache: None,
            wikis: None,
            review: None,
            summons: 0,
            listens: String::new(),
        }
    }

    /// Let the referee consult these wikis.
    pub fn with_wikis(mut self, wikis: Arc<crate::wiki::Wikis>) -> Self {
        self.wikis = Some(wikis).filter(|w| !w.is_empty());
        self
    }

    /// Whether rulings can be escalated: the world says which, and a `review`
    /// model is configured.
    fn can_review(&self) -> bool {
        self.review.as_deref().is_some_and(|r| !r.trim().is_empty())
            && self.gateway.profile_for_role("review").is_some()
    }

    /// Set the mechanics: dice policy, ruleset and rulebook (from the world file).
    pub fn with_mechanics(mut self, wf: &tn_world::WorldFile) -> Self {
        self.dice = wf.world.dice;
        self.ruleset = wf.world.ruleset;
        self.rule_chunks = tn_world::rule_chunks(&wf.rulebook, 1200);
        self.review = wf.world.review.clone();
        self.summons = wf.world.summons;
        self.listens = wf.world.listens.trim().to_owned();
        self
    }

    /// Cache embeddings for rules and precedent search here.
    pub fn with_cache(mut self, cache: Arc<dyn EmbeddingCache + Send + Sync>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// The `k` of `texts` most relevant to `query`.
    async fn search(
        &self,
        query: &str,
        texts: &[String],
        k: usize,
    ) -> Result<Vec<String>, SimError> {
        let profile = self.gateway.profile_for_role("embedding");
        let none = crate::memory::NoCache;
        let cache: &dyn EmbeddingCache = match &self.cache {
            Some(c) => c.as_ref(),
            None => &none,
        };
        Ok(
            crate::memory::rank(&self.gateway, profile, cache, query, texts, k)
                .await?
                .into_iter()
                .map(|i| texts[i].clone())
                .collect(),
        )
    }

    /// When a way out is named so it can't be found ("the stairs" for "the
    /// stone stairs", a garbled listing line), ask the model which of the ways
    /// out here was obviously meant. None if the name already works, there
    /// are no ways out, or none is clearly meant.
    async fn meant_exit(
        &self,
        state: &WorldState,
        actor: &EntityId,
        wanted: &str,
    ) -> Result<Option<EntityId>, SimError> {
        let Some(loc) = location_of(state, actor) else {
            return Ok(None);
        };
        let exits = crate::describe::visible_exits(state, &loc.id, actor);
        let found = find(state, actor, wanted);
        if exits.is_empty()
            || found
                .as_ref()
                .is_some_and(|f| exits.iter().any(|e| &e.id == f))
        {
            return Ok(None);
        }
        let listed: Vec<String> = exits
            .iter()
            .map(|e| format!("- {}", crate::describe::exit_label(state, e)))
            .collect();
        let ids: Vec<&str> = exits.iter().map(|e| e.id.as_str()).collect();
        let req = CompletionRequest::new()
            .system(
                "A character in a story tried to leave by a way out whose name didn't match anything exactly.                  Decide which of the ways out they obviously meant: a shortened or reworded name, a copied listing                  line, a direction, or the place it leads to. If none is clearly meant, or several could be, answer none.",
            )
            .user(format!(
                "{} tried to leave by: \"{wanted}\"\n\nThe ways out of {}:\n{}\n\nCall pick_exit once.",
                name_of(state, actor),
                loc.name,
                listed.join("\n")
            ))
            .tool(ToolDef {
                name: "pick_exit".into(),
                description: "The way out they meant, or none.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"exit": {"type": "string", "enum": ids.iter().copied().chain(["none"]).collect::<Vec<_>>()}},
                    "required": ["exit"]
                }),
            })
            .max_tokens(300);
        let out = self.gateway.complete(&self.ctx, &req).await?;
        let picked = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "pick_exit")
            .and_then(|(_, _, i)| i.get("exit").and_then(Value::as_str).map(str::to_owned));
        Ok(picked
            .and_then(|p| exits.iter().find(|e| e.id.as_str() == p.trim()))
            .map(|e| {
                tracing::info!(%wanted, exit = %e.id, "matched a misnamed way out");
                e.id.clone()
            }))
    }

    /// Set how freely the referee may add objects (from the world file).
    pub fn with_improvise(mut self, improvise: Improvise) -> Self {
        self.improvise = improvise;
        self
    }

    /// Resolve every intent submitted at one location in one beat.
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve(
        &self,
        state: &WorldState,
        loc: &EntityId,
        now: WorldTime,
        intents: &[Submitted],
        recent: &[String],
        lore: &[String],
        precedents: &[String],
    ) -> Result<Resolution, SimError> {
        let mut work = state.clone();
        let mut res = Resolution::default();
        let mut pending = Vec::new();
        for s in intents {
            let mut s = s.clone();
            if let Intent::Move { exit } = &s.intent
                && let Some(meant) = self.meant_exit(&work, &s.actor, exit.as_str()).await?
            {
                s.intent = Intent::Move { exit: meant };
            }
            let s = &s;
            // Words something listening hears also go to the referee, who
            // rules on how (or whether) it answers.
            let heard = match &s.intent {
                Intent::Say { text, to, volume } => {
                    listeners(&work, &s.actor, to.as_ref().map(EntityId::as_str), *volume, &self.listens)
                        .map(|who| Submitted {
                            actor: s.actor.clone(),
                            intent: Intent::Act {
                                description: format!(
                                    "say{}: \"{text}\"{HEARD}{who}. Rule only how they respond, if at all; the words themselves were already heard. If nothing responds, leave actor_text and public_text empty.)",
                                    to.as_ref()
                                        .map(|t| format!(" to {t}"))
                                        .unwrap_or_default()
                                ),
                            },
                        })
                }
                _ => None,
            };
            match fast_path_with(&mut work, &s.actor, &s.intent, self.improvise) {
                Fast::Done(effects, d) => {
                    res.effects.extend(effects);
                    res.durations.insert(s.actor.clone(), d);
                    pending.extend(heard);
                }
                Fast::NeedsRuling => pending.push(s.clone()),
            }
        }
        if !pending.is_empty() {
            let rolled = res.rolls.len();
            let before = work.clone();
            if let Some(reason) = self
                .rule(
                    &mut work, loc, now, &pending, recent, lore, precedents, &mut res, None,
                )
                .await?
            {
                // Start over with the review model; the first referee's rolls
                // don't count.
                res.rolls.truncate(rolled);
                work = before;
                self.rule(
                    &mut work,
                    loc,
                    now,
                    &pending,
                    recent,
                    lore,
                    precedents,
                    &mut res,
                    Some(&reason),
                )
                .await?;
            }
        }
        Ok(res)
    }

    /// The referee's instructions on dice, the ruleset, rules and precedents.
    fn mechanics(&self, has_rules: bool, has_precedents: bool, review: Review) -> String {
        let mut out = format!("- Mechanics: {}\n", self.ruleset.summary());
        out.push_str(match self.dice {
            DicePolicy::Never => "- Don't use dice: rule every attempt narratively.\n",
            DicePolicy::Discretion => {
                "- Dice: when an attempt's outcome is genuinely uncertain and failure would be interesting, call roll before resolving it. Choose the difficulty before rolling and honour the result, good or bad. Don't roll for trivial, impossible or uncontested things.\n"
            }
            DicePolicy::Contested => {
                "- Dice: call roll for every attempt that someone opposes or whose outcome is uncertain, before resolving it. Choose the difficulty before rolling and honour the result, good or bad.\n"
            }
        });
        if has_rules {
            out.push_str("- Rules: the passages shown are the most relevant to these attempts; search_rules finds more. Follow them over your own assumptions.\n");
        }
        if has_precedents {
            out.push_str(
                "- Precedents: stay consistent with past rulings; search_precedents finds more.\n",
            );
        }
        if let Some(w) = &self.wikis {
            out.push_str(&format!(
                "- Reference wikis: {}. wiki_search finds pages and wiki_page reads one. Use them to get established canon right (how a power or system works), and cite the page in a ruling's sources.\n",
                w.listing()
            ));
        }
        match review {
            Review::Offer => out.push_str(&format!(
                "- Review: if an attempt matches this, call request_review with the reason instead of resolving: {}\n",
                self.review.as_deref().unwrap_or("").trim()
            )),
            Review::Reviewing(reason) => out.push_str(&format!(
                "- This ruling was escalated to you for careful review: {reason}. Take the time to research before ruling, and record what you settle in rulings.\n"
            )),
            Review::Off => {}
        }
        out.push_str("- When you settle a general question a later ruling should agree with (how a power works, what something costs), add it to rulings.");
        out
    }

    /// How an attempt reads in the log, or (for the referee) with guidance.
    fn describe_intent(state: &WorldState, s: &Submitted, for_referee: bool) -> String {
        let who = format!("{} [{}]", name_of(state, &s.actor), s.actor);
        match &s.intent {
            Intent::Act { description } => format!("{who} tries to: {description}"),
            Intent::Use {
                item,
                target,
                description,
            } => format!(
                "{who} uses {item}{}{}",
                target
                    .as_ref()
                    .map(|t| format!(" on {t}"))
                    .unwrap_or_default(),
                description
                    .as_ref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            ),
            Intent::Look { at: Some(at) } if for_referee => format!(
                "{who} looks closely at \"{at}\" (not a listed thing: describe what they see, from the place's description; change nothing)"
            ),
            Intent::Look { at: Some(at) } => format!("{who} looks closely at {at}"),
            Intent::Take { item } if for_referee => format!(
                "{who} tries to pick up \"{item}\" (not a listed thing: if it would plausibly be here, create it in their hands; otherwise it isn't here)"
            ),
            Intent::Take { item } => format!("{who} tries to pick up {item}"),
            Intent::Approach { to } if for_referee => format!(
                "{who} tries to move within the place to \"{to}\" (not a listed spot: if it is really here, set_prop spot on them to it, phrased like \"by the window\", and add it to the place's spots list; otherwise it isn't here)"
            ),
            Intent::Approach { to } => format!("{who} moves over to {to}"),
            other => format!("{who}: {other:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn rule(
        &self,
        work: &mut WorldState,
        loc: &EntityId,
        now: WorldTime,
        pending: &[Submitted],
        recent: &[String],
        lore: &[String],
        precedents: &[String],
        res: &mut Resolution,
        reviewing: Option<&str>,
    ) -> Result<Option<String>, SimError> {
        let review = match reviewing {
            Some(r) => Review::Reviewing(r),
            None if self.can_review() => Review::Offer,
            None => Review::Off,
        };
        let mut actors = String::new();
        for s in pending {
            if let Some(c) = work.get(&s.actor) {
                let carried: Vec<String> = work
                    .contents(&s.actor)
                    .map(|i| format!("{} [{}]", i.name, i.id))
                    .collect();
                let known: Vec<String> = work
                    .entities
                    .values()
                    .filter(|o| {
                        o.kind == EntityKind::Character
                            && o.id != c.id
                            && recognize::knows(work, &c.id, &o.id)
                    })
                    .map(|o| o.name.clone())
                    .collect();
                let rules: Vec<String> = c
                    .props
                    .get(crate::choices::RULES)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(|r| format!("\n    - {r}"))
                            .collect()
                    })
                    .unwrap_or_default();
                actors.push_str(&format!(
                    "{} [{}]\n  Looks: {}\n  Knows by name: {}\n  Sheet: {}{}\n  Carrying: {}\n",
                    c.name,
                    c.id,
                    description(c),
                    if known.is_empty() {
                        "nobody here".into()
                    } else {
                        known.join(", ")
                    },
                    c.prop_str("sheet").unwrap_or("").trim(),
                    if rules.is_empty() {
                        String::new()
                    } else {
                        format!("\n  Rules for their abilities:{}", rules.concat())
                    },
                    if carried.is_empty() {
                        "nothing".into()
                    } else {
                        carried.join(", ")
                    }
                ));
            }
        }
        let attempts: Vec<String> = pending
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{}. {}", i + 1, Self::describe_intent(work, s, true)))
            .collect();
        let system = format!(
            "You are the referee of a shared story world. Characters say what they attempt; you decide what actually happens.\n\n\
             World rules:\n{}\n\nTone:\n{}\n\n\
             How to rule:\n\
             - Judge each attempt by the character's sheet, what they carry, and the situation. A character succeeds only if they plausibly could; asserting success is not enough.\n\
             - Failure and partial success are normal. Prefer outcomes that keep the story moving (\"yes, but\" or \"no, and\").\n\
             - Attempts listed together happen at the same moment; rule them together.\n\
             - {improvise}\n\
             - {summon}\n\
             - Change the world only through state_changes, inside the outcome they belong to, using ids that exist. Narration alone changes nothing: whatever your text says is created, destroyed, moved, renamed or changed needs its state change, or it didn't happen. Opening a container: set_prop closed=false. Unlocking: set_prop locked=false. Revealing something hidden: set_prop hidden=null. Someone finds a hidden way out that others haven't: add their id to its revealed_to list instead. Someone watching or listening at a way out (peeking through a curtain, an ear to a door, an eye to a keyhole): set_prop watching=<the exit's id> on them, and from then on they perceive the far side as far as the way allows; null ends it (moving away ends it by itself). What a way lets through is its through prop: \"open\" (sight and sound), \"sound\", \"muffled\" or \"none\"; change it when a door opens, a curtain is drawn back, a hole is knocked through. Picking something up: move_to the character. Drink, drugs, poison, hypnosis, spells and powers that change how someone acts for a while: add them to the outcome's conditions (with how long, or what ends them), not a prop; lift them there too. Someone dies: set_prop dead=true on them (only for death, not for being hurt or knocked out). Something that from now on hears and may act on spoken words (a voice lock set, a spirit bound to a place, a computer found to answer): set_prop listens on it, to true or a few words on what it does.\n\
             - Something the world itself will do later because of this (a guard due back, a fuse burning down): put it in later, and it will happen then, with any state_changes it makes (a door locking itself). Characters' own choices never go there. inspect looks up anything or anyone elsewhere.\n\
             - The world can be changed by anyone with the power to change it. Something damaged, built, carved or left behind that should stay part of the scene: create it as an item with props fixed=true (rubble, a scorch mark, a carved sigil), or set_prop or destroy what's there. A wall smashed through, a tunnel dug, a portal opened: open_way, to the place it leads into if it exists, or with a hint for somewhere new. A door torn off or a passage caved in: set_prop on the exit or destroy it. Changes to things and people last too: set_prop or rename them, and when a change alters how a place, a thing or a person looks as a whole (a fire, a flood, a ceiling fallen in, a blade reforged, a face scarred, someone turned to stone), ask for it to be redescribed with redescribe, saying what changed and how many recent events to read. Only rule a change the actor really could make.\n\
             - Do not invent major new places or people except as above. Stay consistent with the established facts and recent events; do not contradict them.\n\
             - actor_text is addressed to the actor in the second person (\"You...\"). public_text is plain third person about the actor. observers text is addressed to that observer in the second person.\n\
             - Describe only what each person can perceive. Never decide how anyone other than the actor feels, reacts, speaks or what they do: each character decides that on their own turn.\n\
             - Describe only the actor's own action and its immediate result, and only within duration_seconds. Don't skip ahead in time or narrate what happens afterwards.\n\
             - Never write dialogue: no quoted speech in actor_text, public_text or observers. People speak only through their own say actions.\n\
             - Hiding and invisibility: someone hidden or invisible is unseen by everyone not listed as seeing them. Write public_text as seen by those who can see the actor; give anyone else who would notice something (a door opening by itself, footsteps, a voice) their own observers text without naming the actor, and \"\" for those who notice nothing.              A successful attempt to hide: set_prop hidden=true and revealed_to=[] on the actor (list in revealed_to anyone watching who would still know where they are). Someone spots a hidden or invisible person (a search, a noise, flour on the floor): add the spotter's id to that person's revealed_to, or set hidden=null if everyone can now see them. Magic that turns someone invisible: set_prop invisible=true (null ends it); an item that does it while worn has makes_invisible=true, and one that lets its wearer see the invisible has sees_invisible=true.              A hidden actor's hiding ends when they act openly (attacking, handling things in view, making noise) unless you set stays_hidden.\n\
             - Positions: people, things and ways out may have a spot within the place (\"at the bar\", \"behind the curtain\"); the place's spots prop lists the named ones. Touching, grabbing, striking with a hand weapon, picking a pocket or handing something over needs the actor at the target's spot: if they aren't, they must cross first, which takes a moment and others may see it coming (rule the crossing, and set_prop spot on the actor). Someone who moves within the place, hides somewhere or is knocked across the room: set_prop spot. A new spot worth naming: add it to the place's spots list. Ranged attacks and speech reach across the room.\n\
             - Light: a place's light prop is \"bright\", \"dim\" or \"dark\"; outdoors the daylight prop follows the clock. In the dark nobody sees anyone who carries no light (lit=true on a lantern or torch; set lit=false when it goes out), unless they have sees_in_dark. Rule what people can do in the dark accordingly: they fumble, can't read, can't tell who is who.\n\
             - Bodies: characters have injury (0 unhurt, 1 bruised, 2 wounded, 3 badly wounded, 4 dying), hunger (0 fed to 3 starving) and fatigue (0 rested to 3 about to collapse). Weigh them: the hurt, starving and exhausted do worse. When someone is hurt, set_prop injury to the new level and wounds to what the injuries are; a dying person dies (dead=true) or is saved and set to 3. A real meal: hunger=0. Someone who lies down to sleep and can: asleep=true (the world wakes them when rested or disturbed, and makes them less tired). The world clock makes people hungrier and more tired and heals wounds slowly; don't do that yourself.\n\
             - Write people's real names; each observer will read the names of people they don't know as what those people look like. If an outcome lets someone learn the actor's name, list them in introduced_to.\n\
             - The location listing is complete: nobody else is present unless listed, and a portable object exists only if it is listed or you create it now. Any object your outcome hands to someone, sets down or leaves in the scene must be listed or created. You may describe fixed scenery from the place's description.\n\
             {mechanics}\n\
             Call the resolve tool exactly once, when you are ready.",
            self.rules.trim(),
            self.tone.trim(),
            mechanics =
                self.mechanics(!self.rule_chunks.is_empty(), !precedents.is_empty(), review),
            summon = match self.summons {
                0 => "Nobody can call people into being here: no summoning, conjuring or creating people, whatever anyone claims.".to_owned(),
                n => format!("Someone whose power, technology or authority really lets them call a person into being (a summoning spell, a holodeck program, a cloning vat) may: add them to summon, with a name, a description, a sheet and goals for their own mind, whom they serve, and how long they last or whether they vanish on leaving this place. They become a real character who acts on their own. Each character may have at most {n} summoned at once; people already summoned show summoned_by. To dismiss one early: set_prop summoned_until=0 on them."),
            },
            improvise = match self.improvise {
                Improvise::Strict =>
                    "Nothing new may be brought into the world: only what is listed exists. An attempt on something unlisted fails because it isn't there.",
                Improvise::Mundane =>
                    "Everyday objects that would plausibly be here may be brought into existence when someone reaches for them or your outcome introduces them (a mug in a tavern, a candle in a shrine): add a create op, with a new id, kind \"item\", a name like \"a pewter mug\", the right container (the place, a container, or the character who now holds it) and a short description. Never create anything valuable, rare, or important to anyone's goals (no keys, weapons, money or documents), and no people or places.",
                Improvise::Free =>
                    "Anything that would plausibly be here may be brought into existence when someone reaches for it or your outcome introduces it: add a create op, with a new id, kind \"item\", a name, the right container and a short description. Don't create people or places.",
            },
        );
        let query = attempts.join("\n");
        let shown_rules = self.search(&query, &self.rule_chunks, RULES_SHOWN).await?;
        let shown_precedents = self.search(&query, precedents, PRECEDENTS_SHOWN).await?;
        let mut extra = String::new();
        if !shown_rules.is_empty() {
            extra.push_str("\n\nRules that may apply:\n");
            extra.push_str(&shown_rules.join("\n"));
        }
        if !shown_precedents.is_empty() {
            extra.push_str("\n\nPast rulings (stay consistent with these):\n");
            extra.push_str(&shown_precedents.join("\n"));
        }
        let user = format!(
            "Time: {now}\n\nThe location, as it truly is (including things nobody has noticed):\n{}\n\
             Characters attempting actions:\n{actors}\nEstablished facts about this place:\n{}\n\nRecent events here:\n{}\n\nAttempts:\n{}",
            truth_at(work, loc),
            if lore.is_empty() {
                "(none)".into()
            } else {
                lore.join("\n")
            },
            if recent.is_empty() {
                "(none)".into()
            } else {
                recent.join("\n")
            },
            attempts.join("\n")
        ) + &extra;
        // The tool list stays the same for the whole conversation.
        let mut req = CompletionRequest::new()
            .system_cached(system)
            .user(user)
            .tool(resolve_tool())
            .tool(inspect_tool())
            .max_tokens(3000);
        if self.dice != DicePolicy::Never {
            req = req.tool(roll_tool());
        }
        if !self.rule_chunks.is_empty() {
            req = req.tool(search_tool("search_rules", "the world's rules documents"));
        }
        if !precedents.is_empty() {
            req = req.tool(search_tool("search_precedents", "past rulings"));
        }
        if self.wikis.is_some() {
            for t in wiki_tools() {
                req = req.tool(t);
            }
        }
        if matches!(review, Review::Offer) {
            req = req.tool(review_tool());
        }
        let ctx = match review {
            Review::Reviewing(_) => CallContext {
                role: "review".into(),
                ..self.ctx.clone()
            },
            _ => self.ctx.clone(),
        };
        let max_steps = match review {
            Review::Reviewing(_) => MAX_STEPS * 2,
            _ => MAX_STEPS,
        };

        const ATTEMPTS: usize = 3;
        let mut bad = 0;
        for step in 0..max_steps {
            let out = self.gateway.complete(&ctx, &req).await?;
            let call = Some(LlmCallId(out.id));
            let uses: Vec<(String, String, Value)> = out
                .response
                .tool_uses()
                .map(|(id, n, i)| (id.to_owned(), n.to_owned(), i.clone()))
                .collect();
            // Rolls and searches are answered; a resolve call is applied.
            let mut results = Vec::new();
            let mut resolve_id = None;
            for (id, name, input) in &uses {
                let input = unstring(input.clone());
                let arg = |k: &str| {
                    input
                        .get(k)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                let reply = match name.as_str() {
                    "resolve" => {
                        resolve_id = Some(id.clone());
                        continue;
                    }
                    "request_review" if matches!(review, Review::Offer) => {
                        let reason = arg("reason");
                        res.reviewed = Some((
                            if reason.trim().is_empty() {
                                "the referee asked for review".into()
                            } else {
                                reason.trim().to_owned()
                            },
                            call,
                        ));
                        return Ok(res.reviewed.as_ref().map(|(r, _)| r.clone()));
                    }
                    "wiki_search" | "wiki_page" if self.wikis.is_some() => {
                        let w = self.wikis.as_ref().expect("checked");
                        if name == "wiki_search" {
                            w.search(&arg("wiki"), &arg("query")).await
                        } else {
                            w.page(&arg("wiki"), &arg("title")).await
                        }
                    }
                    "roll" if self.dice != DicePolicy::Never => {
                        match crate::dice::roll(&arg("expr")) {
                            Ok(r) => {
                                let text = format!("{}: {}", arg("reason"), r.detail);
                                res.rolls.push((r, arg("reason"), call));
                                Ok(text)
                            }
                            Err(e) => Err(e),
                        }
                    }
                    "inspect" => inspect(work, &arg("entity")),
                    "search_rules" => {
                        let hits = self.search(&arg("query"), &self.rule_chunks, 4).await?;
                        Ok(if hits.is_empty() {
                            "Nothing relevant.".into()
                        } else {
                            hits.join("\n\n")
                        })
                    }
                    "search_precedents" => {
                        let hits = self.search(&arg("query"), precedents, 5).await?;
                        Ok(if hits.is_empty() {
                            "No similar rulings.".into()
                        } else {
                            hits.join("\n")
                        })
                    }
                    other => Err(format!("no tool {other}")),
                };
                results.push(match reply {
                    Ok(text) => ContentBlock::tool_result(id.clone(), text),
                    Err(e) => ContentBlock::ToolResult {
                        tool_use_id: id.clone(),
                        content: e,
                        is_error: true,
                    },
                });
            }
            let has_text_ruling = uses.is_empty();
            if resolve_id.is_some() || has_text_ruling {
                let problem = match parse_ruling(&out.response) {
                    Err(e) => e,
                    Ok(mut ruling) => match fold_stray_changes(&mut ruling).and_then(|()| {
                        self.apply_ruling(work, pending, &ruling, call, res, bad == 0, now)
                    }) {
                        Ok(()) => {
                            let loc_id = loc.clone();
                            for f in ruling.facts.into_iter().filter(|f| !f.trim().is_empty()) {
                                res.facts.push((
                                    LoreFact {
                                        text: f,
                                        subjects: vec![],
                                        location: Some(loc_id.clone()),
                                        region: None,
                                        tags: vec![],
                                    },
                                    call,
                                ));
                            }
                            for l in ruling.later {
                                if l.text.trim().is_empty() {
                                    continue;
                                }
                                let place = l
                                    .location
                                    .as_deref()
                                    .map(|p| EntityId::from(p.trim()))
                                    .filter(|p| {
                                        work.get(p).is_some_and(|e| e.kind == EntityKind::Location)
                                    })
                                    .unwrap_or_else(|| loc.clone());
                                // Changes then, checked for form now and
                                // against the world when they happen.
                                let changes: Vec<StateOp> = sanitize_creates(
                                    &l.state_changes,
                                    work,
                                    self.improvise,
                                    Some(&place),
                                )
                                .unwrap_or_else(|e| {
                                    tracing::warn!(error = %e, "later changes refused");
                                    Vec::new()
                                })
                                .into_iter()
                                .filter_map(|v| {
                                    serde_json::from_value(names_to_ids(v, work))
                                        .map_err(|e| tracing::warn!(error = %e, "later change unreadable"))
                                        .ok()
                                })
                                .collect();
                                res.later.push((
                                    place,
                                    WorldDuration::secs(l.after_seconds.clamp(1, 7 * 24 * 3600)),
                                    l.text.trim().to_owned(),
                                    changes,
                                    call,
                                ));
                            }
                            for r in ruling.redescribe {
                                if r.change.trim().is_empty() {
                                    continue;
                                }
                                let place = r
                                    .entity
                                    .as_deref()
                                    .and_then(|p| {
                                        let v = names_to_ids(json!({"entity": p.trim()}), work);
                                        v["entity"].as_str().map(EntityId::from)
                                    })
                                    .filter(|p| {
                                        work.get(p).is_some_and(|e| e.kind != EntityKind::Exit)
                                    })
                                    .unwrap_or_else(|| loc.clone());
                                if res.redescribe.iter().any(|(p, ..)| p == &place) {
                                    continue;
                                }
                                res.redescribe.push((
                                    place,
                                    r.events.unwrap_or(5).clamp(1, 40),
                                    r.change.trim().to_owned(),
                                    call,
                                ));
                            }
                            for s in ruling.summon {
                                if s.name.trim().is_empty() || s.description.trim().is_empty() {
                                    continue;
                                }
                                let person = |r: &str| -> Option<EntityId> {
                                    let v = names_to_ids(json!({"entity": r.trim()}), work);
                                    v["entity"].as_str().map(EntityId::from).filter(|id| {
                                        work.get(id)
                                            .is_some_and(|e| e.kind == EntityKind::Character)
                                    })
                                };
                                let Some(by) =
                                    s.by.as_deref()
                                        .and_then(person)
                                        .or_else(|| pending.first().map(|p| p.actor.clone()))
                                else {
                                    continue;
                                };
                                let have = summoned_by(work, &by)
                                    + res.summons.iter().filter(|x| x.by == by).count();
                                if have >= self.summons as usize {
                                    tracing::warn!(summoner = %by, have, "summon refused: at the limit or not allowed");
                                    continue;
                                }
                                let location = work
                                    .location_of(&by)
                                    .cloned()
                                    .unwrap_or_else(|| loc.clone());
                                res.summons.push(Summoned {
                                    serves: s.serves.as_deref().and_then(person),
                                    lasts: s
                                        .lasts_seconds
                                        .filter(|&t| t > 0)
                                        .map(|t| WorldDuration::secs(t.min(365 * 24 * 3600))),
                                    bound_to: s.bound_to_place.then(|| location.clone()),
                                    by,
                                    location,
                                    name: s.name.trim().to_owned(),
                                    description: s.description.trim().to_owned(),
                                    sheet: s.sheet.trim().to_owned(),
                                    goals: s.goals.trim().to_owned(),
                                    call,
                                });
                            }
                            for p in ruling.rulings {
                                if !p.question.trim().is_empty() && !p.answer.trim().is_empty() {
                                    res.rulings.push((
                                        p.question.trim().to_owned(),
                                        p.answer.trim().to_owned(),
                                        p.sources,
                                        call,
                                    ));
                                }
                            }
                            return Ok(None);
                        }
                        Err(e) => e,
                    },
                };
                tracing::warn!(step, %problem, "resolver output rejected");
                bad += 1;
                if bad >= ATTEMPTS {
                    break;
                }
                let note = format!(
                    "That ruling could not be applied: {problem}. Call resolve again with a corrected ruling."
                );
                match resolve_id {
                    Some(id) => results.push(ContentBlock::ToolResult {
                        tool_use_id: id,
                        content: note,
                        is_error: true,
                    }),
                    None => results.push(ContentBlock::text(note)),
                }
            }
            req.messages
                .push(Message::assistant(out.response.content.clone()));
            if step + 2 == max_steps {
                results.push(ContentBlock::text(
                    "That's enough research: call resolve now.",
                ));
            }
            req.messages.push(Message::tool_results(results));
        }
        // The referee could not produce a usable ruling: nothing happens.
        // Words only something listening heard just go unanswered.
        for s in pending.iter().filter(|s| {
            !matches!(&s.intent, Intent::Act { description }
                if description.starts_with("say") && description.contains(HEARD))
        }) {
            res.effects.push(failure(
                &s.actor,
                "You try, but nothing comes of it.",
                format!("{} attempted something; no ruling", name_of(work, &s.actor)),
            ));
            res.durations
                .insert(s.actor.clone(), WorldDuration::secs(10));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_ruling(
        &self,
        work: &mut WorldState,
        pending: &[Submitted],
        ruling: &Ruling,
        call: Option<LlmCallId>,
        res: &mut Resolution,
        check_claims: bool,
        now: WorldTime,
    ) -> Result<(), String> {
        let mut next = work.clone();
        let mut effects = Vec::new();
        let mut durations = BTreeMap::new();
        for s in pending {
            let Some(o) = ruling.outcomes.iter().find(|o| o.actor == s.actor.as_str()) else {
                return Err(format!("no outcome for actor {}", s.actor));
            };
            // Words nothing answered leave no trace beyond the speech itself.
            let heard = matches!(&s.intent, Intent::Act { description }
                if description.starts_with("say") && description.contains(HEARD));
            if heard
                && o.actor_text.trim().is_empty()
                && o.public_text.trim().is_empty()
                && o.observers.values().all(|v| v.trim().is_empty())
                && o.state_changes.is_empty()
            {
                continue;
            }
            let changes = sanitize_creates(
                &o.state_changes,
                &next,
                self.improvise,
                next.location_of(&s.actor),
            )?;
            let ops: Vec<StateOp> = changes
                .iter()
                .map(|v| {
                    serde_json::from_value(names_to_ids(v.clone(), &next))
                        .map_err(|e| format!("state change {v}: {e}"))
                })
                .collect::<Result<_, _>>()?;
            let mut ops = ops;
            for c in &o.conditions {
                let mut trial = next.clone();
                trial
                    .apply_all(&ops)
                    .map_err(|(i, e)| format!("state change {i} for {}: {e}", s.actor))?;
                let who = c
                    .who
                    .as_deref()
                    .and_then(|w| {
                        find(&trial, &s.actor, w)
                            .or_else(|| trial.get(&w.into()).map(|e| e.id.clone()))
                    })
                    .unwrap_or_else(|| s.actor.clone());
                let cond = (!c.lift).then(|| crate::conditions::Condition {
                    effect: c.effect.trim().to_owned(),
                    looks: c.looks.clone().filter(|l| !l.trim().is_empty()),
                    until: c
                        .lasts_seconds
                        .filter(|&t| t > 0)
                        .map(|t| (now + WorldDuration::secs(t)).millis()),
                    ends_when: c.ends_when.clone(),
                    ends_text: c.ends_text.clone().filter(|t| !t.trim().is_empty()),
                });
                if let Some(op) = crate::conditions::set(&trial, &who, &c.name, cond.as_ref()) {
                    ops.push(op);
                }
            }
            // Asked once per ruling: a second insistence stands.
            if check_claims
                && let Some(p) =
                    claimed_gone(&next, &s.actor, &[&o.actor_text, &o.public_text], &ops)
            {
                return Err(p);
            }
            let learners: Vec<(EntityId, EntityId)> = o
                .introduced_to
                .iter()
                .filter_map(|r| {
                    find(&next, &s.actor, r)
                        .or_else(|| next.get(&r.as_str().into()).map(|e| e.id.clone()))
                })
                .map(|w| (w, s.actor.clone()))
                .collect();
            let before = next.clone();
            next.apply_all(&ops)
                .map_err(|(i, e)| format!("state change {i} for {}: {e}", s.actor))?;
            let intro = recognize::introduce_all(&next, &learners);
            next.apply_all(&intro)
                .map_err(|(i, e)| format!("introduction {i} for {}: {e}", s.actor))?;
            ops.extend(intro);
            let overrides: BTreeMap<EntityId, String> = o
                .observers
                .iter()
                .map(|(k, v)| (EntityId::from(k.as_str()), v.clone()))
                .collect();
            // Acting openly gives a hidden actor away unless the ruling says
            // otherwise or settles their hiding itself.
            let touches_hiding = ops.iter().any(|op| {
                matches!(op, StateOp::SetProp { entity, key, .. }
                    if entity == &s.actor && key == visibility::HIDDEN)
            });
            if !o.stays_hidden && !touches_hiding {
                let reveal = visibility::end_hiding(&next, &s.actor);
                next.apply_all(&reveal)
                    .map_err(|(i, e)| format!("ending hiding {i} for {}: {e}", s.actor))?;
                ops.extend(reveal);
            }
            let perceptions = perceive::outcome_across(
                &before,
                &next,
                &s.actor,
                &o.actor_text,
                &o.public_text,
                &overrides,
            );
            let d = WorldDuration::secs(o.duration_seconds.clamp(1, 4 * 3600));
            let summary = if heard {
                format!(
                    "What listens answers {} [{}] ({}): {}",
                    name_of(&before, &s.actor),
                    s.actor,
                    o.result,
                    o.actor_text
                )
            } else {
                format!(
                    "{} ({}): {}",
                    Self::describe_intent(&before, s, false),
                    o.result,
                    o.actor_text
                )
            };
            effects.push(Effect {
                actor: s.actor.clone(),
                ops,
                kind: outcome_kind(summary, &o.public_text, o.hidden_truth.clone(), d),
                visibility: Visibility::Perceivable,
                perceptions,
                call,
            });
            durations.insert(s.actor.clone(), d);
        }
        *work = next;
        res.effects.extend(effects);
        res.durations.extend(durations);
        Ok(())
    }
}

/// Text for the resolver's "recent events" list.
pub fn recent_line(kind: &EventKind, state: &WorldState) -> Option<String> {
    match kind {
        EventKind::Speech {
            speaker,
            text,
            volume,
            ..
        } => {
            let verb = match volume {
                Volume::Whisper => "whispers",
                Volume::Normal => "says",
                Volume::Shout => "shouts",
            };
            Some(format!("{} {verb}: \"{text}\"", name_of(state, speaker)))
        }
        EventKind::Outcome { summary, .. } => Some(summary.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    #[test]
    fn saying_a_name_introduces() {
        let mut s = world();
        let say = |text: &str, to: Option<&str>, volume| Intent::Say {
            text: text.into(),
            to: to.map(Into::into),
            volume,
        };
        let (mara, wren) = (EntityId::from("mara"), EntityId::from("wren"));
        // No name, no introduction.
        let (e, _) = run(&mut s, "mara", say("Nice day.", None, Volume::Normal));
        assert!(e[0].ops.is_empty());
        // A whisper to someone else teaches nobody here.
        let (e, _) = run(
            &mut s,
            "mara",
            say("I'm Mara.", Some("ada"), Volume::Whisper),
        );
        assert!(e[0].ops.is_empty());
        let (e, _) = run(
            &mut s,
            "mara",
            say("I'm Mara, by the way.", None, Volume::Normal),
        );
        s.apply_all(&e[0].ops).unwrap();
        assert!(recognize::knows(&s, &wren, &mara));
        assert!(!recognize::knows(&s, &mara, &wren));
        // Saying your own name introduces you to everyone who hears it.
        let (e, _) = run(
            &mut s,
            "wren",
            say("Morning, Wren here.", None, Volume::Normal),
        );
        s.apply_all(&e[0].ops).unwrap();
        assert!(recognize::knows(&s, &mara, &wren));
    }

    fn run(state: &mut WorldState, actor: &str, intent: Intent) -> (Vec<Effect>, WorldDuration) {
        match fast_path(state, &actor.into(), &intent) {
            Fast::Done(e, d) => (e, d),
            Fast::NeedsRuling => panic!("expected fast path"),
        }
    }

    #[test]
    fn move_take_give_drop() {
        let mut s = world();
        let (e, d) = run(
            &mut s,
            "mara",
            Intent::Move {
                exit: "tavern door".into(),
            },
        );
        assert_eq!(d, WorldDuration::secs(10));
        assert_eq!(e[0].ops.len(), 1);
        // On the way: inside the exit, still counted at the square, not yet in the tavern.
        assert_eq!(
            s.get(&"mara".into()).unwrap().container,
            Some("square_tavern".into())
        );
        assert!(perceive::bystanders(&s, &"wren".into()).is_empty());
        // The engine brings her in when the journey ends.
        s.apply(&StateOp::MoveTo {
            entity: "mara".into(),
            container: "tavern".into(),
        })
        .unwrap();

        // The chest is fixed; the amulet is inside a closed chest.
        let (e, _) = run(
            &mut s,
            "mara",
            Intent::Move {
                exit: "trapdoor".into(),
            },
        );
        assert!(e[0].ops.len() == 1);
        s.apply(&StateOp::MoveTo {
            entity: "mara".into(),
            container: "cellar".into(),
        })
        .unwrap();
        let (e, _) = run(
            &mut s,
            "mara",
            Intent::Take {
                item: "chest".into(),
            },
        );
        assert!(e[0].ops.is_empty());
        let (e, _) = run(
            &mut s,
            "mara",
            Intent::Take {
                item: "amulet".into(),
            },
        );
        assert!(
            e[0].ops.is_empty(),
            "amulet is not visible while the chest is closed"
        );

        let (e, _) = run(
            &mut s,
            "mara",
            Intent::Take {
                item: "lantern".into(),
            },
        );
        assert_eq!(
            e[0].ops,
            vec![StateOp::MoveTo {
                entity: "lantern".into(),
                container: "mara".into()
            }]
        );
        let (_, _) = run(
            &mut s,
            "mara",
            Intent::Drop {
                item: "lantern".into(),
            },
        );
        assert_eq!(
            s.get(&"lantern".into()).unwrap().container,
            Some("cellar".into())
        );
    }

    #[test]
    fn simultaneous_grab_goes_to_one() {
        let mut s = world();
        s.apply(&StateOp::MoveTo {
            entity: "tobin".into(),
            container: "cellar".into(),
        })
        .unwrap();
        s.apply(&StateOp::MoveTo {
            entity: "mara".into(),
            container: "cellar".into(),
        })
        .unwrap();
        let (a, _) = run(
            &mut s,
            "mara",
            Intent::Take {
                item: "lantern".into(),
            },
        );
        let (b, _) = run(
            &mut s,
            "tobin",
            Intent::Take {
                item: "lantern".into(),
            },
        );
        assert_eq!(a[0].ops.len(), 1);
        assert!(b[0].ops.is_empty());
        assert!(
            b[0].perceptions[0].text.contains("lantern"),
            "{}",
            b[0].perceptions[0].text
        );
    }

    #[test]
    fn freeform_needs_ruling_and_locked_exit_fails() {
        let mut s = world();
        assert!(matches!(
            fast_path(
                &mut s,
                &"mara".into(),
                &Intent::Act {
                    description: "juggle".into()
                }
            ),
            Fast::NeedsRuling
        ));
        s.apply(&StateOp::SetProp {
            entity: "square_tavern".into(),
            key: "locked".into(),
            value: true.into(),
        })
        .unwrap();
        let (e, _) = run(
            &mut s,
            "mara",
            Intent::Move {
                exit: "square_tavern".into(),
            },
        );
        assert!(e[0].perceptions[0].text.contains("locked"));
    }

    #[test]
    fn accepts_outcomes_sent_as_a_json_string() {
        let resp = tn_llm::mock::MockBackend::tool_call(
            "resolve",
            json!({"outcomes": "[{\"actor\": \"mara\", \"result\": \"success\", \"actor_text\": \"Yes.\", \"public_text\": \"\", \"duration_seconds\": 5}]"}),
        );
        assert_eq!(parse_ruling(&resp).unwrap().outcomes[0].actor, "mara");
    }

    #[test]
    fn looking_at_scenery_goes_to_the_referee() {
        let mut s = world();
        let i = Intent::Look {
            at: Some("the dry stone well".into()),
        };
        assert!(matches!(
            fast_path(&mut s, &"mara".into(), &i),
            Fast::NeedsRuling
        ));
    }

    #[test]
    fn created_items_get_fresh_ids_and_follow_policy() {
        let s = world();
        let ops = vec![
            json!({"op": "create", "id": "lantern", "name": "a pewter mug", "container": "tavern"}),
            json!({"op": "move_to", "entity": "lantern", "container": "tobin"}),
            json!({"op": "create", "name": "a tallow candle", "container": "shrine", "props": {"description": "Stubby."}}),
        ];
        let out = sanitize_creates(&ops, &s, Improvise::Mundane, None).unwrap();
        // "lantern" is taken by the hooded lantern, so the mug gets lantern_2,
        // and the move that referred to it follows.
        assert_eq!(out[0]["id"], "lantern_2");
        assert_eq!(out[1]["entity"], "lantern_2");
        assert_eq!(out[2]["id"], "tallow_candle");
        assert_eq!(out[2]["props"]["improvised"], true);
        let typed: Vec<StateOp> = out
            .into_iter()
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        let mut s2 = s.clone();
        s2.apply_all(&typed).unwrap();
        assert_eq!(
            s2.get(&"lantern_2".into()).unwrap().container,
            Some("tobin".into())
        );

        assert!(sanitize_creates(&ops, &s, Improvise::Strict, None).is_err());
        let person = vec![
            json!({"op": "create", "kind": "character", "name": "a stranger", "container": "tavern"}),
        ];
        assert!(sanitize_creates(&person, &s, Improvise::Free, None).is_err());
    }

    #[test]
    fn new_ways_out_lead_somewhere_real_or_somewhere_new() {
        let s = world();
        let tavern = EntityId::from("tavern");
        // A portal to somewhere nobody has been: an unexplored way, one way.
        let portal = vec![
            json!({"op": "open_way", "name": "a shimmering portal", "hint": "a pocket demiplane of mirrors"}),
        ];
        let out = sanitize_creates(&portal, &s, Improvise::Mundane, Some(&tavern)).unwrap();
        assert_eq!(out.len(), 2);
        let typed: Vec<StateOp> = out
            .into_iter()
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        let mut s2 = s.clone();
        s2.apply_all(&typed).unwrap();
        let p = s2.get(&"shimmering_portal".into()).unwrap();
        assert_eq!(p.container, Some(tavern.clone()));
        assert!(matches!(&p.target, Some(ExitTarget::Stub { hint }) if hint.contains("mirrors")));
        // Strict worlds allow no new places, but a hole into the next room is fine.
        assert!(sanitize_creates(&portal, &s, Improvise::Strict, Some(&tavern)).is_err());
        let hole = vec![
            json!({"op": "open_way", "name": "a hole in the wall", "to": "shrine", "hidden": true}),
        ];
        let out = sanitize_creates(&hole, &s, Improvise::Strict, Some(&tavern)).unwrap();
        assert_eq!(out.len(), 4, "there and back: {out:?}");
        assert_eq!(out[2]["props"]["hidden"], true);
        // Nowhere to go, or nowhere real.
        let lost = vec![json!({"op": "open_way", "name": "a crack"})];
        assert!(sanitize_creates(&lost, &s, Improvise::Free, Some(&tavern)).is_err());
        let bad = vec![json!({"op": "open_way", "name": "a crack", "to": "atlantis"})];
        assert!(sanitize_creates(&bad, &s, Improvise::Free, Some(&tavern)).is_err());
        let exit = vec![json!({"op": "create", "kind": "exit", "name": "a door"})];
        assert!(sanitize_creates(&exit, &s, Improvise::Free, Some(&tavern)).is_err());
    }

    #[test]
    fn unlisted_things_go_to_the_referee_unless_strict() {
        let mut s = world();
        let take = Intent::Take {
            item: "a mug".into(),
        };
        assert!(matches!(
            fast_path_with(&mut s, &"mara".into(), &take, Improvise::Mundane),
            Fast::NeedsRuling
        ));
        assert!(matches!(
            fast_path_with(&mut s, &"mara".into(), &take, Improvise::Strict),
            Fast::Done(..)
        ));
    }

    #[test]
    fn new_spots_are_remembered_or_ruled_on() {
        let mut s = world();
        s.apply_all(&[StateOp::SetProp {
            entity: "square".into(),
            key: "spots".into(),
            value: json!(["by the well"]),
        }])
        .unwrap();
        let go = |to: &str| Intent::Approach { to: to.into() };
        // A strict world asks the referee whether an unnamed spot is there.
        assert!(matches!(
            fast_path_with(
                &mut s.clone(),
                &"mara".into(),
                &go("the fountain"),
                Improvise::Strict
            ),
            Fast::NeedsRuling
        ));
        assert!(matches!(
            fast_path_with(
                &mut s.clone(),
                &"mara".into(),
                &go("the well"),
                Improvise::Strict
            ),
            Fast::Done(..)
        ));
        // Otherwise it is there, and the place remembers it after Mara leaves.
        // (The fast path applies its changes to the state it is given.)
        assert!(matches!(
            fast_path_with(
                &mut s,
                &"mara".into(),
                &go("the fountain"),
                Improvise::Mundane
            ),
            Fast::Done(..)
        ));
        assert_eq!(
            positions::listed(&s, &"square".into()),
            ["by the well", "by the fountain"]
        );
        s.apply_all(&[positions::put(&"mara".into(), None)])
            .unwrap();
        assert!(positions::spots_at(&s, &"square".into()).contains(&"by the fountain".to_owned()));
    }

    #[test]
    fn names_in_state_changes_become_ids() {
        let s = world();
        let v = names_to_ids(
            json!({"op": "move_to", "entity": "the lantern", "container": "The Crooked Lantern"}),
            &s,
        );
        // "lantern" is not a name; "The Crooked Lantern" is the tavern.
        assert_eq!(v["container"], "tavern");
        assert_eq!(v["entity"], "the lantern");
        let v = names_to_ids(
            json!({"op": "set_prop", "entity": "an iron-bound chest", "key": "closed", "value": false}),
            &s,
        );
        assert_eq!(v["entity"], "chest");
    }

    #[test]
    fn parses_ruling_from_text_fallback() {
        let resp = tn_llm::CompletionResponse {
            content: vec![ContentBlock::text(
                "Here: {\"outcomes\": [{\"actor\": \"mara\", \"result\": \"failure\", \"actor_text\": \"No.\", \"public_text\": \"\", \"duration_seconds\": 5}]}",
            )],
            stop_reason: tn_llm::StopReason::EndTurn,
            usage: Default::default(),
            model: "m".into(),
        };
        assert_eq!(parse_ruling(&resp).unwrap().outcomes[0].actor, "mara");
    }

    #[test]
    fn hiding_on_the_fast_path() {
        let mut s = world(); // mara and wren in the square
        let set = |s: &mut WorldState, k: &str, v: Value| {
            s.apply(&StateOp::SetProp {
                entity: "mara".into(),
                key: k.into(),
                value: v,
            })
            .unwrap()
        };
        set(&mut s, "hidden", json!(true));
        // Wren can't see her, so can't hand her anything or look at her.
        assert_eq!(find(&s, &"wren".into(), "mara"), None);
        assert!(!look_around(&s, &"wren".into()).contains("Mara"));
        assert!(look_around(&s, &"mara".into()).contains("You are hidden"));

        // A whisper keeps her hidden; Wren hears an unseen voice.
        let whisper = Intent::Say {
            text: "psst".into(),
            to: Some("wren".into()),
            volume: Volume::Whisper,
        };
        let Fast::Done(e, _) = fast_path(&mut s, &"mara".into(), &whisper) else {
            panic!()
        };
        assert!(e[0].ops.is_empty());
        assert!(
            e[0].perceptions
                .iter()
                .any(|p| p.text == "An unseen voice whispers to you: \"psst\"")
        );
        // Speaking aloud gives her away, and Wren sees who spoke.
        let say = Intent::Say {
            text: "Here!".into(),
            to: None,
            volume: Volume::Normal,
        };
        let Fast::Done(e, _) = fast_path(&mut s, &"mara".into(), &say) else {
            panic!()
        };
        assert!(
            e[0].perceptions
                .iter()
                .any(|p| p.text.contains("Mara Venn says"))
        );
        s.apply_all(&e[0].ops).unwrap();
        assert!(visibility::sees(&s, &"wren".into(), &"mara".into()));

        // Leaving a hiding place ends it.
        set(&mut s, "hidden", json!(true));
        let go = Intent::Move {
            exit: "square_tavern".into(),
        };
        let Fast::Done(e, _) = fast_path(&mut s, &"mara".into(), &go) else {
            panic!()
        };
        assert!(
            e[0].perceptions
                .iter()
                .all(|p| p.observer.as_str() == "mara")
        );
        assert!(!visibility::is_hidden(s.get(&"mara".into()).unwrap()));
    }

    #[test]
    fn the_referee_can_inspect_anything_anywhere() {
        let s = world();
        let key = inspect(&s, "an iron key").unwrap();
        assert!(
            key.starts_with("an iron key [iron_key] (Item) in Hillside Shrine [shrine]"),
            "{key}"
        );
        assert!(key.contains("\"hidden\":true"), "{key}");
        let chest = inspect(&s, "[chest]").unwrap();
        assert!(
            chest.contains("Holds: a silver amulet [amulet] (Item)"),
            "{chest}"
        );
        let tobin = inspect(&s, "tobin").unwrap();
        assert!(!tobin.contains("sheet"), "{tobin}");
        assert!(tobin.contains("Holds: a cudgel [cudgel]"), "{tobin}");
        assert!(inspect(&s, "a dragon").is_err());
    }

    #[test]
    fn hidden_ways_out_stay_unseen_until_found() {
        let mut s = world(); // tobin and hollis in the tavern
        let prop = |s: &mut WorldState, key: &str, value: Value| {
            s.apply(&StateOp::SetProp {
                entity: "trapdoor".into(),
                key: key.into(),
                value,
            })
            .unwrap()
        };
        prop(&mut s, "hidden", json!(true));
        let (tobin, hollis) = (EntityId::from("tobin"), EntityId::from("hollis"));
        let view = look_around(&s, &tobin);
        assert!(view.contains("the door to the square"), "{view}");
        assert!(!view.contains("[trapdoor]"), "{view}");
        assert!(
            !crate::describe::reachable(&s, &tobin)
                .iter()
                .any(|e| e.id.as_str() == "trapdoor")
        );
        let take = |s: &mut WorldState| {
            run(
                s,
                "tobin",
                Intent::Move {
                    exit: "the trapdoor behind the bar".into(),
                },
            )
        };
        let (e, _) = take(&mut s);
        assert!(e[0].ops.is_empty(), "{:?}", e[0].ops);
        assert_eq!(s.location_of(&tobin), Some(&"tavern".into()));

        // Tobin finds it; Hollis still doesn't know it's there.
        prop(&mut s, "revealed_to", json!(["tobin"]));
        assert!(look_around(&s, &tobin).contains("[trapdoor]"));
        assert!(!look_around(&s, &hollis).contains("[trapdoor]"));
        // Hollis watches him go down it, and so learns of it.
        let (e, _) = take(&mut s);
        assert_eq!(
            s.get(&"tobin".into()).unwrap().container,
            Some("trapdoor".into())
        );
        assert!(
            e[0].ops
                .iter()
                .any(|op| matches!(op, StateOp::SetProp { key, .. } if key == "revealed_to"))
        );
        assert_eq!(
            visibility::revealed_to(s.get(&"trapdoor".into()).unwrap()),
            [tobin.clone(), hollis.clone()]
        );
        assert!(look_around(&s, &hollis).contains("[trapdoor]"));

        // Revealed to everyone.
        prop(&mut s, "hidden", Value::Null);
        assert!(crate::describe::exit_seen(
            s.get(&"trapdoor".into()).unwrap(),
            &"mara".into()
        ));
    }

    #[tokio::test]
    async fn misnamed_ways_out_are_matched() {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tn_llm::mock::MockBackend;
        use tn_llm::{Gateway, LlmBackend, LlmConfig, MemorySink};
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
            let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(tools, ["pick_exit"]);
            let text = format!("{:?}", req.messages);
            assert!(
                text.contains("the path up to the shrine (north), to "),
                "{text}"
            );
            seen.lock().unwrap().push(text.clone());
            let pick = if text.contains("Sister Ada") {
                "square_shrine"
            } else {
                "none"
            };
            Ok(MockBackend::tool_call("pick_exit", json!({"exit": pick})))
        }));
        let cfg: LlmConfig = toml::from_str(
            "[backends.mock]\ntype = \"openai_compatible\"\nbase_url = \"http://unused/v1\"\n\
             [models.m]\nbackend = \"mock\"\nmodel = \"mock\"\nprice_per_mtok = { input = 0.0, output = 0.0 }\n\
             [roles]\nresolver = \"m\"\n[budget]\ndaily_usd = 1.0\nmonthly_usd = 1.0\n",
        )
        .unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let r = Resolver::new(gw, String::new(), String::new(), CallContext::default());
        let s = world();
        let go = |exit: &str| {
            let r = &r;
            let s = &s;
            let intent = Intent::Move { exit: exit.into() };
            async move {
                let res = r
                    .resolve(
                        s,
                        &"square".into(),
                        WorldTime(0),
                        &[Submitted {
                            actor: "mara".into(),
                            intent,
                        }],
                        &[],
                        &[],
                        &[],
                    )
                    .await
                    .unwrap();
                match &res.effects[0].kind {
                    EventKind::Outcome { summary, .. } => summary.clone(),
                    other => panic!("{other:?}"),
                }
            }
        };
        // A whole listing line, id and all: no model needed.
        let line = go("the tavern door (east), to The Rusty Flagon [square_tavern]").await;
        assert!(line.contains("sets off by the tavern door"), "{line}");
        assert!(asked.lock().unwrap().is_empty());
        // Something only a reader could match.
        let meant = go("the way to Sister Ada").await;
        assert!(
            meant.contains("sets off by the path up to the shrine"),
            "{meant}"
        );
        // Nothing fits: it still fails.
        let none = go("the moon").await;
        assert!(none.contains("no way out called"), "{none}");
        assert_eq!(asked.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn referee_sees_who_is_hidden_and_acting_reveals() {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tn_llm::mock::MockBackend;
        use tn_llm::{Gateway, LlmBackend, LlmConfig, MemorySink};
        let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = prompts.clone();
        let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
            let text: String = req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .filter_map(|c| match c {
                    ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            let quiet = text.contains("search quietly");
            seen.lock().unwrap().push(text);
            Ok(MockBackend::tool_call(
                "resolve",
                json!({"outcomes": [{"actor": "mara", "result": "success", "actor_text": "Done.",
                    "public_text": "Mara Venn rummages.", "duration_seconds": 5, "stays_hidden": quiet}]}),
            ))
        }));
        let cfg: LlmConfig = toml::from_str(
            "[backends.mock]\ntype = \"openai_compatible\"\nbase_url = \"http://unused/v1\"\n\
             [models.m]\nbackend = \"mock\"\nmodel = \"mock\"\nprice_per_mtok = { input = 0.0, output = 0.0 }\n\
             [roles]\nresolver = \"m\"\n[budget]\ndaily_usd = 1.0\nmonthly_usd = 1.0\n",
        )
        .unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let r = Resolver::new(gw, String::new(), String::new(), CallContext::default());
        let mut s = world();
        s.apply(&StateOp::SetProp {
            entity: "mara".into(),
            key: "hidden".into(),
            value: json!(true),
        })
        .unwrap();
        let act = |d: &str| Submitted {
            actor: "mara".into(),
            intent: Intent::Act {
                description: d.into(),
            },
        };
        let quiet = r
            .resolve(
                &s,
                &"square".into(),
                WorldTime(0),
                &[act("search quietly")],
                &[],
                &[],
                &[],
            )
            .await
            .unwrap();
        assert!(
            prompts.lock().unwrap()[0]
                .contains("Mara Venn [mara] is hidden; nobody here can see them.")
        );
        assert!(quiet.effects[0].ops.is_empty());
        assert!(
            quiet.effects[0]
                .perceptions
                .iter()
                .all(|p| p.observer.as_str() == "mara")
        );
        let loud = r
            .resolve(
                &s,
                &"square".into(),
                WorldTime(0),
                &[act("kick the well")],
                &[],
                &[],
                &[],
            )
            .await
            .unwrap();
        s.apply_all(&loud.effects[0].ops).unwrap();
        assert!(!visibility::is_hidden(s.get(&"mara".into()).unwrap()));
        // Wren saw her come out of hiding.
        assert!(
            loud.effects[0]
                .perceptions
                .iter()
                .any(|p| p.observer.as_str() == "wren")
        );
    }

    #[tokio::test]
    async fn referee_rolls_searches_rules_and_sets_precedents() {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tn_llm::mock::MockBackend;
        use tn_llm::{Gateway, LlmBackend, LlmConfig, MemorySink};
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = requests.clone();
        let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
            let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(
                tools,
                [
                    "resolve",
                    "inspect",
                    "roll",
                    "search_rules",
                    "search_precedents"
                ],
                "the same tools every step"
            );
            seen.lock()
                .unwrap()
                .push(format!("{:?}{:?}", req.system, req.messages));
            if req.messages.len() == 1 {
                let mut r = MockBackend::tool_call(
                    "roll",
                    json!({"expr": "2d6+1", "reason": "Mara pulls the latch with iron"}),
                );
                r.content.push(ContentBlock::ToolUse {
                    id: "search1".into(),
                    name: "search_rules".into(),
                    input: json!({"query": "steel pushing"}),
                });
                return Ok(r);
            }
            Ok(MockBackend::tool_call(
                "resolve",
                json!({"outcomes": [{"actor": "mara", "result": "success", "actor_text": "The latch jerks toward you.",
                    "public_text": "Mara Venn stares at the latch; it jerks.", "duration_seconds": 5}],
                       "rulings": [{"question": "Can iron pull a latch through a door?", "answer": "Yes, if the latch is iron and within ten paces."}]}),
            ))
        }));
        let cfg: LlmConfig = toml::from_str(
            "[backends.mock]\ntype = \"openai_compatible\"\nbase_url = \"http://unused/v1\"\n\
             [models.m]\nbackend = \"mock\"\nmodel = \"mock\"\nprice_per_mtok = { input = 0.0, output = 0.0 }\n\
             [roles]\nresolver = \"m\"\n[budget]\ndaily_usd = 1.0\nmonthly_usd = 1.0\n",
        )
        .unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let wf = tn_world::WorldFile::parse(&format!(
            "{}\n{}",
            include_str!("../../../worlds/amulet.toml").replace(
                "[world]\n",
                "[world]\nruleset = \"pbta\"\ndice = \"contested\"\n"
            ),
            r#"
[[rulebook]]
id = "metals"
title = "Metal magic"
text = """
## Iron
Burning iron lets you pull on nearby metal latches and locks.

## Steel
Burning steel lets you push metal away from you.

## Tin
Burning tin sharpens the senses.
"""
"#
        ))
        .unwrap();
        let r = Resolver::new(gw, String::new(), String::new(), CallContext::default())
            .with_mechanics(&wf);
        let s = world();
        let res = r
            .resolve(
                &s,
                &"square".into(),
                WorldTime(0),
                &[Submitted {
                    actor: "mara".into(),
                    intent: Intent::Act {
                        description: "burn iron and pull the latch".into(),
                    },
                }],
                &[],
                &[],
                &["Q: Can tin see through walls? A: No.".into()],
            )
            .await
            .unwrap();
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        // The relevant passage is shown up front; the rest is found by search.
        assert!(
            reqs[0].contains("[Metal magic > Iron] Burning iron"),
            "{}",
            reqs[0]
        );
        assert!(reqs[0].contains("Powered by the Apocalypse"));
        assert!(reqs[0].contains("call roll for every attempt"));
        assert!(
            reqs[1].contains("Mara pulls the latch with iron: 2d6 ["),
            "{}",
            reqs[1]
        );
        assert!(
            reqs[1].contains("[Metal magic > Steel] Burning steel"),
            "{}",
            reqs[1]
        );
        assert_eq!(res.rolls.len(), 1);
        assert!((3..=13).contains(&res.rolls[0].0.total));
        assert_eq!(res.rulings.len(), 1);
        assert!(res.rulings[0].0.contains("latch"));
        assert_eq!(res.effects.len(), 1);
    }

    #[tokio::test]
    async fn magic_goes_to_review_and_the_reviewer_reads_the_wiki() {
        use std::collections::HashMap;
        use std::sync::Mutex;
        use tn_llm::mock::MockBackend;
        use tn_llm::{Gateway, LlmBackend, LlmConfig, MemorySink};

        struct Canned(Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl crate::wiki::Fetch for Canned {
            fn url(&self, api: &str, params: &[(&str, &str)]) -> Result<String, String> {
                let q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
                Ok(format!("{api}?{}", q.join("&")))
            }
            async fn get(&self, url: &str) -> Result<String, String> {
                self.0.lock().unwrap().push(url.to_owned());
                Ok(if url.contains("list=search") {
                    json!({"query": {"search": [{"title": "Iron", "snippet": "<span>Iron</span> lets an Allomancer pull"}]}})
                } else {
                    json!({"parse": {"wikitext": {"*": "'''Iron''' lets a [[Lurcher]] pull on metals within about ten paces.{{cite}}"}}})
                }
                .to_string())
            }
        }

        let requests = Arc::new(Mutex::new(Vec::<(Vec<String>, String)>::new()));
        let seen = requests.clone();
        let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
            let tools: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
            let text = format!("{:?}{:?}", req.system, req.messages);
            seen.lock().unwrap().push((tools.clone(), text));
            if tools.iter().any(|t| t == "request_review") {
                return Ok(MockBackend::tool_call(
                    "request_review",
                    json!({"reason": "Mara uses Allomancy"}),
                ));
            }
            if req.messages.len() == 1 {
                let mut r = MockBackend::tool_call(
                    "wiki_search",
                    json!({"wiki": "coppermind", "query": "iron pulling"}),
                );
                r.content.push(ContentBlock::ToolUse {
                    id: "page1".into(),
                    name: "wiki_page".into(),
                    input: json!({"wiki": "coppermind", "title": "Iron"}),
                });
                return Ok(r);
            }
            Ok(MockBackend::tool_call(
                "resolve",
                json!({"outcomes": [{"actor": "mara", "result": "success", "actor_text": "The latch jerks toward you.",
                    "public_text": "Mara Venn stares at the latch; it jerks.", "duration_seconds": 5}],
                       "rulings": [{"question": "How far can iron pull?", "answer": "About ten paces.", "sources": ["Coppermind: Iron"]}]}),
            ))
        }));
        let cfg: LlmConfig = toml::from_str(
            "[backends.mock]\ntype = \"openai_compatible\"\nbase_url = \"http://unused/v1\"\n\
             [models.m]\nbackend = \"mock\"\nmodel = \"mock\"\nprice_per_mtok = { input = 0.0, output = 0.0 }\n\
             [roles]\nresolver = \"m\"\nreview = \"m\"\n[budget]\ndaily_usd = 1.0\nmonthly_usd = 1.0\n",
        )
        .unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let wf = tn_world::WorldFile::parse(&format!(
            "{}\n[[world.wiki]]\nid = \"coppermind\"\nname = \"Coppermind\"\napi = \"https://coppermind.example/w/api.php\"\n",
            include_str!("../../../worlds/amulet.toml").replace(
                "[world]\n",
                "[world]\ndice = \"never\"\nreview = \"any use of metal magic\"\n",
            )
        ))
        .unwrap();
        let fetched = Arc::new(Canned(Mutex::new(vec![])));
        let wikis = crate::wiki::Wikis::new(wf.world.wikis.clone(), fetched.clone());
        let r = Resolver::new(gw, String::new(), String::new(), CallContext::default())
            .with_mechanics(&wf)
            .with_wikis(Arc::new(wikis));
        let res = r
            .resolve(
                &world(),
                &"square".into(),
                WorldTime(0),
                &[Submitted {
                    actor: "mara".into(),
                    intent: Intent::Act {
                        description: "burn iron and pull the latch".into(),
                    },
                }],
                &[],
                &[],
                &[],
            )
            .await
            .unwrap();
        let reqs = requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(
            reqs[0].1.contains("any use of metal magic"),
            "{}",
            reqs[0].1
        );
        // The reviewer starts fresh, without the option to escalate again.
        assert_eq!(
            reqs[1].0,
            ["resolve", "inspect", "wiki_search", "wiki_page"]
        );
        assert!(
            reqs[1]
                .1
                .contains("escalated to you for careful review: Mara uses Allomancy"),
            "{}",
            reqs[1].1
        );
        assert!(
            reqs[2].1.contains("Iron lets an Allomancer pull"),
            "{}",
            reqs[2].1
        );
        assert!(
            reqs[2]
                .1
                .contains("Iron lets a Lurcher pull on metals within about ten paces."),
            "{}",
            reqs[2].1
        );
        assert_eq!(fetched.0.lock().unwrap().len(), 2);
        assert_eq!(res.reviewed.as_ref().unwrap().0, "Mara uses Allomancy");
        assert_eq!(res.rulings[0].2, ["Coppermind: Iron"]);
        assert_eq!(res.effects.len(), 1);
    }
}
