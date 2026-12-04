//! Where people and things are within a place (design §6.1): spots like "by
//! the door", "at the bar" or "behind the curtain".
//!
//! - A location's `spots` prop lists its named spots. A character's or item's
//!   `spot` prop says which one it is at; without one it is somewhere in the
//!   room, nowhere in particular. An exit's `spot` says where it opens.
//! - Moving within a place (the `approach` action) sets the mover's spot: to a
//!   named spot, or beside a person or thing.
//! - Taking something at another spot, or handing something to someone at
//!   another spot, crosses to them first. Putting something down leaves it
//!   where you stand.
//! - Someone at the same spot as a whisperer catches the words.
//! - Leaving clears your spot; arriving puts you where the way in opens.

use serde_json::{Value, json};
use tn_core::{Entity, EntityId, EntityKind, ExitTarget, StateOp, WorldState};

pub const SPOTS: &str = "spots";
pub const SPOT: &str = "spot";

/// The spot an entity is at, if any.
pub fn spot_of(e: &Entity) -> Option<&str> {
    e.prop_str(SPOT).map(str::trim).filter(|s| !s.is_empty())
}

/// Whether two people are at the same named spot, close enough to touch or
/// catch a whisper.
pub fn near(state: &WorldState, a: &EntityId, b: &EntityId) -> bool {
    match (
        state.get(a).and_then(spot_of),
        state.get(b).and_then(spot_of),
    ) {
        (Some(x), Some(y)) => same(x, y),
        _ => false,
    }
}

/// The named spots of a place, and any others things there are at.
pub fn spots_at(state: &WorldState, loc: &EntityId) -> Vec<String> {
    let mut out: Vec<String> = state
        .get(loc)
        .and_then(|l| l.props.get(SPOTS))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for e in state.contents(loc) {
        if let Some(s) = spot_of(e)
            && !out.iter().any(|o| same(o, s))
        {
            out.push(s.to_owned());
        }
    }
    out
}

/// A spot's words without the leading preposition and article, for matching:
/// "at the bar" and "the bar" are the same spot.
fn core(s: &str) -> String {
    let mut s = s.trim().to_lowercase();
    const LEADS: &[&str] = &[
        "next to ",
        "in front of ",
        "over to ",
        "up to ",
        "at ",
        "by ",
        "near ",
        "beside ",
        "behind ",
        "in ",
        "on ",
        "under ",
        "to ",
        "toward ",
        "towards ",
    ];
    loop {
        let before = s.clone();
        for l in LEADS {
            if let Some(rest) = s.strip_prefix(l) {
                s = rest.to_owned();
            }
        }
        for a in ["the ", "a ", "an "] {
            if let Some(rest) = s.strip_prefix(a) {
                s = rest.to_owned();
            }
        }
        if s == before {
            return s.trim_end_matches('.').trim().to_owned();
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    core(a) == core(b)
}

/// Whether two spot names mean the same spot ("at the bar", "the bar").
pub fn same_spot(a: &str, b: &str) -> bool {
    same(a, b)
}

/// Where `actor` wants to go within their place: a named spot (matched
/// loosely), the spot of someone or something there, or a new spot by them.
/// Returns the spot, and anyone or anything that must be given that spot too
/// (someone who stood nowhere in particular).
pub fn target(
    state: &WorldState,
    actor: &EntityId,
    to: &str,
) -> Option<(String, Option<EntityId>)> {
    let loc = state.location_of(actor)?.clone();
    let want = core(to);
    if want.is_empty() {
        return None;
    }
    let spots = spots_at(state, &loc);
    if let Some(s) = spots.iter().find(|s| core(s) == want) {
        return Some((s.clone(), None));
    }
    if let Some(id) = crate::describe::find(state, actor, to)
        .or_else(|| crate::describe::find(state, actor, &want))
        && &id != actor
        && let Some(e) = state.get(&id)
        && state.location_of(&id) == Some(&loc)
        && e.container.as_ref() == Some(&loc)
    {
        return Some(match spot_of(e) {
            Some(s) => (s.to_owned(), None),
            None => {
                let name = if e.kind == EntityKind::Character {
                    crate::recognize::looks(state, e)
                } else {
                    e.name.clone()
                };
                (format!("by {name}"), Some(id))
            }
        });
    }
    if let Some(s) = spots.iter().find(|s| {
        let c = core(s);
        c.contains(&want) || want.contains(&c)
    }) {
        return Some((s.clone(), None));
    }
    // Somewhere the description mentions, or any plausible place in a room.
    let to = to.trim().trim_end_matches('.');
    let lower = to.to_lowercase();
    let spot = if [
        "at ", "by ", "near ", "beside ", "behind ", "in ", "on ", "under ", "next to ",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
    {
        lower
    } else {
        format!("by {}", lower.trim_start_matches("to ").trim())
    };
    Some((spot, None))
}

/// The spots a place lists, not counting ones only someone stands at.
pub fn listed(state: &WorldState, loc: &EntityId) -> Vec<String> {
    state
        .get(loc)
        .and_then(|l| l.props.get(SPOTS))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a place already lists `spot`.
pub fn is_listed(state: &WorldState, loc: &EntityId, spot: &str) -> bool {
    listed(state, loc).iter().any(|s| same(s, spot))
}

/// The op that adds `spot` to a place's list, so it stays once everyone
/// leaves it; None if it is listed already.
pub fn remember(state: &WorldState, loc: &EntityId, spot: &str) -> Option<StateOp> {
    let mut all = listed(state, loc);
    if all.iter().any(|s| same(s, spot)) {
        return None;
    }
    all.push(spot.to_owned());
    Some(StateOp::SetProp {
        entity: loc.clone(),
        key: SPOTS.into(),
        value: json!(all),
    })
}

/// Ops that put `who` at `spot`, or nowhere in particular for None.
pub fn put(who: &EntityId, spot: Option<&str>) -> StateOp {
    StateOp::SetProp {
        entity: who.clone(),
        key: SPOT.into(),
        value: spot.map(|s| json!(s)).unwrap_or(Value::Null),
    }
}

/// Where someone arriving at `place` from `from` stands: where the way back
/// opens, if it says.
pub fn arrival_spot(
    state: &WorldState,
    place: &EntityId,
    from: Option<&EntityId>,
) -> Option<String> {
    let from = from?;
    state
        .contents(place)
        .filter(|e| e.kind == EntityKind::Exit)
        .find(|e| matches!(&e.target, Some(ExitTarget::Location { id }) if id == from))
        .and_then(spot_of)
        .map(str::to_owned)
}

/// " (at the bar)" for a listing, or "".
pub fn suffix(e: &Entity) -> String {
    spot_of(e).map(|s| format!(" ({s})")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s.apply_all(&[StateOp::SetProp {
            entity: "tavern".into(),
            key: SPOTS.into(),
            value: json!(["at the bar", "by the hearth", "in the corner booth"]),
        }])
        .unwrap();
        s
    }

    #[test]
    fn finding_spots() {
        let mut s = world(); // tobin and hollis in the tavern
        let tobin = EntityId::from("tobin");
        assert_eq!(core("over to the corner booth."), "corner booth");
        assert_eq!(target(&s, &tobin, "the bar").unwrap().0, "at the bar");
        assert_eq!(
            target(&s, &tobin, "booth").unwrap().0,
            "in the corner booth"
        );
        assert_eq!(target(&s, &tobin, "the window").unwrap().0, "by the window");
        // Someone standing nowhere in particular: both end up beside them.
        let (spot, also) = target(&s, &tobin, "Hollis").unwrap();
        assert_eq!(also, Some("hollis".into()));
        s.apply_all(&[put(&tobin, Some(&spot)), put(&"hollis".into(), Some(&spot))])
            .unwrap();
        assert!(near(&s, &tobin, &"hollis".into()));
        // Someone at a spot: you join them there.
        s.apply_all(&[put(&"hollis".into(), Some("by the hearth"))])
            .unwrap();
        assert_eq!(
            target(&s, &tobin, "hollis").unwrap(),
            ("by the hearth".into(), None)
        );
        assert!(!near(&s, &tobin, &"hollis".into()));
        assert!(spots_at(&s, &"tavern".into()).contains(&spot));
    }
}
