//! Who can see whom (design §6.1): hidden and invisible characters, and
//! darkness (see [`crate::light`]).
//!
//! A character is concealed when they are `hidden` (in a hiding place: speaking
//! aloud, acting openly or leaving breaks it) or `invisible` (their own prop, or
//! a worn item with `makes_invisible`). People in their `revealed_to` list see
//! them anyway, as does anyone with `sees_invisible` (own prop or worn item) when
//! they are only invisible. Everyone always perceives themselves.
//!
//! Every perception rule and listing asks [`sees`], so concealment holds for
//! speech, actions, arrivals, departures and "who's here" alike. All of it is
//! ordinary state, so the referee, watchers and the web editor can set or clear
//! it while a story runs.

use serde_json::Value;
use tn_core::{Entity, EntityId, EntityKind, StateOp, WorldState};

pub const HIDDEN: &str = "hidden";
pub const INVISIBLE: &str = "invisible";
pub const MAKES_INVISIBLE: &str = "makes_invisible";
pub const SEES_INVISIBLE: &str = "sees_invisible";
pub const REVEALED_TO: &str = "revealed_to";

fn flag(e: &Entity, key: &str) -> bool {
    e.props.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Whether `who` or something they wear or hold has `key` set.
fn has_or_wears(state: &WorldState, who: &Entity, key: &str) -> bool {
    flag(who, key)
        || who
            .equipped
            .values()
            .filter_map(|i| state.get(i))
            .any(|i| flag(i, key))
}

pub fn is_hidden(who: &Entity) -> bool {
    who.kind == EntityKind::Character && flag(who, HIDDEN)
}

pub fn is_invisible(state: &WorldState, who: &Entity) -> bool {
    who.kind == EntityKind::Character
        && (flag(who, INVISIBLE) || has_or_wears(state, who, MAKES_INVISIBLE))
}

/// How a character is concealed, for listings: "hidden", "invisible", both, or
/// None.
pub fn concealment(state: &WorldState, who: &Entity) -> Option<String> {
    match (is_hidden(who), is_invisible(state, who)) {
        (false, false) => None,
        (true, false) => Some(HIDDEN.into()),
        (false, true) => Some(INVISIBLE.into()),
        (true, true) => Some("hidden and invisible".into()),
    }
}

pub fn revealed_to(who: &Entity) -> Vec<EntityId> {
    who.props
        .get(REVEALED_TO)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(EntityId::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `observer` can see `subject`. Things other than characters are
/// handled by the item rules (`hidden` items are found by searching).
pub fn sees(state: &WorldState, observer: &EntityId, subject: &EntityId) -> bool {
    if observer == subject {
        return true;
    }
    let Some(s) = state.get(subject) else {
        return true;
    };
    if s.kind != EntityKind::Character {
        return true;
    }
    if crate::light::dark_to(state, observer, subject) {
        return false;
    }
    let hidden = is_hidden(s);
    let invisible = is_invisible(state, s);
    if !hidden && !invisible {
        return true;
    }
    if revealed_to(s).contains(observer) {
        return true;
    }
    if hidden {
        return false;
    }
    state
        .get(observer)
        .is_some_and(|o| has_or_wears(state, o, SEES_INVISIBLE))
}

/// The ops that end `who`'s hiding (and forget who had spotted them), if they
/// are hidden. Invisibility is unaffected.
pub fn end_hiding(state: &WorldState, who: &EntityId) -> Vec<StateOp> {
    let Some(e) = state.get(who) else {
        return vec![];
    };
    if !is_hidden(e) {
        return vec![];
    }
    let mut ops = vec![StateOp::SetProp {
        entity: who.clone(),
        key: HIDDEN.into(),
        value: Value::Null,
    }];
    if !is_invisible(state, e) && e.props.contains_key(REVEALED_TO) {
        ops.push(StateOp::SetProp {
            entity: who.clone(),
            key: REVEALED_TO.into(),
            value: Value::Null,
        });
    }
    ops
}

/// For the referee: who here is concealed, and from whom.
pub fn summary_at(state: &WorldState, loc: &EntityId) -> Vec<String> {
    let people: Vec<&Entity> = state
        .contents(loc)
        .filter(|e| e.kind == EntityKind::Character)
        .collect();
    let mut out = Vec::new();
    for p in &people {
        let Some(how) = concealment(state, p) else {
            continue;
        };
        let seen_by: Vec<&str> = people
            .iter()
            .filter(|o| o.id != p.id && sees(state, &o.id, &p.id))
            .map(|o| o.name.as_str())
            .collect();
        out.push(format!(
            "{} [{}] is {how}; {}.",
            p.name,
            p.id,
            if seen_by.is_empty() {
                "nobody here can see them".to_owned()
            } else {
                format!("seen only by {}", seen_by.join(", "))
            }
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    fn set(s: &mut WorldState, e: &str, k: &str, v: Value) {
        s.apply(&StateOp::SetProp {
            entity: e.into(),
            key: k.into(),
            value: v,
        })
        .unwrap();
    }

    #[test]
    fn hidden_invisible_revealed_and_see_invisible() {
        let mut s = world(); // mara and wren in the square
        let (mara, wren) = (EntityId::from("mara"), EntityId::from("wren"));
        assert!(sees(&s, &wren, &mara));
        set(&mut s, "mara", HIDDEN, json!(true));
        assert!(!sees(&s, &wren, &mara));
        assert!(sees(&s, &mara, &mara));
        set(&mut s, "mara", REVEALED_TO, json!(["wren"]));
        assert!(sees(&s, &wren, &mara));
        assert!(summary_at(&s, &"square".into())[0].contains("seen only by Wren"));
        let ops = end_hiding(&s, &mara);
        assert_eq!(ops.len(), 2);
        s.apply_all(&ops).unwrap();
        assert!(sees(&s, &wren, &mara) && summary_at(&s, &"square".into()).is_empty());

        // A worn ring makes its wearer invisible; taking it off ends it.
        s.apply(&StateOp::Create {
            id: "ring".into(),
            kind: EntityKind::Item,
            name: "a plain silver ring".into(),
            container: Some(mara.clone()),
            props: [(MAKES_INVISIBLE.to_owned(), json!(true))]
                .into_iter()
                .collect(),
        })
        .unwrap();
        assert!(sees(&s, &wren, &mara), "carried, not worn");
        s.apply(&StateOp::Equip {
            character: mara.clone(),
            item: "ring".into(),
            slot: "finger".into(),
        })
        .unwrap();
        assert!(!sees(&s, &wren, &mara));
        assert_eq!(concealment(&s, s.get(&mara).unwrap()).unwrap(), INVISIBLE);
        set(&mut s, "wren", SEES_INVISIBLE, json!(true));
        assert!(sees(&s, &wren, &mara));
        set(&mut s, "wren", SEES_INVISIBLE, Value::Null);
        s.apply(&StateOp::Unequip {
            character: mara.clone(),
            item: "ring".into(),
        })
        .unwrap();
        assert!(sees(&s, &wren, &mara));
    }
}
