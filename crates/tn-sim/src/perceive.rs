//! Default perception rules (design §6.1): who perceives an event and how.
//!
//! - Everyone present sees actions and hears normal speech.
//! - A whisper reaches its target; others present only see that it happened.
//! - A shout is also heard, muffled, in neighbouring locations.
//! - The actor always gets their own second-person account.
//! - Nobody sees someone hidden or invisible from them (see [`crate::visibility`]):
//!   an unseen speaker is an unseen voice, an invisible walker is footsteps, and
//!   an unseen actor's deeds reach only those the referee names.

use std::collections::BTreeMap;

use tn_core::{EntityId, ExitTarget, Fidelity, PerceptionDraft, Sense, Volume, WorldState};

use crate::describe::{characters_at, exits_at, look_around, name_of};
use crate::visibility::{is_invisible, sees};

fn draft(observer: &EntityId, channel: Sense, fidelity: Fidelity, text: String) -> PerceptionDraft {
    PerceptionDraft {
        observer: observer.clone(),
        channel,
        fidelity,
        text,
    }
}

/// Characters at the same location as `who`, excluding `who`.
pub fn bystanders(state: &WorldState, who: &EntityId) -> Vec<EntityId> {
    let Some(loc) = state.location_of(who) else {
        return Vec::new();
    };
    characters_at(state, loc)
        .into_iter()
        .map(|c| c.id.clone())
        .filter(|c| c != who)
        .collect()
}

/// Locations one exit away.
pub fn neighbours(state: &WorldState, loc: &EntityId) -> Vec<EntityId> {
    let mut out: Vec<EntityId> = exits_at(state, loc)
        .into_iter()
        .filter_map(|e| match &e.target {
            Some(ExitTarget::Location { id }) => Some(id.clone()),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn speech(
    state: &WorldState,
    speaker: &EntityId,
    text: &str,
    volume: Volume,
    to: Option<&EntityId>,
) -> Vec<PerceptionDraft> {
    let who = name_of(state, speaker);
    let target = to.map(|t| name_of(state, t));
    let to_you = |t: &str| format!(" to {t}");
    let mut out = Vec::new();
    let verb = match volume {
        Volume::Whisper => "whisper",
        Volume::Normal => "say",
        Volume::Shout => "shout",
    };
    out.push(draft(
        speaker,
        Sense::Proprioception,
        Fidelity::Full,
        format!(
            "You {verb}{}: \"{text}\"",
            target.as_deref().map(to_you).unwrap_or_default()
        ),
    ));
    for b in bystanders(state, speaker) {
        let is_target = to == Some(&b);
        if !sees(state, &b, speaker) {
            let addressee = if is_target {
                " to you".to_owned()
            } else {
                target.as_deref().map(to_you).unwrap_or_default()
            };
            if volume == Volume::Whisper && !is_target {
                continue;
            }
            out.push(draft(
                &b,
                Sense::Sound,
                Fidelity::Full,
                format!("An unseen voice {verb}s{addressee}: \"{text}\""),
            ));
            continue;
        }
        let p = match volume {
            Volume::Whisper if !is_target => draft(
                &b,
                Sense::Sight,
                Fidelity::Partial,
                format!(
                    "{who} whispers something{}.",
                    target.as_deref().map(to_you).unwrap_or_default()
                ),
            ),
            _ => {
                let addressee = if is_target {
                    " to you".to_owned()
                } else {
                    target.as_deref().map(to_you).unwrap_or_default()
                };
                draft(
                    &b,
                    Sense::Sound,
                    Fidelity::Full,
                    format!("{who} {verb}s{addressee}: \"{text}\""),
                )
            }
        };
        out.push(p);
    }
    if volume == Volume::Shout
        && let Some(loc) = state.location_of(speaker)
    {
        let place = name_of(state, loc);
        for n in neighbours(state, loc) {
            for c in characters_at(state, &n) {
                out.push(draft(
                    &c.id,
                    Sense::Sound,
                    Fidelity::Muffled,
                    format!("From the direction of {place}, someone shouts: \"{text}\""),
                ));
            }
        }
    }
    out
}

/// An action's outcome: the actor's own account, what onlookers see, and any
/// per-observer overrides from the resolver (an empty override means that
/// observer noticed nothing).
pub fn outcome(
    state: &WorldState,
    actor: &EntityId,
    actor_text: &str,
    public_text: &str,
    overrides: &BTreeMap<EntityId, String>,
) -> Vec<PerceptionDraft> {
    outcome_across(state, state, actor, actor_text, public_text, overrides)
}

/// [`outcome`] for an action that may change who can see the actor: onlookers
/// who could see them before or after it see the public text. Those who can't
/// see them perceive only what the resolver gave them by name.
pub fn outcome_across(
    state: &WorldState,
    after: &WorldState,
    actor: &EntityId,
    actor_text: &str,
    public_text: &str,
    overrides: &BTreeMap<EntityId, String>,
) -> Vec<PerceptionDraft> {
    let mut out = Vec::new();
    if !actor_text.trim().is_empty() {
        out.push(draft(
            actor,
            Sense::Proprioception,
            Fidelity::Full,
            actor_text.trim().to_owned(),
        ));
    }
    for b in bystanders(state, actor) {
        let seen = sees(state, &b, actor) || sees(after, &b, actor);
        let text = match overrides.get(&b) {
            Some(t) => t.as_str(),
            None if seen => public_text,
            None => "",
        }
        .trim();
        if !text.is_empty() {
            out.push(draft(&b, Sense::Sight, Fidelity::Full, text.to_owned()));
        }
    }
    out
}

/// A character sets off through an exit: those left behind see them go, and the
/// traveller knows they are on their way. `before` is the state before they left.
pub fn departure(before: &WorldState, mover: &EntityId, exit_name: &str) -> Vec<PerceptionDraft> {
    let who = name_of(before, mover);
    let mut out = Vec::new();
    let invisible = before.get(mover).is_some_and(|m| is_invisible(before, m));
    for b in bystanders(before, mover) {
        if sees(before, &b, mover) {
            out.push(draft(
                &b,
                Sense::Sight,
                Fidelity::Full,
                format!("{who} leaves by {exit_name}."),
            ));
        } else if invisible {
            out.push(draft(
                &b,
                Sense::Sound,
                Fidelity::Partial,
                format!("You hear footsteps heading toward {exit_name}."),
            ));
        }
    }
    out.push(draft(
        mover,
        Sense::Proprioception,
        Fidelity::Full,
        format!("You set off by {exit_name}."),
    ));
    out
}

/// A traveller reaches the end of an exit. `after` is the state once they have
/// arrived; `from` is where they came from. Those present see them arrive, and the
/// traveller sees the new place.
pub fn arrival(after: &WorldState, mover: &EntityId, from: &str) -> Vec<PerceptionDraft> {
    let who = name_of(after, mover);
    let mut out = Vec::new();
    for b in bystanders(after, mover) {
        if sees(after, &b, mover) {
            out.push(draft(
                &b,
                Sense::Sight,
                Fidelity::Full,
                format!("{who} arrives from {from}."),
            ));
        } else {
            out.push(draft(
                &b,
                Sense::Sound,
                Fidelity::Partial,
                format!("You hear footsteps arriving from {from}, but see nobody."),
            ));
        }
    }
    out.push(draft(
        mover,
        Sense::Sight,
        Fidelity::Full,
        format!("You arrive.\n{}", look_around(after, mover)),
    ));
    out
}

/// A newly built character entering the world (design §11.3): those nearby
/// see `arrival`; the newcomer takes in where they are.
pub fn entrance(after: &WorldState, mover: &EntityId, arrival: &str) -> Vec<PerceptionDraft> {
    let who = name_of(after, mover);
    let seen = if arrival.trim().is_empty() {
        format!("{who} arrives.")
    } else {
        arrival.trim().to_owned()
    };
    let mut out = Vec::new();
    for b in bystanders(after, mover) {
        if sees(after, &b, mover) {
            out.push(draft(&b, Sense::Sight, Fidelity::Full, seen.clone()));
        }
    }
    out.push(draft(
        mover,
        Sense::Sight,
        Fidelity::Full,
        format!("You enter the story.\n{}", look_around(after, mover)),
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tn_core::StateOp;

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    fn texts(ps: &[PerceptionDraft], who: &str) -> Vec<String> {
        ps.iter()
            .filter(|p| p.observer.as_str() == who)
            .map(|p| p.text.clone())
            .collect()
    }

    #[test]
    fn whisper_and_shout() {
        let s = world(); // mara and wren in the square; tobin and hollis in the tavern
        let w = speech(
            &s,
            &"mara".into(),
            "meet me later",
            Volume::Whisper,
            Some(&"wren".into()),
        );
        assert_eq!(
            texts(&w, "wren"),
            ["Mara Venn whispers to you: \"meet me later\""]
        );
        assert!(texts(&w, "tobin").is_empty());

        let sh = speech(&s, &"mara".into(), "Help!", Volume::Shout, None);
        assert_eq!(
            texts(&sh, "tobin"),
            ["From the direction of Village Square, someone shouts: \"Help!\""]
        );
        assert_eq!(texts(&sh, "ada").len(), 1);
        assert!(texts(&sh, "mara")[0].starts_with("You shout"));
    }

    #[test]
    fn whisper_seen_but_not_heard_by_bystanders() {
        let mut s = world();
        s.apply(&StateOp::MoveTo {
            entity: "tobin".into(),
            container: "square".into(),
        })
        .unwrap();
        let w = speech(
            &s,
            &"mara".into(),
            "secret",
            Volume::Whisper,
            Some(&"wren".into()),
        );
        let t = texts(&w, "tobin");
        assert_eq!(t, ["Mara Venn whispers something to Wren."]);
    }

    #[test]
    fn movement_perceptions() {
        let before = world();
        let ps = departure(&before, &"mara".into(), "the tavern door");
        assert_eq!(texts(&ps, "wren"), ["Mara Venn leaves by the tavern door."]);
        assert!(texts(&ps, "tobin").is_empty());
        let mut after = before.clone();
        after
            .apply(&StateOp::MoveTo {
                entity: "mara".into(),
                container: "tavern".into(),
            })
            .unwrap();
        let ps = arrival(&after, &"mara".into(), "Village Square");
        assert_eq!(
            texts(&ps, "tobin"),
            ["Mara Venn arrives from Village Square."]
        );
        assert!(texts(&ps, "mara")[0].contains("The Crooked Lantern [tavern]"));
    }

    #[test]
    fn outcome_overrides_hide_from_some() {
        let s = world();
        let mut o = BTreeMap::new();
        o.insert(EntityId::from("wren"), String::new());
        let ps = outcome(&s, &"mara".into(), "You palm a coin.", "Mara fidgets.", &o);
        assert_eq!(ps.len(), 1);
    }
}
