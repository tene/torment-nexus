//! Text rendering of the log for the terminal.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use tn_core::{Branch, BranchId, EntityId, Event, EventKind, Intent, MetaEvent, Volume, World};
use tn_store::Store;

/// Entity names, for printing ids readably.
#[derive(Clone, Default)]
pub struct Names(HashMap<EntityId, String>);

impl Names {
    pub async fn load(store: &Store, branch: BranchId) -> Result<Self> {
        let (_, state) = store.head_state(branch).await?;
        Ok(Self(
            state
                .entities
                .iter()
                .map(|(id, e)| (id.clone(), e.name.clone()))
                .collect(),
        ))
    }

    /// A character or other entity by id or (case-insensitive) name.
    pub fn find(&self, r: &str) -> Option<EntityId> {
        self.0
            .iter()
            .find(|(id, name)| id.as_str() == r || name.eq_ignore_ascii_case(r))
            .map(|(id, _)| id.clone())
    }

    pub fn of(&self, id: &EntityId) -> String {
        self.0.get(id).cloned().unwrap_or_else(|| id.to_string())
    }
}

pub async fn find_branch(
    store: &Store,
    world: &str,
    branch: Option<&str>,
) -> Result<(World, Branch)> {
    let worlds = store.worlds().await?;
    let matches: Vec<_> = worlds
        .into_iter()
        .filter(|w| w.id.to_string() == world || w.name == world)
        .collect();
    let w = match matches.as_slice() {
        [one] => one.clone(),
        [] => bail!("no world named {world:?} (see `tn worlds`)"),
        _ => bail!("several worlds are named {world:?}; use the id (see `tn worlds`)"),
    };
    let want = branch.unwrap_or("main");
    let b = store
        .branches(w.id)
        .await?
        .into_iter()
        .find(|b| b.id.to_string() == want || b.label == want)
        .with_context(|| format!("world {} has no branch {want:?}", w.name))?;
    Ok((w, b))
}

fn intent_text(i: &Intent, n: &Names) -> String {
    match i {
        Intent::Say { text, to, volume } => {
            let verb = match volume {
                Volume::Whisper => "whisper",
                Volume::Normal => "say",
                Volume::Shout => "shout",
            };
            let to = to
                .as_ref()
                .map(|t| format!(" to {}", n.of(t)))
                .unwrap_or_default();
            format!("{verb}{to}: \"{text}\"")
        }
        Intent::Look { at } => match at {
            Some(a) => format!("look at {a}"),
            None => "look around".into(),
        },
        Intent::Act { description } => format!("act: {description}"),
        Intent::Move { exit } => format!("go by {exit}"),
        Intent::Take { item } => format!("take {item}"),
        Intent::Drop { item } => format!("drop {item}"),
        Intent::Give { item, to } => format!("give {item} to {to}"),
        Intent::Use {
            item,
            target,
            description,
        } => format!(
            "use {item}{}{}",
            target
                .as_ref()
                .map(|t| format!(" on {t}"))
                .unwrap_or_default(),
            description
                .as_ref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        ),
        Intent::Equip { item, slot } => format!("equip {item} ({slot})"),
        Intent::Unequip { item } => format!("unequip {item}"),
        Intent::Wait { duration, until } => format!(
            "wait {}s{}",
            duration.0 / 1000,
            if *until == tn_core::WaitUntil::Disturbed {
                " unless disturbed"
            } else {
                ""
            }
        ),
        Intent::Message { channel, text } => format!("message {channel}: {text}"),
        Intent::Choose {
            choice,
            picks,
            points,
            ..
        } => format!("choose {choice}: {}", choice_picks(picks, points)),
        Intent::SavePoint { label } => format!("make a save point: {label}"),
        Intent::Return { save } => format!("return to save point {save}"),
    }
}

fn choice_picks(picks: &[String], points: &std::collections::BTreeMap<String, i64>) -> String {
    if points.is_empty() {
        picks.join(", ")
    } else {
        points
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One line for an event, or `None` for events hidden unless `all` is set.
pub fn event_line(ev: &Event, n: &Names, all: bool) -> Option<String> {
    let who = ev.actor.as_ref().map(|a| n.of(a)).unwrap_or_default();
    let body = match &ev.kind {
        EventKind::Speech {
            speaker,
            text,
            volume,
            to,
        } => {
            let verb = match volume {
                Volume::Whisper => "whispers",
                Volume::Normal => "says",
                Volume::Shout => "shouts",
            };
            let to = to
                .as_ref()
                .map(|t| format!(" to {}", n.of(t)))
                .unwrap_or_default();
            format!("{} {verb}{to}: \"{text}\"", n.of(speaker))
        }
        EventKind::Message { channel, text } => {
            format!("{who} sends to {}: \"{text}\"", n.of(channel))
        }
        EventKind::Outcome {
            summary,
            hidden_truth,
            ..
        } => match hidden_truth {
            Some(h) if all => format!("{summary}  [hidden: {h}]"),
            _ => summary.clone(),
        },
        EventKind::Meta(MetaEvent::ScenarioEnd { reason }) => {
            format!("*** Scenario ends: {reason}")
        }
        EventKind::Meta(MetaEvent::BudgetPause { reason, .. }) => {
            format!("*** Paused for budget: {reason}")
        }
        EventKind::Thought { text } if all => format!("  ({who} thinks: {text})"),
        EventKind::Note { title, body } if all => format!("  ({who} notes \"{title}\": {body})"),
        EventKind::Memory {
            text,
            summary: true,
            ..
        } if all => format!("  ({who} sums up their memories: {text})"),
        EventKind::Memory { text, .. } if all => format!("  ({who} remembers: {text})"),
        EventKind::Intent(i) if all => format!("  ({who} intends to {})", intent_text(i, n)),
        EventKind::LoreFact(f) if all => format!("  [lore: {}]", f.text),
        EventKind::DiceRoll { expr, reason, .. } if all => format!("  [roll: {reason}: {expr}]"),
        EventKind::Ruling {
            question, answer, ..
        } if all => format!("  [ruling: {question} {answer}]"),
        EventKind::StateChange(ops) if all => format!("  [state: {} change(s)]", ops.len()),
        _ => return None,
    };
    Some(format!("[{}] {body}", ev.world_time))
}

/// What one character experienced: perceptions and private records, interleaved.
pub async fn character_log(
    store: &Store,
    branch: BranchId,
    character: &str,
    n: &Names,
) -> Result<()> {
    let id: EntityId =
        n.0.iter()
            .find(|(id, name)| id.as_str() == character || name.eq_ignore_ascii_case(character))
            .map(|(id, _)| id.clone())
            .with_context(|| format!("no character {character:?}"))?;
    let p = store.perspective(branch, id, None).await?;
    let mut lines: Vec<(u64, u8, String)> = Vec::new();
    for x in p.perceptions(0).await? {
        lines.push((x.seq, 1, format!("[{}] {}", x.world_time, x.text)));
    }
    for e in p.private_events(0).await? {
        if let Some(l) = event_line(&e, n, true) {
            lines.push((e.seq, 0, l));
        }
    }
    lines.sort_by_key(|(s, o, _)| (*s, *o));
    for (_, _, l) in lines {
        println!("{l}");
    }
    Ok(())
}
