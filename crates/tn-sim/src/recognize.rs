//! Names and recognition (design §6.1, §7.2).
//!
//! A character knows another by name only after an introduction: the world file
//! says who knows whom at the start, people learn names when someone says their
//! own name or is addressed by name, and the referee can introduce people.
//! Everyone else is seen by appearance ("a wiry woman in a green cloak") and
//! referred to by an opaque handle instead of their id, which would give the
//! name away.
//!
//! Perceptions are written with real names and rewritten for each observer just
//! before they are stored, so every rule and the referee can keep using names.

use serde_json::Value;
use tn_core::{Entity, EntityId, EntityKind, StateOp, WorldState};

use crate::describe::description;

const KNOWS: &str = "knows";

/// Whether `observer` knows `subject` by name. Everyone knows themselves; nobody
/// recognizes a disguised person.
pub fn knows(state: &WorldState, observer: &EntityId, subject: &EntityId) -> bool {
    if observer == subject {
        return true;
    }
    let Some(s) = state.get(subject) else {
        return true;
    };
    if s.kind != EntityKind::Character {
        return true;
    }
    if disguise(state, s).is_some() {
        return false;
    }
    known_ids(state, observer).iter().any(|k| k == subject)
}

fn known_ids(state: &WorldState, observer: &EntityId) -> Vec<EntityId> {
    state
        .get(observer)
        .and_then(|o| o.props.get(KNOWS))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(EntityId::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The state change that makes each of `observers` know `subject`, skipping any
/// who already do.
pub fn introduce(state: &WorldState, observers: &[EntityId], subject: &EntityId) -> Vec<StateOp> {
    let mut ops = Vec::new();
    for o in observers {
        if o == subject || state.get(o).is_none_or(|e| e.kind != EntityKind::Character) {
            continue;
        }
        let mut ids = known_ids(state, o);
        if ids.contains(subject) {
            continue;
        }
        ids.push(subject.clone());
        ops.push(StateOp::SetProp {
            entity: o.clone(),
            key: KNOWS.into(),
            value: Value::Array(ids.into_iter().map(|i| Value::String(i.0)).collect()),
        });
    }
    ops
}

/// Merge introductions so each observer gets one op with everything they learn.
pub fn introduce_all(state: &WorldState, pairs: &[(EntityId, EntityId)]) -> Vec<StateOp> {
    let mut work = state.clone();
    for (observer, subject) in pairs {
        let ops = introduce(&work, std::slice::from_ref(observer), subject);
        let _ = work.apply_all(&ops);
    }
    let mut ops = Vec::new();
    let mut seen: Vec<&EntityId> = Vec::new();
    for (observer, _) in pairs {
        if seen.contains(&observer) {
            continue;
        }
        seen.push(observer);
        let before = state.get(observer).and_then(|e| e.props.get(KNOWS));
        let after = work.get(observer).and_then(|e| e.props.get(KNOWS));
        if let Some(v) = after
            && before != after
        {
            ops.push(StateOp::SetProp {
                entity: observer.clone(),
                key: KNOWS.into(),
                value: v.clone(),
            });
        }
    }
    ops
}

/// What a worn or held item makes its wearer look like, if it is a disguise.
fn disguise<'a>(state: &'a WorldState, who: &Entity) -> Option<&'a str> {
    who.equipped
        .values()
        .filter_map(|i| state.get(i))
        .find_map(|i| i.prop_str("disguise"))
        .map(str::trim)
        .filter(|d| !d.is_empty())
}

/// A short look: the disguise if one is worn, the `looks` prop if set, otherwise
/// the first clause of the description. Lower case, with an article.
pub fn looks(state: &WorldState, who: &Entity) -> String {
    let raw = disguise(state, who)
        .map(str::to_owned)
        .or_else(|| who.prop_str("looks").map(str::to_owned))
        .unwrap_or_else(|| {
            let d = description(who);
            d.split(['.', ',', ';', ':', '\n'])
                .next()
                .unwrap_or("")
                .trim()
                .to_owned()
        });
    let raw = raw.trim().trim_end_matches('.');
    if raw.is_empty() {
        return "someone".into();
    }
    let mut chars = raw.chars();
    let first = chars.next().map(|c| c.to_lowercase().collect::<String>());
    let s = format!("{}{}", first.unwrap_or_default(), chars.as_str());
    let lower = s.to_lowercase();
    if ["a ", "an ", "the ", "someone", "somebody"]
        .iter()
        .any(|a| lower.starts_with(a))
    {
        s
    } else {
        let article = if lower.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        format!("{article} {s}")
    }
}

/// An opaque handle for referring to someone you don't know by name.
pub fn alias(who: &Entity) -> String {
    let h = who.id.as_str().bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    format!("person_{:04x}", h & 0xffff)
}

/// How `observer` sees `subject` in a listing: name and id when known, otherwise
/// appearance and handle.
pub fn label(state: &WorldState, observer: &EntityId, subject: &Entity) -> String {
    if knows(state, observer, &subject.id) {
        format!("{} [{}]", subject.name, subject.id)
    } else {
        format!(
            "{} [{}]",
            capitalize(&looks(state, subject)),
            alias(subject)
        )
    }
}

/// The character a handle stands for, if it is someone's handle.
pub fn by_alias<'a>(state: &'a WorldState, handle: &str) -> Option<&'a Entity> {
    if !handle.starts_with("person_") {
        return None;
    }
    state
        .entities
        .values()
        .find(|e| e.kind == EntityKind::Character && alias(e) == handle)
}

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// The words of a name that can stand for the person on their own: "Mara Venn"
/// is also "Mara" and "Venn"; "Sister Ada" is also "Ada".
pub fn name_words(name: &str) -> Vec<&str> {
    const TITLES: &[&str] = &[
        "Sister", "Brother", "Mother", "Father", "Sir", "Lady", "Lord", "Master", "Mistress",
        "Old", "Young", "The",
    ];
    name.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| w.len() >= 3 && !TITLES.contains(w))
        .filter(|w| w.chars().next().is_some_and(char::is_uppercase))
        .collect()
}

/// Whether `text` mentions `name` (in full or by one of its words) as a whole word.
pub fn mentions(text: &str, name: &str) -> bool {
    std::iter::once(name)
        .chain(name_words(name))
        .any(|w| find_word(text, w, 0).is_some())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The byte offset of the next whole-word occurrence of `word` at or after `from`.
fn find_word(text: &str, word: &str, from: usize) -> Option<usize> {
    let mut start = from;
    while let Some(i) = text.get(start..)?.find(word) {
        let at = start + i;
        let end = at + word.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return Some(at);
        }
        start = at + word.len().max(1);
    }
    None
}

/// Spans of `text` outside quotation marks: spoken words keep their names, since
/// hearing a name is how you learn it.
fn unquoted_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut inside = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        let opens = c == '“' || (c == '"' && !inside);
        let closes = c == '”' || (c == '"' && inside);
        if !inside && opens {
            spans.push((start, i));
            inside = true;
        } else if inside && closes {
            inside = false;
            start = i + c.len_utf8();
        }
    }
    if !inside {
        spans.push((start, text.len()));
    }
    spans
}

/// Whether position `at` begins a sentence.
fn sentence_start(text: &str, at: usize) -> bool {
    let before = text[..at].trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with(['.', '!', '?', '\n', ':', '-', '(', '['])
}

/// Rewrite `text` for `observer`: people they don't know by name appear as what
/// they look like ("a wiry woman", then "the wiry woman"), and their ids become
/// handles.
pub fn for_observer(state: &WorldState, observer: &EntityId, text: &str) -> String {
    let strangers: Vec<&Entity> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && !knows(state, observer, &e.id))
        .collect();
    if strangers.is_empty() {
        return text.to_owned();
    }
    // Name words the observer would read as someone they do know stay as they are.
    let known_words: Vec<&str> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && knows(state, observer, &e.id))
        .flat_map(|e| name_words(&e.name))
        .collect();
    // A word shared by several people's names (a family name) says nothing
    // about which of them is meant, so only their full names are rewritten.
    let mut word_count: std::collections::BTreeMap<&str, usize> = Default::default();
    for e in state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character)
    {
        for w in name_words(&e.name) {
            *word_count.entry(w).or_default() += 1;
        }
    }
    let mut out = text.to_owned();
    for s in strangers {
        out = out.replace(&format!("[{}]", s.id), &format!("[{}]", alias(s)));
        let look = looks(state, s);
        let definite = ["a ", "an "]
            .iter()
            .find_map(|a| look.strip_prefix(a))
            .map(|rest| format!("the {rest}"))
            .unwrap_or_else(|| look.clone());
        let mut patterns: Vec<&str> = vec![s.name.as_str()];
        patterns.extend(
            name_words(&s.name)
                .into_iter()
                .filter(|w| !known_words.contains(w) && word_count.get(w) == Some(&1)),
        );
        let mut first = !out.contains(&look) && !out.contains(&capitalize(&look));
        for p in patterns {
            let mut result = String::with_capacity(out.len());
            let mut last = 0;
            for (a, b) in unquoted_spans(&out) {
                let mut pos = a;
                while let Some(at) = find_word(&out[..b], p, pos) {
                    result.push_str(&out[last..at]);
                    let phrase = if first { &look } else { &definite };
                    first = false;
                    if sentence_start(&out, at) {
                        result.push_str(&capitalize(phrase));
                    } else {
                        result.push_str(phrase);
                    }
                    last = at + p.len();
                    pos = last;
                }
            }
            result.push_str(&out[last..]);
            out = result;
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
    fn strangers_appear_by_their_looks() {
        let s = world();
        let mara = EntityId::from("mara");
        let tobin = EntityId::from("tobin");
        assert!(!knows(&s, &mara, &tobin));
        let t = s.get(&tobin).unwrap();
        assert_eq!(
            looks(&s, t),
            "a broad-shouldered man with a short beard and a merchant's good boots"
        );
        let text = "Tobin Hale [tobin] sets down his drink. Tobin watches you.";
        let seen = for_observer(&s, &mara, text);
        assert_eq!(
            seen,
            format!(
                "A broad-shouldered man with a short beard and a merchant's good boots [{}] sets down his drink. \
                 The broad-shouldered man with a short beard and a merchant's good boots watches you.",
                alias(t)
            )
        );
        // Spoken names stay: hearing them is how you learn them.
        let said = for_observer(&s, &mara, "Tobin says: \"I'm Tobin.\"");
        assert!(said.starts_with("A broad-shouldered man"));
        assert!(said.ends_with("\"I'm Tobin.\""));
    }

    #[test]
    fn introductions_teach_names() {
        let mut s = world();
        let mara = EntityId::from("mara");
        let tobin = EntityId::from("tobin");
        let ops = introduce_all(&s, &[(mara.clone(), tobin.clone())]);
        s.apply_all(&ops).unwrap();
        assert!(knows(&s, &mara, &tobin));
        assert!(!knows(&s, &tobin, &mara));
        assert_eq!(for_observer(&s, &mara, "Tobin nods."), "Tobin nods.");
        // Again: nothing to do.
        assert!(introduce_all(&s, &[(mara, tobin)]).is_empty());
    }

    #[test]
    fn disguises_hide_who_you_are() {
        let mut s = world();
        let ops = vec![
            StateOp::Create {
                id: "hood".into(),
                kind: EntityKind::Item,
                name: "a deep hood".into(),
                container: Some("tobin".into()),
                props: [(
                    "disguise".to_owned(),
                    Value::String("a hooded stranger".into()),
                )]
                .into_iter()
                .collect(),
            },
            StateOp::Equip {
                character: "tobin".into(),
                item: "hood".into(),
                slot: "head".into(),
            },
        ];
        s.apply_all(&ops).unwrap();
        s.apply_all(&introduce(&s, &["mara".into()], &"tobin".into()))
            .unwrap();
        assert!(!knows(&s, &"mara".into(), &"tobin".into()));
        assert_eq!(
            for_observer(&s, &"mara".into(), "Tobin waits."),
            "A hooded stranger waits."
        );
    }

    #[test]
    fn mentions_whole_words_only() {
        assert!(mentions("Hello, I'm Mara.", "Mara Venn"));
        assert!(!mentions("Marathon", "Mara Venn"));
        assert!(mentions("Ada, are you there?", "Sister Ada"));
        assert!(!mentions("Sister, please", "Sister Ada"));
    }
}
