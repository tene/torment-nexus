//! How characters feel about each other.
//!
//! Each character's `feelings` prop maps the ids of people they have an
//! opinion of to a score from -3 (hatred) to +3 (devotion) and a short reason.
//! It is theirs: their own mind changes it with the `regard` tool, the
//! referee sees it when ruling (persuasion, deals, lies, who takes whose side),
//! and only they and the referee see it. Nobody's feelings change by
//! themselves.

use serde_json::{Value, json};
use tn_core::{Entity, EntityId, EntityKind, StateOp, WorldState};

pub const FEELINGS: &str = "feelings";
/// The title of the private record a mind's `regard` call leaves, which the
/// engine turns into a change to the `feelings` prop.
pub const REGARD: &str = "Regard";

const WORDS: [&str; 7] = [
    "hatred", "hostile", "wary", "neutral", "friendly", "warm", "devoted",
];

/// A word for a score: -3 "hatred" to +3 "devoted".
pub fn word(score: i64) -> &'static str {
    WORDS[(score.clamp(-3, 3) + 3) as usize]
}

/// What `who` feels about others, by id: (score, why).
pub fn feelings(who: &Entity) -> Vec<(EntityId, i64, String)> {
    who.props
        .get(FEELINGS)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(id, v)| {
                    (
                        EntityId::from(id.as_str()),
                        v["score"].as_i64().unwrap_or(0).clamp(-3, 3),
                        v["why"].as_str().unwrap_or("").trim().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// How `who` feels about `other`, if they have an opinion.
pub fn score(state: &WorldState, who: &EntityId, other: &EntityId) -> Option<i64> {
    state
        .get(who)
        .map(feelings)?
        .into_iter()
        .find(|(id, ..)| id == other)
        .map(|(_, s, _)| s)
}

/// The person `who` means by `reference`: someone here, anyone by id or the
/// handle they're shown as, or someone they know by name.
pub fn resolve(state: &WorldState, who: &EntityId, reference: &str) -> Option<EntityId> {
    let is_person = |id: &EntityId| {
        state
            .get(id)
            .is_some_and(|e| e.kind == EntityKind::Character)
    };
    if let Some(id) = crate::describe::find(state, who, reference).filter(is_person) {
        return Some(id);
    }
    let r = reference.trim().trim_matches(['[', ']']);
    let id = EntityId::from(r);
    if is_person(&id) {
        return Some(id);
    }
    if let Some(e) = crate::recognize::by_alias(state, r) {
        return Some(e.id.clone());
    }
    let want = crate::describe::normalize(r);
    state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && &e.id != who)
        .filter(|e| crate::recognize::knows(state, who, &e.id))
        .find(|e| crate::describe::normalize(&e.name) == want)
        .map(|e| e.id.clone())
}

/// The change for `who` now feeling `score` about the person they mean by
/// `reference`, because `why`.
pub fn regard(
    state: &WorldState,
    who: &EntityId,
    reference: &str,
    score: i64,
    why: &str,
) -> Result<StateOp, String> {
    let me = state.get(who).ok_or("you don't exist")?;
    let other = resolve(state, who, reference)
        .filter(|o| o != who)
        .ok_or_else(|| format!("nobody you know of called \"{reference}\""))?;
    let mut all = me
        .props
        .get(FEELINGS)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    all.insert(
        other.as_str().to_owned(),
        json!({"score": score.clamp(-3, 3), "why": why.trim()}),
    );
    Ok(StateOp::SetProp {
        entity: who.clone(),
        key: FEELINGS.into(),
        value: Value::Object(all),
    })
}

/// The lines for `who`'s own prompt: how they feel about each person, as
/// they see them. Empty if they have no opinions yet.
pub fn lines(state: &WorldState, who: &EntityId) -> String {
    let Some(me) = state.get(who) else {
        return String::new();
    };
    let mut fs = feelings(me);
    if fs.is_empty() {
        return String::new();
    }
    fs.sort_by_key(|(_, s, _)| -s.abs());
    let rows: Vec<String> = fs
        .into_iter()
        .filter_map(|(id, s, why)| {
            let other = state.get(&id)?;
            let label = crate::recognize::label(state, who, other);
            let why = if why.is_empty() {
                String::new()
            } else {
                format!(": {why}")
            };
            Some(format!("{label}: {s:+} {}{why}", word(s)))
        })
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    format!(
        "How you feel about people (change it with the regard tool when they give you reason):\n- {}",
        rows.join("\n- ")
    )
}

/// For the referee: how the people at a place feel about each other.
pub fn among(state: &WorldState, people: &[&Entity]) -> Vec<String> {
    let mut out = Vec::new();
    for a in people {
        for (id, s, why) in feelings(a) {
            if people.iter().any(|b| b.id == id) {
                let why = if why.is_empty() {
                    String::new()
                } else {
                    format!(" ({why})")
                };
                out.push(format!(
                    "{} [{}] toward {} [{}]: {s:+} {}{why}",
                    a.name,
                    a.id,
                    crate::describe::name_of(state, &id),
                    id,
                    word(s)
                ));
            }
        }
    }
    out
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
    fn feelings_are_kept_and_shown_as_the_holder_sees_people() {
        let mut s = world(); // mara and wren in the square; tobin in the tavern
        let mara = EntityId::from("mara");
        let op = regard(&s, &mara, "wren", 2, "shared her bread with me").unwrap();
        s.apply_all(&[op]).unwrap();
        // Someone elsewhere, by id.
        let op = regard(&s, &mara, "tobin", -1, "watered the ale").unwrap();
        s.apply_all(&[op]).unwrap();
        assert_eq!(score(&s, &mara, &"wren".into()), Some(2));
        assert!(regard(&s, &mara, "nobody at all", 1, "").is_err());
        let shown = lines(&s, &mara);
        assert!(
            shown.contains(": +2 warm: shared her bread with me"),
            "{shown}"
        );
        assert!(shown.contains("-1 wary: watered the ale"), "{shown}");
        let wren = s.get(&"wren".into()).unwrap().clone();
        let m = s.get(&mara).unwrap().clone();
        let seen = among(&s, &[&m, &wren]);
        assert_eq!(seen.len(), 1, "only people present: {seen:?}");
        assert!(seen[0].contains("toward") && seen[0].contains("+2 warm"));
    }
}
