//! In-world channels (design §7.3): places without bodies. Members perceive each
//! other's posts wherever they are: a direct-message thread, a guild's sending
//! stones, a gossip board. Access comes from the channel's member list, or from
//! carrying an item tied to the channel (its `channel` prop), so a sending stone
//! passes its access on with it.

use tn_core::{Entity, EntityId, EntityKind, Fidelity, PerceptionDraft, Sense, WorldState};

use crate::describe::{name_of, normalize};
use crate::perceive;

fn members(channel: &Entity) -> Vec<EntityId> {
    channel
        .props
        .get("members")
        .and_then(|m| m.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(EntityId::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `who` holds `item`, directly or inside something they carry.
pub fn carries(state: &WorldState, who: &EntityId, item: &EntityId) -> bool {
    let mut at = state.get(item).and_then(|e| e.container.clone());
    for _ in 0..16 {
        match at {
            Some(c) if &c == who => return true,
            Some(c) => at = state.get(&c).and_then(|e| e.container.clone()),
            None => return false,
        }
    }
    false
}

/// An item `who` carries that gives access to `channel`, if any.
pub fn token<'a>(state: &'a WorldState, who: &EntityId, channel: &Entity) -> Option<&'a Entity> {
    state.entities.values().find(|i| {
        i.kind == EntityKind::Item
            && i.prop_str("channel") == Some(channel.id.as_str())
            && carries(state, who, &i.id)
    })
}

/// Whether `who` can post to and hear `channel` right now.
pub fn can_use(state: &WorldState, who: &EntityId, channel: &Entity) -> bool {
    members(channel).contains(who) || token(state, who, channel).is_some()
}

/// Channels `who` can use right now.
pub fn usable<'a>(state: &'a WorldState, who: &EntityId) -> Vec<&'a Entity> {
    state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Channel && can_use(state, who, e))
        .collect()
}

/// The channel `who` means by `reference`: its id or name, among channels they
/// can use.
pub fn find_channel<'a>(
    state: &'a WorldState,
    who: &EntityId,
    reference: &str,
) -> Option<&'a Entity> {
    let r = reference.trim().trim_matches(['[', ']']);
    let want = normalize(r);
    let mine = usable(state, who);
    mine.iter()
        .find(|c| c.id.as_str() == r)
        .or_else(|| mine.iter().find(|c| normalize(&c.name) == want))
        .or_else(|| {
            let partial: Vec<_> = mine
                .iter()
                .filter(|c| !want.is_empty() && normalize(&c.name).contains(&want))
                .collect();
            (partial.len() == 1).then(|| partial[0])
        })
        .copied()
}

/// Who perceives a post, and how: the sender, everyone else who can use the
/// channel, and anyone beside the sender who sees them speak into its item.
pub fn post(
    state: &WorldState,
    sender: &EntityId,
    channel: &Entity,
    text: &str,
) -> Vec<PerceptionDraft> {
    let who = name_of(state, sender);
    let mut out = vec![PerceptionDraft {
        observer: sender.clone(),
        channel: Sense::Proprioception,
        fidelity: Fidelity::Full,
        text: format!("You send to {}: \"{text}\"", channel.name),
    }];
    for c in state.entities.values() {
        if c.kind == EntityKind::Character && &c.id != sender && can_use(state, &c.id, channel) {
            out.push(PerceptionDraft {
                observer: c.id.clone(),
                channel: Sense::Message,
                fidelity: Fidelity::Full,
                text: format!("[{}] {who}: \"{text}\"", channel.name),
            });
        }
    }
    if let Some(item) = token(state, sender, channel) {
        for b in perceive::bystanders(state, sender)
            .into_iter()
            .filter(|b| crate::visibility::sees(state, b, sender))
        {
            out.push(PerceptionDraft {
                observer: b,
                channel: Sense::Sight,
                fidelity: Fidelity::Partial,
                text: format!("{who} murmurs something into {}.", item.name),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::{Fast, fast_path};
    use tn_core::{Intent, StateOp};

    const WORLD: &str = r#"
[world]
name = "Stones"

[[location]]
id = "hall"
name = "Hall"
description = "A hall."

[[location]]
id = "tower"
name = "Tower"
description = "A tower."

[[character]]
id = "ana"
name = "Ana"
in = "hall"
description = "A woman."

[[character]]
id = "bo"
name = "Bo"
in = "tower"
description = "A man."

[[character]]
id = "cy"
name = "Cy"
in = "hall"
description = "A child."

[[item]]
id = "bag"
name = "a bag"
description = "A bag."
in = "ana"
props = { container = true }

[[item]]
id = "stone_a"
name = "a sending stone"
description = "A smooth stone."
in = "bag"
props = { channel = "stones" }

[[item]]
id = "stone_b"
name = "a sending stone"
description = "A smooth stone."
in = "bo"
props = { channel = "stones" }

[[channel]]
id = "stones"
name = "the sending stones"
description = "Speak into a stone and whoever holds the other hears."

[[channel]]
id = "letters"
name = "letters to Bo"
members = ["ana", "bo"]
"#;

    fn world() -> WorldState {
        let wf = tn_world::WorldFile::parse(WORLD).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    fn send(s: &WorldState, who: &str, channel: &str) -> Vec<PerceptionDraft> {
        let mut s = s.clone();
        let intent = Intent::Message {
            channel: channel.into(),
            text: "Come quickly.".into(),
        };
        match fast_path(&mut s, &who.into(), &intent) {
            Fast::Done(effects, _) => effects.into_iter().flat_map(|e| e.perceptions).collect(),
            Fast::NeedsRuling => panic!("messages never need a ruling"),
        }
    }

    #[test]
    fn members_hear_posts_wherever_they_are() {
        let s = world();
        let p = send(&s, "ana", "letters");
        let texts: Vec<(&str, &str)> = p
            .iter()
            .map(|p| (p.observer.as_str(), p.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("ana", "You send to letters to Bo: \"Come quickly.\""),
                ("bo", "[letters to Bo] Ana: \"Come quickly.\""),
            ]
        );
        assert_eq!(p[1].channel, Sense::Message);
        // Cy is no member and holds no stone: no way to reach either.
        assert!(
            send(&s, "cy", "letters")[0]
                .text
                .contains("no way to reach")
        );
        assert!(send(&s, "cy", "stones")[0].text.contains("no way to reach"));
    }

    #[test]
    fn a_channel_item_carries_the_access() {
        let mut s = world();
        // Ana's stone is in her bag: she can send, Bo hears through his, and Cy
        // beside her sees her use it.
        let p = send(&s, "ana", "the sending stones");
        assert!(
            p.iter()
                .any(|p| p.observer.as_str() == "bo" && p.channel == Sense::Message)
        );
        assert!(p.iter().any(|p| p.observer.as_str() == "cy"
            && p.text == "Ana murmurs something into a sending stone."));
        // Hand Ana's stone to Cy and the access goes with it.
        s.apply_all(&[StateOp::MoveTo {
            entity: "stone_a".into(),
            container: "cy".into(),
        }])
        .unwrap();
        assert!(send(&s, "cy", "stones")[0].text.starts_with("You send"));
        assert!(
            send(&s, "ana", "stones")[0]
                .text
                .contains("no way to reach")
        );
    }
}
