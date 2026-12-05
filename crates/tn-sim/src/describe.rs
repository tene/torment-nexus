//! Deterministic descriptions of what an observer can see, and resolving the names
//! a mind uses ("the trapdoor", "Tobin") to entities.

use tn_core::{Entity, EntityId, EntityKind, ExitTarget, StateOp, WorldState};

use crate::recognize;

fn flag(e: &Entity, key: &str) -> bool {
    e.props.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn is_hidden(e: &Entity) -> bool {
    flag(e, "hidden")
}

pub fn is_fixed(e: &Entity) -> bool {
    flag(e, "fixed")
}

/// A container whose contents can be seen and reached.
pub fn is_open_container(e: &Entity) -> bool {
    flag(e, "container") && !flag(e, "closed")
}

/// An entity's description, with the hard line wraps of a TOML multi-line string
/// joined back into paragraphs.
pub fn description(e: &Entity) -> String {
    let text = e.prop_str("description").unwrap_or("").trim();
    text.split("\n\n")
        .map(|para| para.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Where a character is standing: its direct container if that is a location.
pub fn location_of<'a>(state: &'a WorldState, who: &EntityId) -> Option<&'a Entity> {
    state.location_of(who).and_then(|l| state.get(l))
}

/// Characters at a location, in id order.
pub fn characters_at<'a>(state: &'a WorldState, loc: &EntityId) -> Vec<&'a Entity> {
    state
        .contents(loc)
        .filter(|e| e.kind == EntityKind::Character)
        .collect()
}

/// Items an observer at `loc` can see: loose, unhidden items and the unhidden
/// contents of open containers.
pub fn visible_items<'a>(state: &'a WorldState, loc: &EntityId) -> Vec<&'a Entity> {
    let mut out = Vec::new();
    for e in state.contents(loc) {
        if e.kind != EntityKind::Item || is_hidden(e) {
            continue;
        }
        out.push(e);
        if is_open_container(e) {
            out.extend(state.contents(&e.id).filter(|c| !is_hidden(c)));
        }
    }
    out
}

/// Every way out of `loc`, hidden or not: for the referee, sound and maps,
/// never for a character's own view (see [`visible_exits`]).
pub fn exits_at<'a>(state: &'a WorldState, loc: &EntityId) -> Vec<&'a Entity> {
    state
        .contents(loc)
        .filter(|e| e.kind == EntityKind::Exit)
        .collect()
}

/// Whether `observer` knows of the way out `exit`: it isn't hidden, or they
/// have found it (they are in its `revealed_to`).
pub fn exit_seen(exit: &Entity, observer: &EntityId) -> bool {
    !is_hidden(exit) || crate::visibility::revealed_to(exit).contains(observer)
}

/// The op that lets `who` know of a hidden way out (they used it, or watched
/// someone use it), if any of them didn't already.
pub fn reveal_exit(exit: &Entity, who: &[EntityId]) -> Option<StateOp> {
    if !is_hidden(exit) {
        return None;
    }
    let mut known = crate::visibility::revealed_to(exit);
    let before = known.len();
    for w in who {
        if !known.contains(w) {
            known.push(w.clone());
        }
    }
    (known.len() > before).then(|| StateOp::SetProp {
        entity: exit.id.clone(),
        key: crate::visibility::REVEALED_TO.into(),
        value: serde_json::json!(known),
    })
}

/// The ways out of `loc` that `observer` knows of. Hidden ones stay out of
/// sight until a ruling reveals them, to everyone (`hidden` removed) or to
/// those who found them (`revealed_to`).
pub fn visible_exits<'a>(
    state: &'a WorldState,
    loc: &EntityId,
    observer: &EntityId,
) -> Vec<&'a Entity> {
    exits_at(state, loc)
        .into_iter()
        .filter(|e| exit_seen(e, observer))
        .collect()
}

/// Everything `observer` can refer to: what is visible where they stand, plus
/// what they carry.
pub fn reachable<'a>(state: &'a WorldState, observer: &EntityId) -> Vec<&'a Entity> {
    let mut out: Vec<&Entity> = Vec::new();
    if let Some(loc) = location_of(state, observer) {
        out.push(loc);
        out.extend(
            characters_at(state, &loc.id)
                .into_iter()
                .filter(|c| crate::visibility::sees(state, observer, &c.id)),
        );
        out.extend(visible_items(state, &loc.id));
        out.extend(visible_exits(state, &loc.id, observer));
    }
    for held in state.contents(observer) {
        out.push(held);
        if is_open_container(held) {
            out.extend(state.contents(&held.id));
        }
    }
    out
}

pub(crate) fn normalize(s: &str) -> String {
    let s = s.trim().to_lowercase();
    let s = s.trim_matches(|c: char| !c.is_alphanumeric());
    for article in ["the ", "a ", "an "] {
        if let Some(rest) = s.strip_prefix(article) {
            return rest.to_owned();
        }
    }
    s.to_owned()
}

/// Resolve a reference from a mind to an entity the observer can reach: exact id
/// first, then exact name, then a unique partial name match.
pub fn find(state: &WorldState, observer: &EntityId, reference: &str) -> Option<EntityId> {
    let candidates = reachable(state, observer);
    let r = reference.trim();
    let r = r
        .strip_prefix('[')
        .unwrap_or(r)
        .strip_suffix(']')
        .unwrap_or(r);
    if let Some(e) = candidates.iter().find(|e| e.id.as_str() == r) {
        return Some(e.id.clone());
    }
    // A whole line copied from a listing, ending in its id:
    // "the stairs up (up), to The Old Pump Station [pump_back]".
    if let Some(open) = r.rfind('[')
        && r.ends_with(']')
        && let Some(e) = candidates
            .iter()
            .find(|e| e.id.as_str() == r[open + 1..r.len() - 1].trim())
    {
        return Some(e.id.clone());
    }
    if let Some(e) = recognize::by_alias(state, r)
        && candidates.iter().any(|c| c.id == e.id)
    {
        return Some(e.id.clone());
    }
    let want = normalize(r);
    if want.is_empty() {
        return None;
    }
    if let Some(e) = candidates.iter().find(|e| normalize(&e.name) == want) {
        return Some(e.id.clone());
    }
    // People are also known by how they look.
    let look = |e: &Entity| {
        (e.kind == EntityKind::Character).then(|| normalize(&recognize::looks(state, e)))
    };
    if let Some(e) = candidates
        .iter()
        .find(|e| look(e).as_deref() == Some(want.as_str()))
    {
        return Some(e.id.clone());
    }
    let partial: Vec<_> = candidates
        .iter()
        .filter(|e| {
            let n = normalize(&e.name);
            n.contains(&want)
                || want.contains(&n)
                || look(e).is_some_and(|l| l.contains(&want) || want.contains(&l))
        })
        .collect();
    match partial.as_slice() {
        [one] => Some(one.id.clone()),
        _ => None,
    }
}

/// Whether something at `loc` answers to `reference`, visible or not: hidden,
/// inside a closed container, or held by someone there. Used so the referee
/// never improvises a second copy of something that is already here.
pub fn exists_at(state: &WorldState, loc: &EntityId, reference: &str) -> bool {
    let want = normalize(reference.trim().trim_matches(['[', ']']));
    if want.is_empty() {
        return false;
    }
    state.entities.values().any(|e| {
        e.kind == EntityKind::Item && state.location_of(&e.id) == Some(loc) && {
            let n = normalize(&e.name);
            e.id.as_str() == reference.trim() || n == want || n.contains(&want) || want.contains(&n)
        }
    })
}

pub(crate) fn exit_label(state: &WorldState, exit: &Entity) -> String {
    let dir = exit
        .prop_str("direction")
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let dest = match &exit.target {
        Some(ExitTarget::Location { id }) => state
            .get(id)
            .map(|l| format!(", to {}", l.name))
            .unwrap_or_default(),
        Some(ExitTarget::Stub { .. }) => ", unexplored".into(),
        None => String::new(),
    };
    format!("{}{dir}{dest} [{}]", exit.name, exit.id)
}

/// Where a character is right now, as they'd see it: the place, the people,
/// things and ways out, or the way they are on.
pub fn surroundings(state: &WorldState, who: &EntityId) -> String {
    let on_way = state
        .get(who)
        .and_then(|e| e.container.as_ref())
        .and_then(|c| state.get(c))
        .filter(|c| c.kind == EntityKind::Exit);
    let here = match on_way {
        Some(exit) => {
            let toward = match &exit.target {
                Some(ExitTarget::Location { id }) => name_of(state, id),
                _ => "somewhere unexplored".into(),
            };
            format!("You are on your way by {} toward {toward}.", exit.name)
        }
        None => look_around(state, who),
    };
    let mut out = here;
    if let Some(me) = state.get(who) {
        for line in [crate::body::feeling(me), crate::conditions::felt(me)]
            .into_iter()
            .flatten()
        {
            out.push('\n');
            out.push_str(&line);
        }
    }
    out
}

/// A character's map: the places they have been and the ways out of each
/// that they know of, nearest to where they are first. Empty if they have
/// been nowhere else.
pub fn known_map(state: &WorldState, who: &EntityId, been: &[EntityId]) -> String {
    const MAX: usize = 20;
    let here = state.location_of(who).cloned();
    let been: Vec<&Entity> = been
        .iter()
        .filter_map(|id| state.get(id))
        .filter(|e| e.kind == EntityKind::Location)
        .collect();
    let is_been = |id: &EntityId| been.iter().any(|b| &b.id == id);
    // Nearest first: breadth-first over ways between places they've been.
    let mut order: Vec<EntityId> = Vec::new();
    let mut queue: std::collections::VecDeque<EntityId> = here.clone().into_iter().collect();
    while let Some(at) = queue.pop_front() {
        if order.contains(&at) {
            continue;
        }
        order.push(at.clone());
        for e in visible_exits(state, &at, who) {
            if let Some(ExitTarget::Location { id }) = &e.target
                && is_been(id)
                && !order.contains(id)
            {
                queue.push_back(id.clone());
            }
        }
    }
    for b in &been {
        if !order.contains(&b.id) {
            order.push(b.id.clone());
        }
    }
    let lines: Vec<String> = order
        .iter()
        .filter(|id| Some(*id) != here.as_ref() && is_been(id))
        .take(MAX)
        .filter_map(|id| state.get(id))
        .map(|place| {
            let ways: Vec<String> = visible_exits(state, &place.id, who)
                .into_iter()
                .map(|e| {
                    let dir = e
                        .prop_str("direction")
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    let to = match &e.target {
                        Some(ExitTarget::Location { id }) => format!(" to {}", name_of(state, id)),
                        Some(ExitTarget::Stub { .. }) => ", unexplored".into(),
                        None => String::new(),
                    };
                    format!("{}{dir}{to}", e.name)
                })
                .collect();
            if ways.is_empty() {
                format!("{} [{}]", place.name, place.id)
            } else {
                format!("{} [{}]: {}", place.name, place.id, ways.join("; "))
            }
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "Places you have been, nearest first, with their ways out:\n- {}",
        lines.join("\n- ")
    )
}

/// What a character sees on looking around. Ids are in brackets so a mind can
/// refer to things exactly.
pub fn look_around(state: &WorldState, observer: &EntityId) -> String {
    let Some(loc) = location_of(state, observer) else {
        return "You are nowhere.".into();
    };
    let dark = crate::light::too_dark_for(state, observer);
    let mut out = if dark {
        format!(
            "{} [{}]\nIt is too dark to see. You can make out nothing but sounds and the ways out you know of.",
            loc.name, loc.id
        )
    } else {
        format!("{} [{}]\n{}", loc.name, loc.id, description(loc))
    };
    let sky = crate::light::sky_line(state, &loc.id);
    if !sky.is_empty() {
        out.push('\n');
        out.push_str(&sky);
    }
    if dark {
        // Others who are simply unseen in the dark, not hiding, can be heard.
        let near = characters_at(state, &loc.id)
            .into_iter()
            .filter(|c| &c.id != observer)
            .filter(|c| !crate::visibility::sees(state, observer, &c.id))
            .filter(|c| {
                !crate::visibility::is_hidden(c) && !crate::visibility::is_invisible(state, c)
            })
            .count();
        match near {
            0 => {}
            1 => out.push_str("\nYou can hear someone else here in the dark."),
            n => out.push_str(&format!("\nYou can hear {n} others here in the dark.")),
        }
    }
    let people: Vec<String> = characters_at(state, &loc.id)
        .into_iter()
        .filter(|c| &c.id != observer && crate::visibility::sees(state, observer, &c.id))
        .map(|c| {
            let dead = if crate::timetravel::is_dead(c) {
                " (dead)"
            } else {
                ""
            };
            let label = recognize::label(state, observer, c);
            let mut body: Vec<String> = crate::body::visible(c)
                .into_iter()
                .map(str::to_owned)
                .collect();
            body.extend(crate::conditions::visible(c));
            let dead = if dead.is_empty() && !body.is_empty() {
                format!(" ({})", body.join(", "))
            } else {
                dead.to_owned()
            };
            let at = crate::positions::suffix(c);
            // A stranger's label is already how they look.
            if recognize::knows(state, observer, &c.id) {
                format!("{label}{dead}{at}: {}", description(c))
            } else {
                format!("{label}{dead}{at}")
            }
        })
        .collect();
    if !people.is_empty() {
        out.push_str("\nPeople here:\n- ");
        out.push_str(&people.join("\n- "));
    }
    if let Some(me) = state.get(observer) {
        let hidden = crate::visibility::is_hidden(me);
        let invisible = crate::visibility::is_invisible(state, me);
        if hidden {
            out.push_str("\nYou are hidden: nobody here sees you unless they spot you. Speaking aloud, acting openly or leaving ends it; a whisper doesn't.");
        }
        if invisible {
            out.push_str("\nYou are invisible: others can't see you, though they can hear you.");
        }
        if hidden || invisible {
            let spotted: Vec<String> = crate::visibility::revealed_to(me)
                .iter()
                .filter_map(|id| state.get(id))
                .filter(|o| state.location_of(&o.id) == Some(&loc.id))
                .map(|o| recognize::label(state, observer, o))
                .collect();
            if !spotted.is_empty() {
                out.push_str(&format!(
                    " These people can see you anyway: {}.",
                    spotted.join(", ")
                ));
            }
        }
    }
    let items: Vec<String> = visible_items(state, &loc.id)
        .into_iter()
        // In the dark only what gives off light shows.
        .filter(|i| !dark || flag(i, crate::light::LIT))
        .map(|i| format!("{} [{}]{}", i.name, i.id, crate::positions::suffix(i)))
        .collect();
    if !items.is_empty() {
        out.push_str("\nYou notice: ");
        out.push_str(&items.join(", "));
    }
    let exits: Vec<String> = visible_exits(state, &loc.id, observer)
        .into_iter()
        .map(|e| format!("{}{}", exit_label(state, e), crate::positions::suffix(e)))
        .collect();
    let spots = crate::positions::spots_at(state, &loc.id);
    if !spots.is_empty()
        || state
            .get(observer)
            .and_then(crate::positions::spot_of)
            .is_some()
    {
        match state.get(observer).and_then(crate::positions::spot_of) {
            Some(s) => out.push_str(&format!("\nYou are {s}.")),
            None => out.push_str("\nYou stand nowhere in particular."),
        }
        if !spots.is_empty() {
            out.push_str(&format!(" Spots here: {}.", spots.join("; ")));
        }
    }
    if !exits.is_empty() {
        out.push_str("\nWays out:\n- ");
        out.push_str(&exits.join("\n- "));
    }
    if let Some(me) = state.get(observer)
        && let Some(exit) = crate::perceive::watching(state, me)
    {
        let t = crate::perceive::through(exit);
        let how = match (t.sight, t.sound) {
            (true, _) => "watching and listening",
            (false, Some(_)) => "listening",
            (false, None) => "trying to watch, though nothing gets through",
        };
        out.push_str(&format!(
            "\nYou are {how} at {}: you perceive what happens beyond it. Moving away ends it.",
            exit.name
        ));
    }
    out
}

/// What can be seen through a way out from where it starts: the place beyond,
/// who is there and what lies about. None if sight doesn't get through.
pub fn glimpse(state: &WorldState, observer: &EntityId, exit: &Entity) -> Option<String> {
    let Some(ExitTarget::Location { id }) = &exit.target else {
        return None;
    };
    if !crate::perceive::through(exit).sight {
        return None;
    }
    let place = state.get(id)?;
    if crate::light::light_at(state, id) == crate::light::Light::Dark
        && !state
            .get(observer)
            .is_some_and(|o| crate::light::sees_in_dark(state, o))
    {
        return Some(format!(
            "Beyond it, {} [{}] lies in darkness.",
            place.name, place.id
        ));
    }
    let mut out = format!("Beyond it you can see {} [{}].", place.name, place.id);
    let people: Vec<String> = characters_at(state, id)
        .into_iter()
        .filter(|c| &c.id != observer && crate::visibility::sees(state, observer, &c.id))
        .map(|c| recognize::label(state, observer, c))
        .collect();
    if people.is_empty() {
        out.push_str(" Nobody is in view.");
    } else {
        out.push_str(&format!(" In view: {}.", people.join(", ")));
    }
    let items: Vec<String> = visible_items(state, id)
        .into_iter()
        .map(|i| i.name.clone())
        .collect();
    if !items.is_empty() {
        out.push_str(&format!(" You can make out {}.", items.join(", ")));
    }
    Some(out)
}

/// What a character sees on looking at one thing.
pub fn look_at(state: &WorldState, observer: &EntityId, target: &EntityId) -> String {
    let Some(e) = state.get(target) else {
        return "You don't see that here.".into();
    };
    if e.kind == EntityKind::Location {
        return look_around(state, observer);
    }
    let mut out = if e.kind == EntityKind::Character {
        format!(
            "{}: {}",
            recognize::label(state, observer, e),
            description(e)
        )
    } else {
        format!("{} [{}]: {}", e.name, e.id, description(e))
    };
    match e.kind {
        EntityKind::Exit => {
            out = format!("{}. {}", exit_label(state, e), description(e));
            if let Some(g) = glimpse(state, observer, e) {
                out = format!("{} {g}", out.trim_end());
            }
        }
        EntityKind::Character => {
            let worn: Vec<String> = e
                .equipped
                .values()
                .filter_map(|i| state.get(i))
                .map(|i| i.name.clone())
                .collect();
            if !worn.is_empty() {
                out.push_str(&format!(" Wearing or holding: {}.", worn.join(", ")));
            }
        }
        _ => {
            if flag(e, "container") {
                if flag(e, "closed") {
                    let lock = if flag(e, "locked") { " and locked" } else { "" };
                    out.push_str(&format!(" It is closed{lock}."));
                } else {
                    let inside: Vec<String> = state
                        .contents(&e.id)
                        .filter(|c| !is_hidden(c))
                        .map(|c| format!("{} [{}]", c.name, c.id))
                        .collect();
                    if inside.is_empty() {
                        out.push_str(" It is open and empty.");
                    } else {
                        out.push_str(&format!(" It is open. Inside: {}.", inside.join(", ")));
                    }
                }
            }
        }
    }
    out
}

/// A short list of what the observer carries.
pub fn inventory_line(state: &WorldState, who: &EntityId) -> String {
    let items: Vec<String> = state
        .contents(who)
        .map(|i| format!("{} [{}]", i.name, i.id))
        .collect();
    if items.is_empty() {
        "You are carrying nothing.".into()
    } else {
        format!("You are carrying: {}.", items.join(", "))
    }
}

pub fn name_of(state: &WorldState, id: &EntityId) -> String {
    state
        .get(id)
        .map(|e| e.name.clone())
        .unwrap_or_else(|| id.to_string())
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
    fn revealing_a_hidden_way_adds_only_new_finders() {
        let mut s = world();
        let ids = |v: &[&str]| v.iter().map(|&i| EntityId::from(i)).collect::<Vec<_>>();
        let door = |s: &WorldState| s.get(&"trapdoor_back".into()).unwrap().clone();
        assert!(
            reveal_exit(&door(&s), &ids(&["mara"])).is_none(),
            "not hidden"
        );
        s.apply(&StateOp::SetProp {
            entity: "trapdoor_back".into(),
            key: "hidden".into(),
            value: serde_json::json!(true),
        })
        .unwrap();
        let op = reveal_exit(&door(&s), &ids(&["mara"])).unwrap();
        s.apply(&op).unwrap();
        assert!(exit_seen(&door(&s), &"mara".into()));
        assert!(!exit_seen(&door(&s), &"wren".into()));
        assert!(reveal_exit(&door(&s), &ids(&["mara"])).is_none());
        let op = reveal_exit(&door(&s), &ids(&["mara", "wren"])).unwrap();
        s.apply(&op).unwrap();
        assert_eq!(
            crate::visibility::revealed_to(&door(&s)),
            ids(&["mara", "wren"])
        );
    }

    #[test]
    fn surroundings_and_the_map_of_places_been() {
        let mut s = world();
        let mara = EntityId::from("mara");
        let mv = |s: &mut WorldState, to: &str| {
            s.apply(&StateOp::MoveTo {
                entity: "mara".into(),
                container: to.into(),
            })
            .unwrap()
        };
        mv(&mut s, "tavern");
        s.apply(&StateOp::SetProp {
            entity: "tunnel".into(),
            key: "hidden".into(),
            value: serde_json::json!(true),
        })
        .unwrap();
        let here = surroundings(&s, &mara);
        assert!(here.starts_with("The Crooked Lantern [tavern]"), "{here}");
        let been: Vec<EntityId> = ["square", "tavern", "cellar", "nowhere"]
            .into_iter()
            .map(EntityId::from)
            .collect();
        let map = known_map(&s, &mara, &been);
        let lines: Vec<&str> = map.lines().collect();
        // Where she is isn't repeated; the others are, nearest first.
        assert_eq!(lines.len(), 3, "{map}");
        assert!(lines[1].starts_with("- Village Square [square]: "), "{map}");
        assert!(
            lines[1].contains("the path up to the shrine (north) to Hillside Shrine"),
            "{map}"
        );
        assert!(
            lines[2].starts_with(
                "- Tavern Cellar [cellar]: the cellar ladder (up) to The Crooked Lantern"
            ),
            "{map}"
        );
        assert!(
            !map.contains("old tunnel"),
            "hidden ways stay off the map: {map}"
        );
        assert_eq!(known_map(&s, &mara, &["tavern".into()]), "");
        // On the way somewhere.
        mv(&mut s, "trapdoor");
        assert_eq!(
            surroundings(&s, &mara),
            "You are on your way by the trapdoor behind the bar toward Tavern Cellar."
        );
    }

    #[test]
    fn hidden_and_closed_things_are_not_visible() {
        let mut s = world();
        s.apply(&StateOp::MoveTo {
            entity: "mara".into(),
            container: "cellar".into(),
        })
        .unwrap();
        let text = look_around(&s, &"mara".into());
        assert!(text.contains("[chest]") && text.contains("[lantern]"));
        assert!(!text.contains("amulet"), "{text}");
        assert!(look_at(&s, &"mara".into(), &"chest".into()).contains("closed and locked"));
        assert_eq!(find(&s, &"mara".into(), "the amulet"), None);

        s.apply(&StateOp::SetProp {
            entity: "chest".into(),
            key: "closed".into(),
            value: false.into(),
        })
        .unwrap();
        assert_eq!(
            find(&s, &"mara".into(), "silver amulet"),
            Some("amulet".into())
        );
    }

    #[test]
    fn find_by_id_name_and_partial() {
        let s = world();
        let mara: EntityId = "mara".into();
        assert_eq!(
            find(&s, &mara, "[square_tavern]"),
            Some("square_tavern".into())
        );
        assert_eq!(find(&s, &mara, "Wren"), Some("wren".into()));
        assert_eq!(find(&s, &mara, "tavern door"), Some("square_tavern".into()));
        assert_eq!(find(&s, &mara, "lockpick"), Some("lockpicks".into()));
        assert_eq!(find(&s, &mara, "Tobin"), None, "Tobin is in the tavern");
        let look = look_around(&s, &mara);
        let alias = recognize::alias(s.get(&"wren".into()).unwrap());
        assert!(
            look.contains(&format!("A freckled youth with ink-stained fingers and a sealed letter tucked in their belt [{alias}]"))
                && look.contains("to The Crooked Lantern [square_tavern]"),
            "{look}"
        );
        assert!(!look.contains("Mara Venn") && !look.contains("[wren]"));
        // Strangers can be named by handle or by how they look.
        assert_eq!(find(&s, &mara, &format!("[{alias}]")), Some("wren".into()));
        assert_eq!(find(&s, &mara, "the freckled youth"), Some("wren".into()));
    }
}
