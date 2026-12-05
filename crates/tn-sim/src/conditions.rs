//! Temporary conditions on characters: drunk, drugged, hypnotized, under
//! someone's power. Each lasts until a time, until something in the world
//! holds, or until the referee rules it off.
//!
//! A character's `conditions` prop maps a condition's name to:
//!
//! - `effect`: what it does to them ("clumsy, loud, poor judgement"). They
//!   feel it, and the referee weighs it.
//! - `looks`: how it shows to others at a glance ("swaying, flushed"), if it
//!   does.
//! - `until`: the world time (ms) it wears off, if it does.
//! - `ends_when`: checks, any of which ends it: `{ apart_from = "regent" }`
//!   (no longer in the same place as them), `{ entity = "amulet", not_within =
//!   "ines" }` (the amulet is no longer on her), `{ at = "chapel" }` (she
//!   reaches the chapel), `{ entity = "x", within = "y" }`. `entity` defaults
//!   to the character.
//! - `ends_text`: what they notice when it ends; "You are no longer drunk."
//!   otherwise.
//!
//! The engine ends conditions as soon as they should, and tells the character.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tn_core::{Entity, EntityId, StateOp, WorldState, WorldTime};

pub const CONDITIONS: &str = "conditions";

/// One way a condition can end.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EndCheck {
    /// Whose position counts; the character by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    /// Ends when the entity is at this place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Ends when the entity is inside this (place, person or container).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// Ends when the entity is no longer inside this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_within: Option<String>,
    /// Ends when the character and this person are no longer in one place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apart_from: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Condition {
    #[serde(default)]
    pub effect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub looks: Option<String>,
    /// World time in ms; a "day 1, 14:00" string from a world file works too.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "time"
    )]
    pub until: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ends_when: Vec<EndCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_text: Option<String>,
}

fn time<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => tn_world::parse_when(&s).map(|secs| secs * 1000),
        _ => None,
    })
}

/// A character's conditions, by name.
pub fn of(e: &Entity) -> Vec<(String, Condition)> {
    e.props
        .get(CONDITIONS)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let c = match v {
                        Value::String(s) => Condition {
                            effect: s.clone(),
                            ..Default::default()
                        },
                        Value::Bool(true) => Condition::default(),
                        v => serde_json::from_value(v.clone()).ok()?,
                    };
                    Some((k.clone(), c))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The line for the character's own prompt, if they are under anything.
pub fn felt(e: &Entity) -> Option<String> {
    let cs = of(e);
    if cs.is_empty() {
        return None;
    }
    let parts: Vec<String> = cs
        .into_iter()
        .map(|(name, c)| {
            if c.effect.trim().is_empty() {
                name
            } else {
                format!("{name} ({})", c.effect.trim())
            }
        })
        .collect();
    Some(format!("You are under: {}.", parts.join("; ")))
}

/// How a character's conditions show to others.
pub fn visible(e: &Entity) -> Vec<String> {
    of(e)
        .into_iter()
        .filter_map(|(_, c)| c.looks.map(|l| l.trim().to_owned()))
        .filter(|l| !l.is_empty())
        .collect()
}

fn inside(state: &WorldState, entity: &EntityId, outer: &str) -> bool {
    let mut cur = state.get(entity).and_then(|e| e.container.clone());
    while let Some(c) = cur {
        if c.as_str() == outer {
            return true;
        }
        cur = state.get(&c).and_then(|e| e.container.clone());
    }
    false
}

fn check_holds(state: &WorldState, who: &EntityId, k: &EndCheck) -> bool {
    let entity: EntityId = k
        .entity
        .as_deref()
        .map(EntityId::from)
        .unwrap_or_else(|| who.clone());
    let mut any = false;
    let mut all = true;
    let mut test = |b: bool| {
        any = true;
        all &= b;
    };
    if let Some(at) = &k.at {
        test(state.location_of(&entity).map(EntityId::as_str) == Some(at.as_str()));
    }
    if let Some(w) = &k.within {
        test(inside(state, &entity, w));
    }
    if let Some(w) = &k.not_within {
        test(state.get(&entity).is_none() || !inside(state, &entity, w));
    }
    if let Some(p) = &k.apart_from {
        let other = EntityId::from(p.as_str());
        test(state.get(&other).is_none() || state.location_of(&other) != state.location_of(who));
    }
    any && all
}

/// Whether a condition is over now.
pub fn ended(state: &WorldState, who: &EntityId, c: &Condition, now: WorldTime) -> bool {
    c.until.is_some_and(|t| t <= now.millis())
        || c.ends_when.iter().any(|k| check_holds(state, who, k))
}

/// For each character with conditions now over: the op that removes them and
/// what the character notices.
pub fn expired(state: &WorldState, now: WorldTime) -> Vec<(EntityId, StateOp, Vec<String>)> {
    let mut out = Vec::new();
    for e in state.entities.values() {
        let cs = of(e);
        if cs.is_empty() {
            continue;
        }
        let (gone, kept): (Vec<_>, Vec<_>) = cs
            .into_iter()
            .partition(|(_, c)| ended(state, &e.id, c, now));
        if gone.is_empty() {
            continue;
        }
        let Some(Value::Object(all)) = e.props.get(CONDITIONS) else {
            continue;
        };
        let kept: Map<String, Value> = all
            .iter()
            .filter(|(k, _)| kept.iter().any(|(n, _)| n == *k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let texts = gone
            .into_iter()
            .map(|(name, c)| {
                c.ends_text
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| format!("You are no longer {name}."))
            })
            .collect();
        out.push((
            e.id.clone(),
            StateOp::SetProp {
                entity: e.id.clone(),
                key: CONDITIONS.into(),
                value: if kept.is_empty() {
                    Value::Null
                } else {
                    Value::Object(kept)
                },
            },
            texts,
        ));
    }
    out
}

/// When the next condition wears off by time.
pub fn next_end(state: &WorldState) -> Option<WorldTime> {
    state
        .entities
        .values()
        .flat_map(of)
        .filter_map(|(_, c)| c.until)
        .min()
        .map(WorldTime)
}

/// The op that puts `who` under a condition (replacing one of the same
/// name), or lifts it when `c` is None.
pub fn set(
    state: &WorldState,
    who: &EntityId,
    name: &str,
    c: Option<&Condition>,
) -> Option<StateOp> {
    let e = state.get(who)?;
    let mut all = e
        .props
        .get(CONDITIONS)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match c {
        Some(c) => {
            all.insert(name.trim().to_owned(), json!(c));
        }
        None => {
            all.remove(name.trim())?;
        }
    }
    Some(StateOp::SetProp {
        entity: who.clone(),
        key: CONDITIONS.into(),
        value: if all.is_empty() {
            Value::Null
        } else {
            Value::Object(all)
        },
    })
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
    fn conditions_are_felt_seen_and_end() {
        let mut s = world(); // mara and wren in the square, tobin in the tavern
        let mara = EntityId::from("mara");
        let drunk = Condition {
            effect: "clumsy and loud".into(),
            looks: Some("swaying, flushed".into()),
            until: Some(3_600_000),
            ..Default::default()
        };
        let held = Condition {
            effect: "your body obeys Wren, not you".into(),
            ends_when: vec![EndCheck {
                apart_from: Some("wren".into()),
                ..Default::default()
            }],
            ends_text: Some("Your limbs are your own again.".into()),
            ..Default::default()
        };
        let op = set(&s, &mara, "drunk", Some(&drunk)).unwrap();
        s.apply_all(&[op]).unwrap();
        let op = set(&s, &mara, "controlled", Some(&held)).unwrap();
        s.apply_all(&[op]).unwrap();
        let m = s.get(&mara).unwrap();
        let f = felt(m).unwrap();
        assert!(
            f.contains("drunk (clumsy and loud)") && f.contains("controlled ("),
            "{f}"
        );
        assert_eq!(visible(m), ["swaying, flushed"]);
        assert_eq!(next_end(&s), Some(WorldTime(3_600_000)));
        assert!(expired(&s, WorldTime(1000)).is_empty(), "nothing over yet");

        // Wren walks off: control ends, drink stays.
        s.apply_all(&[StateOp::MoveTo {
            entity: "wren".into(),
            container: "tavern".into(),
        }])
        .unwrap();
        let ex = expired(&s, WorldTime(1000));
        assert_eq!(ex.len(), 1);
        assert_eq!(ex[0].2, ["Your limbs are your own again."]);
        s.apply_all(&[ex[0].1.clone()]).unwrap();
        assert_eq!(of(s.get(&mara).unwrap()).len(), 1);

        // An hour on, sober.
        let ex = expired(&s, WorldTime(3_600_000));
        assert_eq!(ex[0].2, ["You are no longer drunk."]);
        s.apply_all(&[ex[0].1.clone()]).unwrap();
        assert!(!s.get(&mara).unwrap().props.contains_key(CONDITIONS));
    }

    #[test]
    fn world_files_can_use_clock_times_and_plain_text() {
        let c: Condition =
            serde_json::from_value(json!({"effect": "dazed", "until": "day 1, 01:00"})).unwrap();
        assert_eq!(c.until, Some(3_600_000));
        let mut s = world();
        s.apply_all(&[StateOp::SetProp {
            entity: "mara".into(),
            key: CONDITIONS.into(),
            value: json!({"hypnotized": "does whatever the Mesmer says"}),
        }])
        .unwrap();
        assert_eq!(
            felt(s.get(&"mara".into()).unwrap()).unwrap(),
            "You are under: hypnotized (does whatever the Mesmer says)."
        );
    }
}
