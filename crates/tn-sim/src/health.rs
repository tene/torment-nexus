//! A branch's health at a glance, for whoever is running it: who is stuck
//! repeating themselves, whose actions keep failing, who has gone quiet, and
//! what the model calls cost and how many failed, by role.

use std::collections::BTreeMap;

use serde::Serialize;
use tn_core::{BranchId, EntityId, EntityKind, EventKind, WorldTime};
use tn_store::{EventQuery, Store};

use crate::describe::name_of;
use crate::loops;

/// How far back "recent" failures look.
const RECENT: usize = 10;
/// World time without acting before someone counts as idle.
const IDLE_MS: i64 = 2 * 60 * 60 * 1000;

#[derive(Clone, Debug, Serialize)]
pub struct Health {
    pub branch: String,
    pub label: String,
    pub paused: bool,
    pub head_seq: u64,
    pub now: WorldTime,
    pub characters: Vec<Character>,
    pub roles: Vec<Role>,
    /// The problems worth a look, most pressing first.
    pub flags: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Character {
    pub id: String,
    pub name: String,
    pub location: Option<String>,
    pub dead: bool,
    pub actions: usize,
    pub last_action: Option<String>,
    pub last_action_at: Option<WorldTime>,
    /// How many times in a row the last action was repeated.
    pub streak: usize,
    pub recent_failures: usize,
    pub recent_outcomes: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Role {
    pub role: String,
    pub calls: u64,
    pub failed: u64,
    pub usd: f64,
}

fn ago(ms: i64) -> String {
    let m = ms / 60_000;
    if m < 60 {
        format!("{m} min")
    } else {
        format!("{}h {:02}m", m / 60, m % 60)
    }
}

pub async fn report(store: &Store, branch: BranchId) -> Result<Health, tn_store::StoreError> {
    let b = store.branch(branch).await?;
    let (head_seq, state) = store.head_state(branch).await?;
    let events = store.events(branch, &EventQuery::default()).await?;
    let now = events.last().map(|e| e.world_time).unwrap_or_default();

    let mut done: BTreeMap<EntityId, Vec<(WorldTime, Option<loops::Done>)>> = BTreeMap::new();
    let mut outcomes: BTreeMap<EntityId, Vec<bool>> = BTreeMap::new();
    for ev in &events {
        let Some(actor) = &ev.actor else { continue };
        match &ev.kind {
            EventKind::Intent(i) => done
                .entry(actor.clone())
                .or_default()
                .push((ev.world_time, loops::done(i))),
            EventKind::Outcome { summary, .. } => outcomes.entry(actor.clone()).or_default().push(
                summary.contains(" failed: ")
                    || summary.contains(" (failure): ")
                    || summary.ends_with("; no ruling"),
            ),
            _ => {}
        }
    }

    let mut flags: Vec<(u8, String)> = Vec::new();
    let mut characters = Vec::new();
    for c in state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character)
    {
        let acts = done.get(&c.id).map(Vec::as_slice).unwrap_or_default();
        let history: Vec<loops::Done> = acts
            .iter()
            .rev()
            .map_while(|(_, d)| d.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let streak = loops::streak(&history);
        let recent: Vec<bool> = outcomes
            .get(&c.id)
            .map(|o| o.iter().rev().take(RECENT).copied().collect())
            .unwrap_or_default();
        let failures = recent.iter().filter(|f| **f).count();
        let dead = crate::timetravel::is_dead(c);
        let last_at = acts.last().map(|(t, _)| *t);
        let name = c.name.clone();
        if let Some((d, n)) = streak
            && n >= if d.look { 2 } else { 3 }
        {
            flags.push((
                0,
                format!("{name} [{}] has {} {n} times in a row", c.id, d.what),
            ));
        }
        if recent.len() >= 4 && failures * 2 >= recent.len() {
            flags.push((
                1,
                format!(
                    "{name} [{}]: {failures} of their last {} actions failed",
                    c.id,
                    recent.len()
                ),
            ));
        }
        if !dead {
            match last_at {
                Some(t) if now.millis() - t.millis() > IDLE_MS => flags.push((
                    2,
                    format!(
                        "{name} [{}] hasn't acted for {} of world time",
                        c.id,
                        ago(now.millis() - t.millis())
                    ),
                )),
                None if events.len() > 1 && now.millis() > IDLE_MS => {
                    flags.push((2, format!("{name} [{}] has never acted", c.id)))
                }
                _ => {}
            }
        }
        characters.push(Character {
            id: c.id.to_string(),
            name,
            location: state.location_of(&c.id).map(|l| name_of(&state, l)),
            dead,
            actions: acts.len(),
            last_action: acts
                .last()
                .and_then(|(_, d)| d.as_ref().map(|d| d.what.clone())),
            last_action_at: last_at,
            streak: streak.map(|(_, n)| n).unwrap_or(0),
            recent_failures: failures,
            recent_outcomes: recent.len(),
        });
    }

    let roles: Vec<Role> = store
        .spend_by_role(&branch.to_string())
        .await?
        .into_iter()
        .map(|(role, calls, failed, usd)| Role {
            role,
            calls,
            failed,
            usd,
        })
        .collect();
    for r in &roles {
        if r.failed > 0 {
            flags.push((
                1,
                format!(
                    "{} of {} {} calls failed (see `tn calls`)",
                    r.failed, r.calls, r.role
                ),
            ));
        }
    }
    if b.paused {
        flags.push((3, "the branch is paused".into()));
    }
    flags.sort_by_key(|(p, _)| *p);
    Ok(Health {
        branch: b.id.to_string(),
        label: b.label,
        paused: b.paused,
        head_seq,
        now,
        characters,
        roles,
        flags: flags.into_iter().map(|(_, f)| f).collect(),
    })
}

impl Health {
    /// The report as plain text.
    pub fn render(&self) -> String {
        let mut out = format!(
            "Branch {} [{}]{}: {} events, world time {}\n",
            self.label,
            self.branch,
            if self.paused { " (paused)" } else { "" },
            self.head_seq,
            self.now
        );
        if self.flags.is_empty() {
            out.push_str("\nNothing looks wrong.\n");
        } else {
            out.push_str("\nWorth a look:\n");
            for f in &self.flags {
                out.push_str(&format!("- {f}\n"));
            }
        }
        out.push_str("\nCharacters:\n");
        for c in &self.characters {
            out.push_str(&format!(
                "- {} [{}]{} at {}: {} actions{}{}{}\n",
                c.name,
                c.id,
                if c.dead { " (dead)" } else { "" },
                c.location.as_deref().unwrap_or("(on the way)"),
                c.actions,
                c.last_action
                    .as_ref()
                    .map(|a| format!(", last {a}"))
                    .unwrap_or_default(),
                c.last_action_at
                    .map(|t| format!(" at {t}"))
                    .unwrap_or_default(),
                if c.recent_outcomes > 0 {
                    format!(
                        ", {}/{} recent failed",
                        c.recent_failures, c.recent_outcomes
                    )
                } else {
                    String::new()
                }
            ));
        }
        if !self.roles.is_empty() {
            out.push_str("\nModel calls by role:\n");
            let total: f64 = self.roles.iter().map(|r| r.usd).sum();
            for r in &self.roles {
                out.push_str(&format!(
                    "- {}: {} calls{}, ${:.4}\n",
                    r.role,
                    r.calls,
                    if r.failed > 0 {
                        format!(" ({} failed)", r.failed)
                    } else {
                        String::new()
                    },
                    r.usd
                ));
            }
            out.push_str(&format!("  total ${total:.4}\n"));
        }
        out
    }
}
