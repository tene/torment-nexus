//! Time travel (design §4.4): a traveller who would die goes back to the start
//! of the story or their latest save point instead, and one with save points
//! can make them and go back on purpose.
//!
//! Going back forks the world at the earlier moment and carries on in the new
//! branch; the abandoned timeline is paused, not lost. The traveller keeps
//! their memories of it, their save points and their count of returns, and
//! (if the world says so) their progress. Places explored in the abandoned
//! timeline are kept: they were always there, just not yet visited.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tn_core::{BranchId, Entity, EntityId, EntityKind, Event, EventKind, Source, StateOp};
use tn_core::{LoreFact, WorldState, WorldTime};
use tn_llm::ToolDef;

/// Set by the referee when a character dies.
pub const DEAD: &str = "dead";
/// On a traveller: `{"saves": n, "on_death": "start"}`.
pub const TIME_TRAVEL: &str = "time_travel";
/// A traveller's save points, oldest first.
pub const SAVES: &str = "saves";
/// How many times a traveller has gone back.
pub const RETURNS: &str = "time_returns";
/// How many save points a traveller has ever made, for their ids.
pub const SAVES_MADE: &str = "saves_made";

/// Props a traveller keeps across a return when the world keeps progress.
pub const PROGRESS: &[&str] = &[
    crate::watchers::XP,
    crate::watchers::EARNED,
    crate::watchers::ACHIEVEMENTS,
    crate::watchers::QUESTS,
    crate::choices::CHOICES,
    crate::choices::CHOSEN,
    crate::choices::PERKS,
    crate::choices::SKILLS,
    crate::choices::LEVEL,
    crate::choices::RULES,
    "skill_points",
    "sheet",
];

/// A moment a traveller can go back to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavePoint {
    pub id: String,
    pub label: String,
    pub branch: BranchId,
    /// The last event before the save, in `branch`.
    pub seq: u64,
    pub time: WorldTime,
}

pub fn is_dead(e: &Entity) -> bool {
    e.props.get(DEAD).and_then(Value::as_bool) == Some(true)
}

/// Whether `e` can travel in time at all.
pub fn is_traveller(e: &Entity) -> bool {
    e.props.get(TIME_TRAVEL).is_some_and(Value::is_object)
}

/// How many save points `e` can hold.
pub fn slots(e: &Entity) -> usize {
    e.props
        .get(TIME_TRAVEL)
        .and_then(|t| t.get("saves"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

pub fn saves(e: &Entity) -> Vec<SavePoint> {
    e.props
        .get(SAVES)
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

pub fn returns(e: &Entity) -> u64 {
    e.props.get(RETURNS).and_then(Value::as_u64).unwrap_or(0)
}

/// The ops that add a save point, replacing the oldest when all are used.
pub fn add_save(
    e: &Entity,
    label: &str,
    branch: BranchId,
    seq: u64,
    time: WorldTime,
) -> Vec<StateOp> {
    let made = e.props.get(SAVES_MADE).and_then(Value::as_u64).unwrap_or(0) + 1;
    let mut all = saves(e);
    all.push(SavePoint {
        id: format!("save-{made}"),
        label: if label.trim().is_empty() {
            format!("Save {made}")
        } else {
            label.trim().to_owned()
        },
        branch,
        seq,
        time,
    });
    let skip = all.len().saturating_sub(slots(e).max(1));
    let all: Vec<SavePoint> = all.into_iter().skip(skip).collect();
    vec![
        StateOp::SetProp {
            entity: e.id.clone(),
            key: SAVES.into(),
            value: json!(all),
        },
        StateOp::SetProp {
            entity: e.id.clone(),
            key: SAVES_MADE.into(),
            value: json!(made),
        },
    ]
}

/// The save tools, for a traveller who can hold save points.
pub fn tools(e: &Entity) -> Vec<ToolDef> {
    if slots(e) == 0 {
        return vec![];
    }
    let s = |d: &str| json!({"type": "string", "description": d});
    vec![
        ToolDef {
            name: "save_point".into(),
            description: "Fix this moment in your mind as a save point you can come back to later. Takes a moment; \
                          nobody else notices. When all your save points are used, the oldest is forgotten."
                .into(),
            input_schema: json!({"type": "object", "properties": {"label": s("A short name to remember it by.")}, "required": []}),
        },
        ToolDef {
            name: "return_to_save".into(),
            description: "Go back in time to one of your save points. Everything since then is undone for everyone \
                          but you: you keep your memories."
                .into(),
            input_schema: json!({"type": "object", "properties": {"save": s("The save point's id, in brackets.")}, "required": ["save"]}),
        },
    ]
}

/// What a traveller knows about their own power, for their prompt.
pub fn describe(e: &Entity) -> String {
    if !is_traveller(e) {
        return String::new();
    }
    let mut out = String::new();
    let n = returns(e);
    if n > 0 {
        out.push_str(&format!(
            "\n\nYou have gone back in time {n} time{}. Nobody else remembers what you remember.",
            if n == 1 { "" } else { "s" }
        ));
    }
    let slots = slots(e);
    if slots > 0 {
        let saves = saves(e);
        if saves.is_empty() {
            out.push_str(&format!(
                "\n\nYou can hold {slots} save point{} (save_point) and go back to one (return_to_save). You have none yet.",
                if slots == 1 { "" } else { "s" }
            ));
        } else {
            let list: Vec<String> = saves
                .iter()
                .map(|s| format!("[{}] {} ({})", s.id, s.label, s.time))
                .collect();
            out.push_str(&format!(
                "\n\nYour save points (of {slots}; return_to_save goes back to one):\n- {}",
                list.join("\n- ")
            ));
        }
    }
    out
}

/// Ops (and lore) that rebuild, on top of `state`, the places the
/// worldbuilder and cartographer made in `events`. Only geography carries
/// over: new places, regions, ways and what was made inside them. Anything
/// that no longer applies is dropped.
pub fn replay_places(events: &[Event], state: &WorldState) -> (Vec<StateOp>, Vec<LoreFact>) {
    let mut trial = state.clone();
    let mut made: BTreeSet<EntityId> = BTreeSet::new();
    let mut ops = Vec::new();
    let mut lore = Vec::new();
    let geography = |s: &WorldState, id: &EntityId| {
        s.get(id).is_some_and(|e| {
            matches!(
                e.kind,
                EntityKind::Location | EntityKind::Region | EntityKind::Exit
            )
        })
    };
    for ev in events {
        if !matches!(ev.source, Source::Worldbuilder { .. }) {
            continue;
        }
        match &ev.kind {
            EventKind::StateChange(changes) => {
                for op in changes {
                    let keep = match op {
                        StateOp::Create { .. } | StateOp::Link { .. } => true,
                        StateOp::SetProp { entity, key, .. } => {
                            key != crate::worldbuild::FOLDED_SEQ
                                && (made.contains(entity) || geography(&trial, entity))
                        }
                        StateOp::Rename { entity, .. } => {
                            made.contains(entity) || geography(&trial, entity)
                        }
                        StateOp::MoveTo { entity, .. } => made.contains(entity),
                        StateOp::Equip { character, .. } | StateOp::Unequip { character, .. } => {
                            made.contains(character)
                        }
                        StateOp::Destroy { .. } => false,
                    };
                    if keep && trial.apply(op).is_ok() {
                        if let StateOp::Create { id, .. } = op {
                            made.insert(id.clone());
                        }
                        ops.push(op.clone());
                    }
                }
            }
            EventKind::LoreFact(f) => lore.push(f.clone()),
            _ => {}
        }
    }
    (ops, lore)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tn_core::{ExitTarget, Props, Visibility};

    fn ev(seq: u64, kind: EventKind, source: Source) -> Event {
        Event {
            id: tn_core::EventId::new(),
            branch: BranchId::new(),
            seq,
            world_time: WorldTime::EPOCH,
            location: None,
            actor: None,
            kind,
            visibility: Visibility::System,
            caused_by: None,
            source,
            created_at_ms: 0,
        }
    }

    #[test]
    fn only_new_geography_replays() {
        let mut start = WorldState::new();
        start
            .apply_all(&[
                StateOp::Create {
                    id: "gate".into(),
                    kind: EntityKind::Location,
                    name: "Gate".into(),
                    container: None,
                    props: Props::new(),
                },
                StateOp::Create {
                    id: "road".into(),
                    kind: EntityKind::Exit,
                    name: "road".into(),
                    container: Some("gate".into()),
                    props: Props::new(),
                },
                StateOp::Create {
                    id: "ash".into(),
                    kind: EntityKind::Character,
                    name: "Ash".into(),
                    container: Some("gate".into()),
                    props: Props::new(),
                },
            ])
            .unwrap();
        let wb = Source::Worldbuilder { call: None };
        let events = vec![
            ev(
                5,
                EventKind::StateChange(vec![
                    StateOp::Create {
                        id: "mill".into(),
                        kind: EntityKind::Location,
                        name: "Mill".into(),
                        container: None,
                        props: Props::new(),
                    },
                    StateOp::Create {
                        id: "miller".into(),
                        kind: EntityKind::Character,
                        name: "Miller".into(),
                        container: Some("mill".into()),
                        props: Props::new(),
                    },
                    StateOp::Link {
                        exit: "road".into(),
                        from: "gate".into(),
                        to: ExitTarget::Location { id: "mill".into() },
                    },
                ]),
                wb.clone(),
            ),
            // Placing a newcomer moves someone who already existed: not geography.
            ev(
                6,
                EventKind::StateChange(vec![StateOp::MoveTo {
                    entity: "ash".into(),
                    container: "mill".into(),
                }]),
                wb.clone(),
            ),
            // Someone else's change.
            ev(
                7,
                EventKind::StateChange(vec![StateOp::Destroy {
                    entity: "miller".into(),
                }]),
                Source::Resolver { call: None },
            ),
            ev(
                8,
                EventKind::LoreFact(LoreFact {
                    text: "The mill grinds at night.".into(),
                    subjects: vec![],
                    location: Some("mill".into()),
                    region: None,
                    tags: vec![],
                }),
                wb,
            ),
        ];
        let (ops, lore) = replay_places(&events, &start);
        let mut after = start.clone();
        after.apply_all(&ops).unwrap();
        assert!(after.get(&"miller".into()).is_some());
        assert_eq!(after.location_of(&"ash".into()), Some(&"gate".into()));
        assert_eq!(
            after.get(&"road".into()).unwrap().target,
            Some(ExitTarget::Location { id: "mill".into() })
        );
        assert_eq!(lore.len(), 1);
        // Replaying again adds nothing new.
        let (again, _) = replay_places(&events, &after);
        assert!(
            again.iter().all(|op| !matches!(op, StateOp::Create { .. })),
            "{again:?}"
        );
    }

    #[test]
    fn saves_keep_the_newest() {
        let mut e = Entity {
            id: "ash".into(),
            kind: EntityKind::Character,
            name: "Ash".into(),
            container: None,
            equipped: Default::default(),
            target: None,
            props: Props::new(),
        };
        e.props.insert(TIME_TRAVEL.into(), json!({"saves": 2}));
        let b = BranchId::new();
        for i in 0..3 {
            let mut s = WorldState::new();
            s.apply(&StateOp::Create {
                id: e.id.clone(),
                kind: e.kind,
                name: e.name.clone(),
                container: None,
                props: e.props.clone(),
            })
            .unwrap();
            s.apply_all(&add_save(&e, "", b, i, WorldTime::EPOCH))
                .unwrap();
            e = s.get(&e.id).unwrap().clone();
        }
        let ids: Vec<String> = saves(&e).into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["save-2", "save-3"]);
        assert!(describe(&e).contains("[save-3] Save 3"));
    }
}
