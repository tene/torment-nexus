//! Where places are (design §9.1): every location has approximate coordinates
//! in metres, east (`x`) and north (`y`), and belongs to a chain of regions.
//! Exits have a direction and a travel time, so the position of a place follows
//! from where you walked to reach it.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;
use tn_core::{Entity, EntityId, EntityKind, ExitTarget, WorldState};

/// Walking pace, for turning travel time into distance.
pub const WALK_M_PER_S: f64 = 1.4;

/// A unit vector for a direction word, if it names a compass direction. "up",
/// "down", "in", "through the arch" and the like have none.
pub fn heading(direction: &str) -> Option<(f64, f64)> {
    let d = direction.trim().to_lowercase();
    let d = d
        .strip_prefix("to the ")
        .or_else(|| d.strip_prefix("toward the "))
        .or_else(|| d.strip_prefix("towards the "))
        .unwrap_or(&d);
    let s = std::f64::consts::FRAC_1_SQRT_2;
    Some(match d.split_whitespace().next().unwrap_or("") {
        "n" | "north" => (0.0, 1.0),
        "s" | "south" => (0.0, -1.0),
        "e" | "east" => (1.0, 0.0),
        "w" | "west" => (-1.0, 0.0),
        "ne" | "northeast" | "north-east" => (s, s),
        "nw" | "northwest" | "north-west" => (-s, s),
        "se" | "southeast" | "south-east" => (s, -s),
        "sw" | "southwest" | "south-west" => (-s, -s),
        _ => return None,
    })
}

/// A stable pseudo-random unit vector for a direction we can't read, so places
/// reached "through the arch" don't all pile up in one spot.
fn fallback_heading(seed: &str) -> (f64, f64) {
    let h = seed.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    let a = (h % 3600) as f64 / 3600.0 * std::f64::consts::TAU;
    (a.cos(), a.sin())
}

/// How far, in metres, a journey of `travel_secs` covers.
pub fn distance(travel_secs: i64) -> f64 {
    travel_secs.max(1) as f64 * WALK_M_PER_S
}

/// The offset from one end of an exit to the other. Vertical directions stay
/// in place.
pub fn offset(direction: Option<&str>, travel_secs: i64, seed: &str) -> (f64, f64) {
    let vertical = direction.is_some_and(|d| {
        let d = d.trim().to_lowercase();
        d == "up" || d == "down" || d.starts_with("up ") || d.starts_with("down ")
    });
    if vertical {
        return (0.0, 0.0);
    }
    let (dx, dy) = direction
        .and_then(heading)
        .unwrap_or_else(|| fallback_heading(seed));
    let r = distance(travel_secs);
    (dx * r, dy * r)
}

fn num(e: &Entity, key: &str) -> Option<f64> {
    e.props.get(key).and_then(Value::as_f64)
}

/// A location's coordinates, if it has them.
pub fn position(e: &Entity) -> Option<(f64, f64)> {
    Some((num(e, "x")?, num(e, "y")?))
}

/// Where an exit's far side would be.
pub fn implied_position(state: &WorldState, exit: &Entity) -> Option<(f64, f64)> {
    let from = state.get(exit.container.as_ref()?)?;
    let (x, y) = position(from)?;
    let (dx, dy) = offset(
        exit.prop_str("direction"),
        exit.props
            .get("travel_secs")
            .and_then(Value::as_i64)
            .unwrap_or(10),
        exit.id.as_str(),
    );
    Some((x + dx, y + dy))
}

/// Coordinates for every location, keeping any already given and placing the
/// rest by walking the exits outward. Places nothing connects to are set apart.
pub fn layout(
    locations: &[(EntityId, Option<(f64, f64)>)],
    exits: &[(EntityId, EntityId, Option<String>, i64)],
) -> BTreeMap<EntityId, (f64, f64)> {
    let mut pos: BTreeMap<EntityId, (f64, f64)> = locations
        .iter()
        .filter_map(|(id, p)| p.map(|p| (id.clone(), p)))
        .collect();
    loop {
        let start = if pos.is_empty() {
            locations.first().map(|(id, _)| (id.clone(), (0.0, 0.0)))
        } else {
            None
        };
        if let Some((id, p)) = start {
            pos.insert(id, p);
        }
        let mut queue: VecDeque<EntityId> = pos.keys().cloned().collect();
        while let Some(at) = queue.pop_front() {
            let (x, y) = pos[&at];
            for (from, to, dir, secs) in exits {
                let (next, sign) = if *from == at {
                    (to, 1.0)
                } else if *to == at {
                    (from, -1.0)
                } else {
                    continue;
                };
                if pos.contains_key(next) {
                    continue;
                }
                let seed = format!("{from}>{to}");
                let (dx, dy) = offset(dir.as_deref(), *secs, &seed);
                pos.insert(next.clone(), (x + sign * dx, y + sign * dy));
                queue.push_back(next.clone());
            }
        }
        // Anything unreached starts a new cluster off to the east.
        let Some((id, _)) = locations.iter().find(|(id, _)| !pos.contains_key(id)) else {
            break;
        };
        let east = pos.values().map(|p| p.0).fold(0.0, f64::max) + 500.0;
        pos.insert(id.clone(), (east, 0.0));
    }
    pos
}

/// The region chain of a location, innermost first.
pub fn regions<'a>(state: &'a WorldState, location: &Entity) -> Vec<&'a Entity> {
    let mut out = Vec::new();
    let mut next = location.prop_str("region").map(EntityId::from);
    while let Some(id) = next {
        let Some(r) = state.get(&id).filter(|r| r.kind == EntityKind::Region) else {
            break;
        };
        if out.iter().any(|o: &&Entity| o.id == r.id) {
            break;
        }
        out.push(r);
        next = r.container.clone();
    }
    out
}

/// Exits leading somewhere not generated yet.
pub fn stubs(state: &WorldState) -> Vec<&Entity> {
    state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Exit && matches!(e.target, Some(ExitTarget::Stub { .. })))
        .collect()
}

pub fn dist((ax, ay): (f64, f64), (bx, by): (f64, f64)) -> f64 {
    ((ax - bx).powi(2) + (ay - by).powi(2)).sqrt()
}

/// A compass word for the direction from one point to another.
pub fn compass(from: (f64, f64), to: (f64, f64)) -> &'static str {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    if dx.abs() < 1.0 && dy.abs() < 1.0 {
        return "here";
    }
    let a = dy.atan2(dx).to_degrees();
    let names = [
        "east",
        "northeast",
        "north",
        "northwest",
        "west",
        "southwest",
        "south",
        "southeast",
    ];
    let i = (((a + 360.0 + 22.5) % 360.0) / 45.0) as usize % 8;
    names[i]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_and_layout() {
        assert_eq!(heading("north"), Some((0.0, 1.0)));
        assert_eq!(heading("to the west"), Some((-1.0, 0.0)));
        assert_eq!(heading("through the arch"), None);
        assert_eq!(offset(Some("up"), 30, "x"), (0.0, 0.0));
        let l = |s: &str| (EntityId::from(s), None);
        let e = |a: &str, b: &str, d: &str, t| {
            (EntityId::from(a), EntityId::from(b), Some(d.to_owned()), t)
        };
        let pos = layout(
            &[l("a"), l("b"), l("c"), l("d")],
            &[e("a", "b", "north", 100), e("c", "a", "east", 50)],
        );
        assert_eq!(pos[&"a".into()], (0.0, 0.0));
        assert_eq!(pos[&"b".into()], (0.0, 140.0));
        // c is west of a, since a is east of c.
        assert_eq!(pos[&"c".into()], (-70.0, 0.0));
        // d connects to nothing, so it is set apart.
        assert_eq!(pos[&"d".into()], (500.0, 0.0));
        // Given coordinates win, and the rest follow from them.
        let pos = layout(
            &[(EntityId::from("a"), Some((5.0, 5.0))), l("b")],
            &[e("a", "b", "north", 100)],
        );
        assert_eq!(pos[&"b".into()], (5.0, 145.0));
        assert_eq!(compass((0.0, 0.0), (10.0, 10.0)), "northeast");
        assert_eq!(compass((0.0, 0.0), (0.0, -5.0)), "south");
    }
}
