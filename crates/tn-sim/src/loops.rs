//! Catching a character stuck in a loop: looking at the same thing, or
//! trying the same action, over and over while nothing else happens.
//!
//! A mind keeps the actions it has committed to. When the latest ones are
//! all the same and nobody else has done anything the character noticed
//! since, its next prompt says so and suggests something else; if it picks
//! the same action anyway, it is told no once, and a look it still insists
//! on becomes waiting until something happens.

use tn_core::{EntityId, Intent};

/// What the character typed for "look around" when a model fills `at`
/// with a placeholder.
pub fn is_nothing(at: &str) -> bool {
    matches!(
        at.trim().to_lowercase().as_str(),
        "null"
            | "none"
            | "nil"
            | "nothing"
            | "around"
            | "here"
            | "surroundings"
            | "room"
            | "undefined"
            | "-"
    )
}

/// One committed action, as far as repetition goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Done {
    pub key: String,
    /// "looked around", "tried to search the shelves".
    pub what: String,
    pub look: bool,
}

/// `intent` as a repeatable action, or `None` for those that are fine to
/// repeat (waiting, choosing, saving, going back in time).
pub fn done(intent: &Intent) -> Option<Done> {
    let norm = |s: &str| {
        s.trim()
            .trim_end_matches(|c: char| c.is_ascii_punctuation())
            .to_lowercase()
    };
    let id = |e: &EntityId| norm(e.as_str());
    let (key, what, look) = match intent {
        Intent::Look { at: None } => ("look".into(), "looked around".into(), true),
        Intent::Look { at: Some(a) } => (format!("look:{}", id(a)), format!("looked at {a}"), true),
        Intent::Act { description } => (
            format!("act:{}", norm(description)),
            format!("tried to {}", description.trim().trim_end_matches('.')),
            false,
        ),
        Intent::Say { text, to, .. } => (
            format!(
                "say:{}:{}",
                to.as_ref().map(id).unwrap_or_default(),
                norm(text)
            ),
            format!("said \"{}\"", text.trim()),
            false,
        ),
        Intent::Use {
            item,
            target,
            description,
        } => (
            format!(
                "use:{}:{}:{}",
                id(item),
                target.as_ref().map(id).unwrap_or_default(),
                description.as_deref().map(norm).unwrap_or_default()
            ),
            format!("used {item}"),
            false,
        ),
        Intent::Take { item } => (
            format!("take:{}", id(item)),
            format!("tried to take {item}"),
            false,
        ),
        Intent::Approach { to } => (
            format!("approach:{}", norm(to)),
            format!("moved over to {to}"),
            false,
        ),
        Intent::Move { exit } => (
            format!("move:{}", id(exit)),
            format!("tried to leave by {exit}"),
            false,
        ),
        Intent::Message { channel, text } => (
            format!("message:{}:{}", id(channel), norm(text)),
            format!("sent \"{}\"", text.trim()),
            false,
        ),
        _ => return None,
    };
    Some(Done { key, what, look })
}

/// How many times in a row the last action was done, and what it was.
pub fn streak(history: &[Done]) -> Option<(&Done, usize)> {
    let last = history.last()?;
    let n = history
        .iter()
        .rev()
        .take_while(|d| d.key == last.key)
        .count();
    Some((last, n))
}

/// Whether doing `last` again, after `n` in a row with nothing else
/// happening, is a loop: one repeat for a look (it can't show anything new),
/// two for anything else (a second try can be reasonable).
pub fn stuck(last: &Done, n: usize) -> bool {
    n >= if last.look { 1 } else { 2 }
}

/// The reminder put in the character's prompt when they are stuck.
pub fn reminder(last: &Done, n: usize) -> String {
    let done = match n {
        1 => format!("just {}", last.what),
        n => format!("{} {n} times in a row", last.what),
    };
    let tail = if last.look {
        "Looking again will show you exactly the same thing."
    } else {
        "Doing it again is unlikely to turn out differently."
    };
    format!(
        "\n\nNote: you have {done} and nothing else has happened since. {tail} Do something different: \
         talk to someone, go somewhere, use or examine something else, or wait until something happens \
         (wait with until=disturbed)."
    )
}

/// The answer to a model that picks the looping action anyway.
pub fn refusal(last: &Done) -> String {
    format!(
        "You have already {} and nothing has changed since. Choose a different action \
         (or wait with until=disturbed for something to happen).",
        last.what
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(at: Option<&str>) -> Intent {
        Intent::Look {
            at: at.map(EntityId::from),
        }
    }

    #[test]
    fn streaks_and_thresholds() {
        let mut h: Vec<Done> = Vec::new();
        assert!(streak(&h).is_none());
        h.push(done(&look(Some("chest"))).unwrap());
        let (d, n) = streak(&h).unwrap();
        assert!(stuck(d, n), "a second identical look is pointless");
        h.push(
            done(&Intent::Act {
                description: "Search the shelves.".into(),
            })
            .unwrap(),
        );
        let (d, n) = streak(&h).unwrap();
        assert!(!stuck(d, n), "one more try is fine");
        h.push(
            done(&Intent::Act {
                description: "search the shelves".into(),
            })
            .unwrap(),
        );
        let (d, n) = streak(&h).unwrap();
        assert_eq!(n, 2);
        assert!(stuck(d, n));
        assert!(
            reminder(d, n).contains("tried to search the shelves 2 times in a row"),
            "{}",
            reminder(d, n)
        );
        assert!(
            done(&Intent::Wait {
                duration: tn_core::WorldDuration::minutes(1),
                until: tn_core::WaitUntil::Anything
            })
            .is_none()
        );
        assert!(is_nothing(" Null ") && is_nothing("around") && !is_nothing("chest"));
    }
}
