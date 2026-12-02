//! Splitting a character's perspective into scenes (design §10.1).
//!
//! A story is built only from what the character perceived and their own private
//! records (thoughts, notes, whispers from outside). Intents are left out: they
//! may have failed, and the outcome the character perceived is what happened.
//!
//! Boundaries depend only on earlier items, so the scenes of a growing log are
//! stable: only the last one can still grow.

use std::collections::BTreeMap;

use tn_core::{BranchId, EntityId, EventId, EventKind, MetaEvent, Sense, WorldDuration, WorldTime};
use tn_store::{EventQuery, Result, Store};

#[derive(Clone, Debug, PartialEq)]
pub enum ItemKind {
    Perceived {
        sense: Sense,
        text: String,
    },
    Thought(String),
    Note {
        title: String,
        body: String,
    },
    /// A message from outside the story, always marked as such.
    Whisper(String),
}

/// One thing in a character's experience.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub seq: u64,
    pub time: WorldTime,
    pub event: EventId,
    pub kind: ItemKind,
}

impl Item {
    /// The item as the narrator sees it.
    pub fn line(&self) -> String {
        match &self.kind {
            ItemKind::Perceived { sense, text } => {
                let how = match sense {
                    Sense::Proprioception => "did".to_owned(),
                    other => format!("{other:?}").to_lowercase(),
                };
                format!("({how}) {text}")
            }
            ItemKind::Thought(t) => format!("(thought) {t}"),
            ItemKind::Note { title, body } => format!("(wrote a private note, \"{title}\") {body}"),
            ItemKind::Whisper(t) => {
                format!("(a voice from outside the story, not their own thought) {t}")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    /// Position in the story, from 0.
    pub index: usize,
    /// Where the character was, if known.
    pub location: Option<EntityId>,
    pub items: Vec<Item>,
}

impl Scene {
    pub fn first_seq(&self) -> u64 {
        self.items.first().map_or(0, |i| i.seq)
    }
    pub fn last_seq(&self) -> u64 {
        self.items.last().map_or(0, |i| i.seq)
    }
    pub fn start(&self) -> WorldTime {
        self.items.first().map_or(WorldTime(0), |i| i.time)
    }
    pub fn end(&self) -> WorldTime {
        self.items.last().map_or(WorldTime(0), |i| i.time)
    }
}

/// Segmentation limits.
#[derive(Clone, Debug)]
pub struct SceneRules {
    /// A silence this long starts a new scene.
    pub gap: WorldDuration,
    /// A scene with this many items is closed.
    pub max_items: usize,
}

impl Default for SceneRules {
    fn default() -> Self {
        Self {
            gap: WorldDuration::minutes(20),
            max_items: 40,
        }
    }
}

/// Everything the character experienced on `branch`, oldest first.
pub async fn items(store: &Store, branch: BranchId, character: &EntityId) -> Result<Vec<Item>> {
    let p = store.perspective(branch, character.clone(), None).await?;
    let mut out: Vec<(u8, Item)> = Vec::new();
    for x in p.perceptions(0).await? {
        out.push((
            1,
            Item {
                seq: x.seq,
                time: x.world_time,
                event: x.event,
                kind: ItemKind::Perceived {
                    sense: x.channel,
                    text: x.text,
                },
            },
        ));
    }
    for e in p.private_events(0).await? {
        let kind = match e.kind {
            EventKind::Thought { text } => ItemKind::Thought(text),
            EventKind::Note { title, body } => ItemKind::Note { title, body },
            EventKind::Meta(MetaEvent::Whisper { text, .. }) => ItemKind::Whisper(text),
            _ => continue,
        };
        out.push((
            0,
            Item {
                seq: e.seq,
                time: e.world_time,
                event: e.id,
                kind,
            },
        ));
    }
    out.sort_by_key(|(order, i)| (i.seq, *order));
    Ok(out.into_iter().map(|(_, i)| i).collect())
}

/// Where the character was at each of their own events (arrivals and departures
/// are written at the place they happen).
async fn whereabouts(
    store: &Store,
    branch: BranchId,
    character: &EntityId,
) -> Result<BTreeMap<u64, EntityId>> {
    let events = store
        .events(
            branch,
            &EventQuery {
                actor: Some(character.clone()),
                ..Default::default()
            },
        )
        .await?;
    Ok(events
        .into_iter()
        .filter_map(|e| e.location.map(|l| (e.seq, l)))
        .collect())
}

/// Split the character's experience into scenes.
pub async fn scenes(
    store: &Store,
    branch: BranchId,
    character: &EntityId,
    rules: &SceneRules,
) -> Result<Vec<Scene>> {
    let items = items(store, branch, character).await?;
    let places = whereabouts(store, branch, character).await?;
    Ok(segment(items, &places, rules))
}

/// Pure segmentation, for testing.
pub fn segment(
    items: Vec<Item>,
    places: &BTreeMap<u64, EntityId>,
    rules: &SceneRules,
) -> Vec<Scene> {
    let mut scenes: Vec<Scene> = Vec::new();
    let mut here: Option<EntityId> = None;
    for item in items {
        let moved_to = places
            .range(..=item.seq)
            .next_back()
            .map(|(_, l)| l.clone());
        let new_place = moved_to.is_some() && moved_to != here;
        let start_new = match scenes.last() {
            None => true,
            Some(s) => {
                new_place || item.time - s.end() >= rules.gap || s.items.len() >= rules.max_items
            }
        };
        if moved_to.is_some() {
            here = moved_to;
        }
        if start_new {
            scenes.push(Scene {
                index: scenes.len(),
                location: here.clone(),
                items: Vec::new(),
            });
        }
        scenes.last_mut().expect("pushed").items.push(item);
    }
    scenes
}

/// The scene containing world time `t` (the last one starting at or before it).
pub fn scene_at(scenes: &[Scene], t: WorldTime) -> Option<usize> {
    if scenes.is_empty() {
        return None;
    }
    Some(scenes.iter().rposition(|s| s.start() <= t).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(seq: u64, secs: i64) -> Item {
        Item {
            seq,
            time: WorldTime(secs * 1000),
            event: EventId::new(),
            kind: ItemKind::Perceived {
                sense: Sense::Sight,
                text: format!("thing {seq}"),
            },
        }
    }

    #[test]
    fn splits_on_place_gap_and_size() {
        let items = vec![
            item(1, 0),
            item(2, 10),
            item(4, 20),
            item(5, 30),
            item(7, 3000),
            item(8, 3010),
        ];
        let mut places = BTreeMap::new();
        places.insert(1, EntityId::from("square"));
        places.insert(3, EntityId::from("square")); // same place: no break
        places.insert(5, EntityId::from("tavern")); // arrival
        let rules = SceneRules {
            gap: WorldDuration::minutes(20),
            max_items: 40,
        };
        let s = segment(items.clone(), &places, &rules);
        let seqs: Vec<Vec<u64>> = s
            .iter()
            .map(|s| s.items.iter().map(|i| i.seq).collect())
            .collect();
        assert_eq!(seqs, vec![vec![1, 2, 4], vec![5], vec![7, 8]]);
        assert_eq!(s[1].location, Some("tavern".into()));
        assert_eq!(s[2].location, Some("tavern".into()));

        let small = segment(
            items,
            &places,
            &SceneRules {
                max_items: 2,
                ..rules
            },
        );
        assert_eq!(small[0].items.len(), 2);

        assert_eq!(scene_at(&s, WorldTime(25_000)), Some(0));
        assert_eq!(scene_at(&s, WorldTime(31_000)), Some(1));
        assert_eq!(scene_at(&s, WorldTime(1_000_000_000)), Some(2));
    }

    #[test]
    fn earlier_scenes_are_stable_as_the_log_grows() {
        let places = BTreeMap::new();
        let rules = SceneRules {
            max_items: 3,
            ..Default::default()
        };
        let a = segment(
            (1..=5).map(|i| item(i, i as i64)).collect(),
            &places,
            &rules,
        );
        let b = segment(
            (1..=9).map(|i| item(i, i as i64)).collect(),
            &places,
            &rules,
        );
        let seqs = |s: &Scene| s.items.iter().map(|i| i.seq).collect::<Vec<_>>();
        assert_eq!(seqs(&a[0]), seqs(&b[0]));
    }
}
