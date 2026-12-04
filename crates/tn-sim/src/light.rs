//! Light, time of day and weather.
//!
//! - A location's `light` prop ("bright", "dim" or "dark") says how lit it is:
//!   a windowless cellar is dark. Without it, a place is bright, unless it is
//!   `outdoors`, when the sky decides: day is bright, twilight dim, night dark.
//! - The engine keeps each outdoor place's `daylight` ("day", "twilight",
//!   "night") and `weather` props in step with the world clock (see
//!   [`sky_at`]), so all of it is ordinary state the referee can see and change.
//! - Anything `lit` (a lantern, a torch, a fire) in a dark place, and not shut
//!   away in a closed container, makes it dim.
//! - In the dark nobody sees anyone, unless they see in the dark
//!   (`sees_in_dark`, their own or something they wear) or the other person
//!   carries a light. The visibility rules ask [`dark_to`], so darkness hides
//!   people from speech, actions and listings the way hiding does.

use serde_json::Value;
use tn_core::{Entity, EntityId, EntityKind, WorldState, WorldTime};

pub const LIGHT: &str = "light";
pub const OUTDOORS: &str = "outdoors";
pub const DAYLIGHT: &str = "daylight";
pub const WEATHER: &str = "weather";
pub const LIT: &str = "lit";
pub const SEES_IN_DARK: &str = "sees_in_dark";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Light {
    Dark,
    Dim,
    Bright,
}

fn flag(e: &Entity, key: &str) -> bool {
    e.props.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn is_outdoors(place: &Entity) -> bool {
    flag(place, OUTDOORS)
}

/// The part of the day at `t`: "day" from 07:00 to 19:00, "twilight" for an
/// hour either side, otherwise "night".
pub fn daylight_at(t: WorldTime) -> &'static str {
    let hour = t.millis().rem_euclid(86_400_000) / 3_600_000;
    match hour {
        7..=18 => "day",
        6 | 19 => "twilight",
        _ => "night",
    }
}

/// The weather at `t` from the world's list: each six-hour stretch picks one,
/// the same way every time, so branches and reruns agree. None for no list.
pub fn weather_at(t: WorldTime, kinds: &[String]) -> Option<String> {
    if kinds.is_empty() {
        return None;
    }
    let block = t.millis().div_euclid(6 * 3_600_000) as u64;
    // A small mix so neighbouring blocks don't just step through the list.
    let mut h = block.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 29;
    Some(kinds[(h % kinds.len() as u64) as usize].clone())
}

/// What the sky over an outdoor place should be at `t`: (daylight, weather).
pub fn sky_at(t: WorldTime, kinds: &[String]) -> (&'static str, Option<String>) {
    (daylight_at(t), weather_at(t, kinds))
}

/// Whether something lit is at `loc`, out in the open or carried, and not shut
/// inside a closed container.
pub fn has_light_source(state: &WorldState, loc: &EntityId) -> bool {
    fn walk(state: &WorldState, id: &EntityId) -> bool {
        state.contents(id).any(|e| {
            (e.kind == EntityKind::Item && flag(e, LIT))
                || (e.kind != EntityKind::Exit && !flag(e, "closed") && walk(state, &e.id))
        })
    }
    walk(state, loc)
}

/// How lit a place is now.
pub fn light_at(state: &WorldState, loc: &EntityId) -> Light {
    let Some(place) = state.get(loc) else {
        return Light::Bright;
    };
    let base = match place.prop_str(LIGHT).map(|l| l.trim().to_lowercase()) {
        Some(l) if l == "dark" => Light::Dark,
        Some(l) if l == "dim" => Light::Dim,
        Some(l) if l == "bright" => Light::Bright,
        _ if is_outdoors(place) => match place.prop_str(DAYLIGHT) {
            Some("night") => Light::Dark,
            Some("twilight") => Light::Dim,
            _ => Light::Bright,
        },
        _ => Light::Bright,
    };
    if base == Light::Dark && has_light_source(state, loc) {
        Light::Dim
    } else {
        base
    }
}

/// Whether `who` sees in the dark, by nature or by something they wear.
pub fn sees_in_dark(state: &WorldState, who: &Entity) -> bool {
    flag(who, SEES_IN_DARK)
        || who
            .equipped
            .values()
            .filter_map(|i| state.get(i))
            .any(|i| flag(i, SEES_IN_DARK))
}

/// Whether `who` carries something lit.
pub fn carries_light(state: &WorldState, who: &EntityId) -> bool {
    state.contents(who).any(|i| flag(i, LIT))
}

/// Whether darkness keeps `observer` from seeing `subject`: the subject is
/// somewhere dark, carries no light, and the observer can't see in the dark.
pub fn dark_to(state: &WorldState, observer: &EntityId, subject: &EntityId) -> bool {
    let Some(loc) = state.location_of(subject) else {
        return false;
    };
    light_at(state, loc) == Light::Dark
        && !carries_light(state, subject)
        && !state.get(observer).is_some_and(|o| sees_in_dark(state, o))
}

/// Whether it is too dark where `who` is for them to see their surroundings.
pub fn too_dark_for(state: &WorldState, who: &EntityId) -> bool {
    state.location_of(who).is_some_and(|loc| {
        light_at(state, loc) == Light::Dark
            && !state.get(who).is_some_and(|w| sees_in_dark(state, w))
    })
}

/// A line about the light and sky for someone looking around, or "".
pub fn sky_line(state: &WorldState, loc: &EntityId) -> String {
    let Some(place) = state.get(loc) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if is_outdoors(place) {
        match place.prop_str(DAYLIGHT) {
            Some("night") => parts.push("It is night.".to_owned()),
            Some("twilight") => parts.push("It is twilight.".to_owned()),
            Some("day") => parts.push("It is day.".to_owned()),
            _ => {}
        }
        if let Some(w) = place.prop_str(WEATHER).filter(|w| !w.trim().is_empty()) {
            parts.push(format!("Weather: {}.", w.trim().trim_end_matches('.')));
        }
    }
    match light_at(state, loc) {
        Light::Dim => parts.push("The light is dim.".into()),
        Light::Dark if has_light_source(state, loc) => {}
        _ => {}
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tn_core::{StateOp, WorldDuration};

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    fn set(s: &mut WorldState, e: &str, k: &str, v: Value) {
        s.apply_all(&[StateOp::SetProp {
            entity: e.into(),
            key: k.into(),
            value: v,
        }])
        .unwrap();
    }

    #[test]
    fn the_day_turns() {
        let at = |h: i64| WorldTime::EPOCH + WorldDuration::days(3) + WorldDuration::hours(h);
        assert_eq!(daylight_at(at(0)), "night");
        assert_eq!(daylight_at(at(6)), "twilight");
        assert_eq!(daylight_at(at(12)), "day");
        assert_eq!(daylight_at(at(19)), "twilight");
        assert_eq!(daylight_at(at(23)), "night");
        let kinds = vec!["clear".to_owned(), "rain".to_owned(), "fog".to_owned()];
        assert_eq!(
            weather_at(at(1), &kinds),
            weather_at(at(5), &kinds),
            "same block"
        );
        let seen: std::collections::BTreeSet<_> =
            (0..40).map(|h| weather_at(at(h * 6), &kinds)).collect();
        assert!(seen.len() > 1, "{seen:?}");
        assert_eq!(weather_at(at(1), &[]), None);
    }

    #[test]
    fn darkness_hides_people_unless_they_carry_a_light() {
        let mut s = world(); // mara and wren in the square
        let (mara, wren) = (EntityId::from("mara"), EntityId::from("wren"));
        assert_eq!(light_at(&s, &"square".into()), Light::Bright);
        set(&mut s, "square", OUTDOORS, json!(true));
        set(&mut s, "square", DAYLIGHT, json!("night"));
        assert_eq!(light_at(&s, &"square".into()), Light::Dark);
        assert!(dark_to(&s, &mara, &wren) && too_dark_for(&s, &mara));
        assert!(!crate::visibility::sees(&s, &mara, &wren));
        // A lantern in Wren's hands: the square is dim and Wren is seen.
        s.apply_all(&[StateOp::Create {
            id: "torch".into(),
            kind: EntityKind::Item,
            name: "a torch".into(),
            container: Some(wren.clone()),
            props: [("lit".to_owned(), json!(true))].into_iter().collect(),
        }])
        .unwrap();
        assert_eq!(light_at(&s, &"square".into()), Light::Dim);
        assert!(crate::visibility::sees(&s, &mara, &wren));
        // A windowless cellar is dark whatever the hour; a cat sees anyway.
        set(&mut s, "torch", LIT, json!(false));
        set(&mut s, "square", LIGHT, json!("dark"));
        set(&mut s, "square", DAYLIGHT, json!("day"));
        assert!(!crate::visibility::sees(&s, &mara, &wren));
        set(&mut s, "mara", SEES_IN_DARK, json!(true));
        assert!(crate::visibility::sees(&s, &mara, &wren));
    }
}
