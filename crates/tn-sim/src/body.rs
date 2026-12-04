//! Bodies that wear down: injury, hunger, fatigue and sleep.
//!
//! Each is a level prop on a character, set by the referee when something
//! happens (a wound, a meal, a night's sleep) and moved along by the world
//! clock:
//!
//! - `injury`: 0 unhurt, 1 bruised, 2 wounded, 3 badly wounded, 4 dying.
//!   Levels 1-3 heal one a day; dying waits on the referee. `wounds` says what
//!   the injuries are.
//! - `hunger`: 0 fed, 1 peckish, 2 hungry, 3 starving. One level every eight
//!   hours awake, sixteen asleep.
//! - `fatigue`: 0 rested, 1 tired, 2 exhausted, 3 about to collapse. One level
//!   every ten hours awake; asleep, one level better every two hours.
//! - `asleep`: true while sleeping. Sleepers perceive only what would wake
//!   them, and wake on their own once rested.
//!
//! `body_clock` remembers when each level last changed, so that the world
//! advances them only by time that has passed, and a level the referee sets
//! starts its clock afresh. Hunger and fatigue only apply when the world's
//! `needs` is on.

use serde_json::{Value, json};
use tn_core::{Entity, StateOp, WorldDuration, WorldTime};

pub const INJURY: &str = "injury";
pub const WOUNDS: &str = "wounds";
pub const HUNGER: &str = "hunger";
pub const FATIGUE: &str = "fatigue";
pub const ASLEEP: &str = "asleep";
pub const BODY_CLOCK: &str = "body_clock";

const INJURY_WORDS: [&str; 5] = ["unhurt", "bruised", "wounded", "badly wounded", "dying"];
const HUNGER_WORDS: [&str; 4] = ["fed", "peckish", "hungry", "starving"];
const FATIGUE_WORDS: [&str; 4] = ["rested", "tired", "exhausted", "about to collapse"];

pub fn level(e: &Entity, key: &str) -> i64 {
    let max = if key == INJURY { 4 } else { 3 };
    e.props
        .get(key)
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .clamp(0, max)
}

pub fn is_asleep(e: &Entity) -> bool {
    e.props
        .get(ASLEEP)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn wounds(e: &Entity) -> Option<String> {
    match e.props.get(WOUNDS)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Array(a) => {
            let parts: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            (!parts.is_empty()).then(|| parts.join("; "))
        }
        _ => None,
    }
}

/// How a character's body feels to them, for their own prompt, or None if
/// all is well.
pub fn feeling(e: &Entity) -> Option<String> {
    let mut parts = Vec::new();
    let injury = level(e, INJURY);
    if injury > 0 {
        let mut p = INJURY_WORDS[injury as usize].to_owned();
        if let Some(w) = wounds(e) {
            p.push_str(&format!(" ({w})"));
        }
        parts.push(p);
    }
    let hunger = level(e, HUNGER);
    if hunger > 0 {
        parts.push(HUNGER_WORDS[hunger as usize].to_owned());
    }
    let fatigue = level(e, FATIGUE);
    if fatigue > 0 {
        parts.push(FATIGUE_WORDS[fatigue as usize].to_owned());
    }
    if is_asleep(e) {
        parts.push("asleep".to_owned());
    }
    (!parts.is_empty()).then(|| format!("Your body: you are {}.", parts.join(", ")))
}

/// What others can see of a character's state at a glance: "asleep",
/// "wounded", "dying", "swaying on their feet".
pub fn visible(e: &Entity) -> Vec<&'static str> {
    let mut out = Vec::new();
    if is_asleep(e) {
        out.push("asleep");
    }
    match level(e, INJURY) {
        2 => out.push("wounded"),
        3 => out.push("badly wounded"),
        4 => out.push("dying"),
        _ => {}
    }
    if level(e, FATIGUE) >= 3 && !is_asleep(e) {
        out.push("swaying on their feet");
    }
    out
}

/// How a level moves with time: one step every `every`, up or down, to `limit`.
struct Rate {
    every: WorldDuration,
    up: bool,
    limit: i64,
}

fn rate(key: &str, level: i64, asleep: bool) -> Option<Rate> {
    let h = WorldDuration::hours;
    match key {
        HUNGER => Some(Rate {
            every: if asleep { h(16) } else { h(8) },
            up: true,
            limit: 3,
        }),
        FATIGUE if asleep => Some(Rate {
            every: h(2),
            up: false,
            limit: 0,
        }),
        FATIGUE => Some(Rate {
            every: h(10),
            up: true,
            limit: 3,
        }),
        INJURY if (1..=3).contains(&level) => Some(Rate {
            every: h(24),
            up: false,
            limit: 0,
        }),
        _ => None,
    }
}

/// The changes time has made to a character's body by `now`. `needs` turns
/// hunger and fatigue on.
pub fn advance(e: &Entity, now: WorldTime, needs: bool) -> Vec<StateOp> {
    let asleep = is_asleep(e);
    let old_clock = e
        .props
        .get(BODY_CLOCK)
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut clock = old_clock.clone();
    let mut ops = Vec::new();
    let keys: &[&str] = if needs {
        &[INJURY, HUNGER, FATIGUE]
    } else {
        &[INJURY]
    };
    for key in keys {
        let current = level(e, key);
        let entry = &old_clock[*key];
        let at = entry["at"].as_i64().map(WorldTime);
        let same = entry["level"].as_i64() == Some(current)
            && entry["asleep"].as_bool().unwrap_or(false) == asleep;
        let Some(r) = rate(key, current, asleep) else {
            // Nothing moves this level now; remember it so a later change
            // starts from here.
            if !same && (current > 0 || entry.is_object()) {
                clock[*key] = json!({"at": now.millis(), "level": current, "asleep": asleep});
            }
            continue;
        };
        let Some(at) = at.filter(|_| same) else {
            // New, or set by someone else since: its clock starts now.
            clock[*key] = json!({"at": now.millis(), "level": current, "asleep": asleep});
            continue;
        };
        let steps = ((now - at).0 / r.every.0.max(1)).max(0);
        if steps == 0 {
            continue;
        }
        let next = if r.up {
            (current + steps).min(r.limit)
        } else {
            (current - steps).max(r.limit)
        };
        let moved_to = if next == r.limit {
            now
        } else {
            WorldTime(at.0 + steps * r.every.0)
        };
        clock[*key] = json!({"at": moved_to.millis(), "level": next, "asleep": asleep});
        if next != current {
            ops.push(StateOp::SetProp {
                entity: e.id.clone(),
                key: (*key).into(),
                value: json!(next),
            });
        }
    }
    if clock != old_clock {
        ops.push(StateOp::SetProp {
            entity: e.id.clone(),
            key: BODY_CLOCK.into(),
            value: clock,
        });
    }
    ops
}

/// How long someone just fallen asleep sleeps if undisturbed: two hours per
/// level of fatigue, at least one hour.
pub fn sleep_for(e: &Entity) -> WorldDuration {
    WorldDuration::hours((2 * level(e, FATIGUE)).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tn_core::{EntityKind, WorldState};

    fn person(props: Value) -> WorldState {
        let mut s = WorldState::new();
        s.apply_all(&[StateOp::Create {
            id: "ivy".into(),
            kind: EntityKind::Character,
            name: "Ivy".into(),
            container: None,
            props: props
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect(),
        }])
        .unwrap();
        s
    }

    fn after(s: &mut WorldState, t: WorldTime, needs: bool) {
        let e = s.get(&"ivy".into()).unwrap().clone();
        let ops = advance(&e, t, needs);
        s.apply_all(&ops).unwrap();
    }

    fn lv(s: &WorldState, k: &str) -> i64 {
        level(s.get(&"ivy".into()).unwrap(), k)
    }

    #[test]
    fn time_wears_bodies_down_and_heals_them() {
        let t = |h: i64| WorldTime::EPOCH + WorldDuration::hours(h);
        let mut s = person(json!({"injury": 2, "wounds": "a cut across the forearm"}));
        after(&mut s, t(0), true); // clocks start
        assert_eq!((lv(&s, HUNGER), lv(&s, FATIGUE), lv(&s, INJURY)), (0, 0, 2));
        after(&mut s, t(9), true);
        assert_eq!((lv(&s, HUNGER), lv(&s, FATIGUE)), (1, 0));
        after(&mut s, t(21), true);
        assert_eq!((lv(&s, HUNGER), lv(&s, FATIGUE)), (2, 2));
        let e = s.get(&"ivy".into()).unwrap();
        assert_eq!(
            feeling(e).unwrap(),
            "Your body: you are wounded (a cut across the forearm), hungry, exhausted."
        );
        assert_eq!(visible(e), ["wounded"]);
        after(&mut s, t(25), true);
        assert_eq!(lv(&s, INJURY), 1, "a day heals a level");

        // A meal resets hunger and its clock; sleep brings fatigue down.
        s.apply_all(&[
            StateOp::SetProp {
                entity: "ivy".into(),
                key: HUNGER.into(),
                value: json!(0),
            },
            StateOp::SetProp {
                entity: "ivy".into(),
                key: ASLEEP.into(),
                value: json!(true),
            },
        ])
        .unwrap();
        after(&mut s, t(26), true);
        assert_eq!(lv(&s, HUNGER), 0, "the clock restarts at the meal");
        assert_eq!(
            sleep_for(s.get(&"ivy".into()).unwrap()),
            WorldDuration::hours(4)
        );
        after(&mut s, t(30), true);
        assert_eq!((lv(&s, HUNGER), lv(&s, FATIGUE)), (0, 0));

        // Without needs, only wounds change.
        let mut s = person(json!({"injury": 4}));
        after(&mut s, t(0), false);
        after(&mut s, t(100), false);
        assert_eq!(
            (lv(&s, HUNGER), lv(&s, INJURY)),
            (0, 4),
            "dying waits on the referee"
        );
        let e = s.get(&"ivy".into()).unwrap();
        assert!(advance(e, t(200), false).is_empty(), "nothing to write");
    }
}
