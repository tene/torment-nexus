//! Default perception rules (design §6.1): who perceives an event and how.
//!
//! - Everyone present sees actions and hears normal speech.
//! - A whisper reaches its target; others present only see that it happened.
//! - A shout is also heard, muffled, in neighbouring locations.
//! - The actor always gets their own second-person account.
//! - Nobody sees someone hidden or invisible from them (see [`crate::visibility`]):
//!   an unseen speaker is an unseen voice, an invisible walker is footsteps, and
//!   an unseen actor's deeds reach only those the referee names.
//! - Someone watching or listening at a way out (`watching` = the exit's id)
//!   perceives what happens on its far side, as far as the exit lets sight
//!   and sound through (its `through` prop; see [`through`]).

use std::collections::BTreeMap;

use tn_core::{
    Entity, EntityId, EntityKind, ExitTarget, Fidelity, PerceptionDraft, Sense, Volume, WorldState,
};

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

/// A character's prop naming the way out they are watching or listening at.
pub const WATCHING: &str = "watching";
/// An exit's prop saying what passes through it: "open" (sight and sound),
/// "sound", "muffled" or "none".
pub const THROUGH: &str = "through";

/// What gets through an exit to someone watching or listening at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Through {
    pub sight: bool,
    /// How clearly sound carries, if at all.
    pub sound: Option<Fidelity>,
}

/// What an exit lets through, from its `through` prop. Unset: a closed way
/// muffles sound; an open one lets everything through, unless it is a long way
/// (more than half a minute's travel), which carries nothing.
pub fn through(exit: &Entity) -> Through {
    let open = Through {
        sight: true,
        sound: Some(Fidelity::Full),
    };
    let muffled = Through {
        sight: false,
        sound: Some(Fidelity::Muffled),
    };
    let none = Through {
        sight: false,
        sound: None,
    };
    match exit.prop_str(THROUGH).map(|t| t.trim().to_lowercase()) {
        Some(t) if t == "open" || t == "sight" || t == "all" => open,
        Some(t) if t == "sound" => Through {
            sight: false,
            sound: Some(Fidelity::Full),
        },
        Some(t) if t == "muffled" => muffled,
        Some(t) if t == "none" || t == "nothing" => none,
        _ => {
            let far = exit
                .props
                .get("travel_secs")
                .and_then(|v| v.as_i64())
                .is_some_and(|t| t > 30);
            let closed = exit.props.get("closed").and_then(|v| v.as_bool()) == Some(true);
            if far {
                none
            } else if closed {
                muffled
            } else {
                open
            }
        }
    }
}

/// The exit `who` is watching or listening at, if it is still a way out of
/// where they stand.
pub fn watching<'a>(state: &'a WorldState, who: &Entity) -> Option<&'a Entity> {
    let exit = state.get(&who.prop_str(WATCHING)?.into())?;
    (exit.kind == EntityKind::Exit && exit.container.as_ref() == state.location_of(&who.id))
        .then_some(exit)
}

/// Characters elsewhere watching or listening into `loc`, with the way they
/// are at and what it lets through. Only those it lets something through.
pub fn watchers<'a>(
    state: &'a WorldState,
    loc: &EntityId,
) -> Vec<(&'a Entity, &'a Entity, Through)> {
    state
        .entities
        .values()
        .filter(|c| c.kind == EntityKind::Character && c.props.contains_key(WATCHING))
        .filter_map(|c| {
            let exit = watching(state, c)?;
            match &exit.target {
                Some(ExitTarget::Location { id }) if id == loc => {}
                _ => return None,
            }
            let t = through(exit);
            (t.sight || t.sound.is_some()).then_some((c, exit, t))
        })
        .collect()
}

/// What watchers of `actor`'s place perceive of something they do that people
/// there `seen` (third person), skipping anyone in `skip`.
pub fn seen_beyond(
    state: &WorldState,
    actor: &EntityId,
    seen: &str,
    skip: &[PerceptionDraft],
) -> Vec<PerceptionDraft> {
    let Some(loc) = state.location_of(actor) else {
        return Vec::new();
    };
    let seen = seen.trim();
    if seen.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (w, exit, t) in watchers(state, loc) {
        if &w.id == actor || skip.iter().any(|p| p.observer == w.id) {
            continue;
        }
        if t.sight && sees(state, &w.id, actor) {
            out.push(draft(
                &w.id,
                Sense::Sight,
                Fidelity::Full,
                format!("Through {}: {seen}", exit.name),
            ));
        } else if let Some(f) = t.sound {
            out.push(draft(
                &w.id,
                Sense::Sound,
                f,
                format!("From beyond {}, you hear someone moving about.", exit.name),
            ));
        }
    }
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
            // Close enough to catch the words.
            Volume::Whisper if !is_target && crate::positions::near(state, &b, speaker) => draft(
                &b,
                Sense::Sound,
                Fidelity::Partial,
                format!(
                    "Standing close by, you catch {who} whispering{}: \"{text}\"",
                    target.as_deref().map(to_you).unwrap_or_default()
                ),
            ),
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
    let listening = state
        .location_of(speaker)
        .map(|loc| watchers(state, loc))
        .unwrap_or_default();
    for (w, exit, t) in &listening {
        let Some(f) = t.sound else { continue };
        if out.iter().any(|p| p.observer == w.id) {
            continue;
        }
        let is_target = to == Some(&w.id);
        let shown = if t.sight && sees(state, &w.id, speaker) {
            who.clone()
        } else {
            "someone".to_owned()
        };
        let text = match (volume, f) {
            (Volume::Whisper, _) if !is_target => {
                if t.sight && shown != "someone" {
                    format!("Through {}: {shown} whispers something.", exit.name)
                } else {
                    continue;
                }
            }
            (Volume::Normal, Fidelity::Muffled) => format!(
                "From beyond {}, you hear muffled voices, too faint to make out.",
                exit.name
            ),
            _ => format!(
                "From beyond {}, {shown} {verb}s{}: \"{text}\"",
                exit.name,
                if is_target {
                    " to you".to_owned()
                } else {
                    target.as_deref().map(to_you).unwrap_or_default()
                }
            ),
        };
        out.push(draft(&w.id, Sense::Sound, f, text));
    }
    if volume == Volume::Shout
        && let Some(loc) = state.location_of(speaker)
    {
        let place = name_of(state, loc);
        for n in neighbours(state, loc) {
            for c in characters_at(state, &n) {
                if listening.iter().any(|(w, ..)| w.id == c.id) {
                    continue;
                }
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
    // Those watching from elsewhere: the referee's words for them, or the
    // public view as far as their way lets them perceive it.
    let mut beyond = seen_beyond(after, actor, public_text, &out);
    for (w, text) in overrides {
        if out.iter().any(|p| &p.observer == w) || w == actor {
            continue;
        }
        beyond.retain(|p| &p.observer != w);
        if !text.trim().is_empty() {
            out.push(draft(
                w,
                Sense::Sight,
                Fidelity::Full,
                text.trim().to_owned(),
            ));
        }
    }
    out.extend(beyond);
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
    let beyond = seen_beyond(
        before,
        mover,
        &format!("{who} leaves by {exit_name}."),
        &out,
    );
    out.extend(beyond);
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
    let beyond = seen_beyond(after, mover, &format!("{who} arrives from {from}."), &out);
    out.extend(beyond);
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
    let beyond = seen_beyond(after, mover, &seen, &out);
    out.extend(beyond);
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
    fn watching_through_a_way_out() {
        let mut s = world(); // mara and wren in the square; tobin and hollis in the tavern
        let watch = |s: &mut WorldState, how: Option<&str>| {
            let mut ops = vec![StateOp::SetProp {
                entity: "wren".into(),
                key: WATCHING.into(),
                value: serde_json::json!("square_tavern"),
            }];
            if let Some(h) = how {
                ops.push(StateOp::SetProp {
                    entity: "square_tavern".into(),
                    key: THROUGH.into(),
                    value: serde_json::json!(h),
                });
            }
            s.apply_all(&ops).unwrap();
        };
        // Nobody watching: nothing from the tavern reaches the square.
        let said = speech(
            &s,
            &"tobin".into(),
            "The vault key is under the bar.",
            Volume::Normal,
            None,
        );
        assert!(texts(&said, "wren").is_empty());

        // An open door: Wren hears and sees.
        watch(&mut s, None);
        let said = speech(
            &s,
            &"tobin".into(),
            "The vault key is under the bar.",
            Volume::Normal,
            None,
        );
        let heard = texts(&said, "wren");
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(
            heard[0].starts_with("From beyond the tavern door, Tobin"),
            "{heard:?}"
        );
        assert!(heard[0].contains("vault key"), "{heard:?}");
        assert!(texts(&said, "mara").is_empty(), "only the watcher");
        let done = outcome(
            &s,
            &"tobin".into(),
            "You wipe the bar.",
            "Tobin wipes the bar.",
            &BTreeMap::new(),
        );
        assert_eq!(
            texts(&done, "wren"),
            ["Through the tavern door: Tobin wipes the bar."]
        );
        let whisper = speech(
            &s,
            &"tobin".into(),
            "psst",
            Volume::Whisper,
            Some(&"hollis".into()),
        );
        assert_eq!(
            texts(&whisper, "wren"),
            ["Through the tavern door: Tobin Hale whispers something."]
        );

        // A closed door muffles: no words, no sight, but a shout gets through
        // in full, and only once.
        watch(&mut s, Some("muffled"));
        let said = speech(
            &s,
            &"tobin".into(),
            "The vault key is under the bar.",
            Volume::Normal,
            None,
        );
        let heard = texts(&said, "wren");
        assert!(
            heard[0].contains("muffled voices") && !heard[0].contains("vault"),
            "{heard:?}"
        );
        let done = outcome(
            &s,
            &"tobin".into(),
            "You wipe the bar.",
            "Tobin wipes the bar.",
            &BTreeMap::new(),
        );
        assert!(texts(&done, "wren")[0].contains("someone moving about"));
        let shout = speech(&s, &"tobin".into(), "Fire!", Volume::Shout, None);
        let heard = texts(&shout, "wren");
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert!(heard[0].contains("someone shouts: \"Fire!\""), "{heard:?}");
        let whisper = speech(
            &s,
            &"tobin".into(),
            "psst",
            Volume::Whisper,
            Some(&"hollis".into()),
        );
        assert!(texts(&whisper, "wren").is_empty());

        // Arrivals through another way are seen; looking at the door shows
        // who is beyond it, when sight gets through.
        watch(&mut s, Some("open"));
        let glance = crate::describe::look_at(&s, &"wren".into(), &"square_tavern".into());
        assert!(
            glance.contains("Beyond it you can see The Crooked Lantern"),
            "{glance}"
        );
        let around = look_around(&s, &"wren".into());
        assert!(
            around.contains("You are watching and listening at the tavern door"),
            "{around}"
        );
        // Watching a long road carries nothing; leaving the square ends it.
        s.apply_all(&[StateOp::SetProp {
            entity: "wren".into(),
            key: WATCHING.into(),
            value: serde_json::json!("square_forest"),
        }])
        .unwrap();
        assert!(watchers(&s, &"forest".into()).is_empty());
    }

    #[test]
    fn whispers_are_caught_close_by() {
        let mut s = world(); // tobin and hollis in the tavern
        let spot = |who: &str, at: &str| StateOp::SetProp {
            entity: who.into(),
            key: "spot".into(),
            value: serde_json::json!(at),
        };
        s.apply_all(&[
            StateOp::MoveTo {
                entity: "wren".into(),
                container: "tavern".into(),
            },
            spot("tobin", "at the bar"),
            spot("hollis", "at the bar"),
        ])
        .unwrap();
        let w = speech(
            &s,
            &"tobin".into(),
            "Not here.",
            Volume::Whisper,
            Some(&"hollis".into()),
        );
        assert_eq!(
            texts(&w, "wren"),
            ["Tobin Hale whispers something to Hollis."]
        );
        s.apply_all(&[spot("wren", "at the bar")]).unwrap();
        let w = speech(
            &s,
            &"tobin".into(),
            "Not here.",
            Volume::Whisper,
            Some(&"hollis".into()),
        );
        assert_eq!(
            texts(&w, "wren"),
            ["Standing close by, you catch Tobin Hale whispering to Hollis: \"Not here.\""]
        );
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
