//! Derived world state (design §4.2).
//!
//! State changes only through [`StateOp`]s carried by `StateChange` events. Current
//! state is a fold over those events; [`WorldState::apply`] validates each op so
//! that invalid changes are rejected before they are written.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::event::{Event, EventKind};
use crate::ids::EntityId;

pub type Props = BTreeMap<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Character,
    Item,
    Location,
    Exit,
    Faction,
    /// An in-world message channel: behaves like a location without bodies.
    Channel,
    Region,
}

/// Where an exit leads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExitTarget {
    Location {
        id: EntityId,
    },
    /// Not generated yet (design §9.2).
    Stub {
        hint: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub id: EntityId,
    pub kind: EntityKind,
    pub name: String,
    /// What holds this entity: a location, a character's inventory, a chest.
    pub container: Option<EntityId>,
    /// Characters only: slot name to equipped item.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub equipped: BTreeMap<String, EntityId>,
    /// Exits only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ExitTarget>,
    #[serde(default)]
    pub props: Props,
}

impl Entity {
    pub fn prop_str(&self, key: &str) -> Option<&str> {
        self.props.get(key).and_then(Value::as_str)
    }
}

/// A typed change to entity state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StateOp {
    Create {
        id: EntityId,
        kind: EntityKind,
        name: String,
        container: Option<EntityId>,
        #[serde(default)]
        props: Props,
    },
    /// Move into a location, an inventory, a chest.
    MoveTo {
        entity: EntityId,
        container: EntityId,
    },
    /// Setting a prop to `null` removes it.
    SetProp {
        entity: EntityId,
        key: String,
        value: Value,
    },
    Rename {
        entity: EntityId,
        name: String,
    },
    Equip {
        character: EntityId,
        item: EntityId,
        slot: String,
    },
    Unequip {
        character: EntityId,
        item: EntityId,
    },
    /// Place an exit in `from` and point it at `to`.
    Link {
        exit: EntityId,
        from: EntityId,
        to: ExitTarget,
    },
    /// Contents of a destroyed entity move to its container.
    Destroy {
        entity: EntityId,
    },
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum StateError {
    #[error("entity {0} does not exist")]
    Missing(EntityId),
    #[error("entity {0} already exists")]
    Exists(EntityId),
    #[error("entity {id} is a {actual:?}, expected {expected:?}")]
    WrongKind {
        id: EntityId,
        expected: EntityKind,
        actual: EntityKind,
    },
    #[error("moving {entity} into {container} would put it inside itself")]
    Cycle {
        entity: EntityId,
        container: EntityId,
    },
    #[error("{item} is not held by {character}")]
    NotHeld { item: EntityId, character: EntityId },
    #[error("slot {slot} on {character} is already occupied by {occupant}")]
    SlotTaken {
        character: EntityId,
        slot: String,
        occupant: EntityId,
    },
    #[error("{item} is not equipped by {character}")]
    NotEquipped { item: EntityId, character: EntityId },
}

/// All entity state at one point in a branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorldState {
    pub entities: BTreeMap<EntityId, Entity>,
}

impl WorldState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: &EntityId) -> Option<&Entity> {
        self.entities.get(id)
    }

    /// Entities directly inside `container`, in id order.
    pub fn contents(&self, container: &EntityId) -> impl Iterator<Item = &Entity> {
        let container = container.clone();
        self.entities
            .values()
            .filter(move |e| e.container.as_ref() == Some(&container))
    }

    /// The location an entity is ultimately in, following containers upward.
    pub fn location_of(&self, id: &EntityId) -> Option<&EntityId> {
        let mut cur = self.entities.get(id)?;
        for _ in 0..self.entities.len() {
            if cur.kind == EntityKind::Location {
                return Some(&cur.id);
            }
            cur = self.entities.get(cur.container.as_ref()?)?;
        }
        None
    }

    fn require(&self, id: &EntityId) -> Result<&Entity, StateError> {
        self.entities
            .get(id)
            .ok_or_else(|| StateError::Missing(id.clone()))
    }

    fn require_kind(&self, id: &EntityId, kind: EntityKind) -> Result<&Entity, StateError> {
        let e = self.require(id)?;
        if e.kind != kind {
            return Err(StateError::WrongKind {
                id: id.clone(),
                expected: kind,
                actual: e.kind,
            });
        }
        Ok(e)
    }

    /// True if `inner` is `outer` or is (transitively) inside it.
    fn is_within(&self, inner: &EntityId, outer: &EntityId) -> bool {
        let mut cur = Some(inner);
        for _ in 0..=self.entities.len() {
            match cur {
                Some(id) if id == outer => return true,
                Some(id) => cur = self.entities.get(id).and_then(|e| e.container.as_ref()),
                None => return false,
            }
        }
        false
    }

    /// Remove `item` from whatever slot it occupies on `holder`, if any.
    fn auto_unequip(&mut self, holder: &EntityId, item: &EntityId) {
        if let Some(h) = self.entities.get_mut(holder) {
            h.equipped.retain(|_, v| v != item);
        }
    }

    /// Apply one op, or leave the state untouched and return why it is invalid.
    pub fn apply(&mut self, op: &StateOp) -> Result<(), StateError> {
        match op {
            StateOp::Create {
                id,
                kind,
                name,
                container,
                props,
            } => {
                if self.entities.contains_key(id) {
                    return Err(StateError::Exists(id.clone()));
                }
                if let Some(c) = container {
                    self.require(c)?;
                }
                self.entities.insert(
                    id.clone(),
                    Entity {
                        id: id.clone(),
                        kind: *kind,
                        name: name.clone(),
                        container: container.clone(),
                        equipped: BTreeMap::new(),
                        target: None,
                        props: props.clone(),
                    },
                );
            }
            StateOp::MoveTo { entity, container } => {
                let old = self.require(entity)?.container.clone();
                self.require(container)?;
                if self.is_within(container, entity) {
                    return Err(StateError::Cycle {
                        entity: entity.clone(),
                        container: container.clone(),
                    });
                }
                if let Some(old) = old
                    && &old != container
                {
                    self.auto_unequip(&old, entity);
                }
                self.entities.get_mut(entity).expect("checked").container = Some(container.clone());
            }
            StateOp::SetProp { entity, key, value } => {
                self.require(entity)?;
                let e = self.entities.get_mut(entity).expect("checked");
                if value.is_null() {
                    e.props.remove(key);
                } else {
                    e.props.insert(key.clone(), value.clone());
                }
            }
            StateOp::Rename { entity, name } => {
                self.require(entity)?;
                self.entities.get_mut(entity).expect("checked").name = name.clone();
            }
            StateOp::Equip {
                character,
                item,
                slot,
            } => {
                let c = self.require_kind(character, EntityKind::Character)?;
                if let Some(occupant) = c.equipped.get(slot) {
                    return Err(StateError::SlotTaken {
                        character: character.clone(),
                        slot: slot.clone(),
                        occupant: occupant.clone(),
                    });
                }
                let i = self.require(item)?;
                if i.container.as_ref() != Some(character) {
                    return Err(StateError::NotHeld {
                        item: item.clone(),
                        character: character.clone(),
                    });
                }
                self.auto_unequip(character, item);
                self.entities
                    .get_mut(character)
                    .expect("checked")
                    .equipped
                    .insert(slot.clone(), item.clone());
            }
            StateOp::Unequip { character, item } => {
                let c = self.require_kind(character, EntityKind::Character)?;
                if !c.equipped.values().any(|v| v == item) {
                    return Err(StateError::NotEquipped {
                        item: item.clone(),
                        character: character.clone(),
                    });
                }
                self.auto_unequip(character, item);
            }
            StateOp::Link { exit, from, to } => {
                self.require_kind(exit, EntityKind::Exit)?;
                self.require_kind(from, EntityKind::Location)?;
                if let ExitTarget::Location { id } = to {
                    self.require_kind(id, EntityKind::Location)?;
                }
                let e = self.entities.get_mut(exit).expect("checked");
                e.container = Some(from.clone());
                e.target = Some(to.clone());
            }
            StateOp::Destroy { entity } => {
                let parent = self.require(entity)?.container.clone();
                if let Some(p) = &parent {
                    self.auto_unequip(p, entity);
                }
                self.entities.remove(entity);
                for e in self.entities.values_mut() {
                    if e.container.as_ref() == Some(entity) {
                        e.container = parent.clone();
                    }
                    e.equipped.retain(|_, v| v != entity);
                }
            }
        }
        Ok(())
    }

    /// Apply ops atomically: all succeed, or the state is unchanged.
    pub fn apply_all(&mut self, ops: &[StateOp]) -> Result<(), (usize, StateError)> {
        let mut next = self.clone();
        for (i, op) in ops.iter().enumerate() {
            next.apply(op).map_err(|e| (i, e))?;
        }
        *self = next;
        Ok(())
    }

    /// Apply an event if it carries state changes. Other events are ignored.
    pub fn apply_event(&mut self, event: &Event) -> Result<(), (usize, StateError)> {
        match &event.kind {
            EventKind::StateChange(ops) => self.apply_all(ops),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create(id: &str, kind: EntityKind, container: Option<&str>) -> StateOp {
        StateOp::Create {
            id: id.into(),
            kind,
            name: id.into(),
            container: container.map(EntityId::from),
            props: Props::new(),
        }
    }

    fn world() -> WorldState {
        let mut w = WorldState::new();
        w.apply_all(&[
            create("tavern", EntityKind::Location, None),
            create("cellar", EntityKind::Location, None),
            create("mara", EntityKind::Character, Some("tavern")),
            create("chest", EntityKind::Item, Some("cellar")),
            create("amulet", EntityKind::Item, Some("chest")),
            create("trapdoor", EntityKind::Exit, None),
            StateOp::Link {
                exit: "trapdoor".into(),
                from: "tavern".into(),
                to: ExitTarget::Location {
                    id: "cellar".into(),
                },
            },
        ])
        .unwrap();
        w
    }

    #[test]
    fn location_follows_containers() {
        let w = world();
        assert_eq!(
            w.location_of(&"amulet".into()),
            Some(&EntityId::from("cellar"))
        );
        assert_eq!(
            w.location_of(&"trapdoor".into()),
            Some(&EntityId::from("tavern"))
        );
        assert_eq!(w.contents(&"tavern".into()).count(), 2);
    }

    #[test]
    fn rejects_cycles_and_missing() {
        let mut w = world();
        let err = w.apply(&StateOp::MoveTo {
            entity: "chest".into(),
            container: "amulet".into(),
        });
        assert!(matches!(err, Err(StateError::Cycle { .. })));
        let err = w.apply(&StateOp::MoveTo {
            entity: "ghost".into(),
            container: "tavern".into(),
        });
        assert_eq!(err, Err(StateError::Missing("ghost".into())));
    }

    #[test]
    fn equip_requires_holding_and_moving_unequips() {
        let mut w = world();
        let equip = StateOp::Equip {
            character: "mara".into(),
            item: "amulet".into(),
            slot: "neck".into(),
        };
        assert!(matches!(w.apply(&equip), Err(StateError::NotHeld { .. })));
        w.apply(&StateOp::MoveTo {
            entity: "amulet".into(),
            container: "mara".into(),
        })
        .unwrap();
        w.apply(&equip).unwrap();
        assert_eq!(
            w.get(&"mara".into()).unwrap().equipped.get("neck"),
            Some(&EntityId::from("amulet"))
        );
        w.apply(&StateOp::MoveTo {
            entity: "amulet".into(),
            container: "tavern".into(),
        })
        .unwrap();
        assert!(w.get(&"mara".into()).unwrap().equipped.is_empty());
    }

    #[test]
    fn apply_all_is_atomic() {
        let mut w = world();
        let before = w.clone();
        let res = w.apply_all(&[
            StateOp::SetProp {
                entity: "chest".into(),
                key: "locked".into(),
                value: json!(true),
            },
            StateOp::MoveTo {
                entity: "nope".into(),
                container: "tavern".into(),
            },
        ]);
        assert_eq!(res.unwrap_err().0, 1);
        assert_eq!(w, before);
    }

    #[test]
    fn destroy_spills_contents() {
        let mut w = world();
        w.apply(&StateOp::Destroy {
            entity: "chest".into(),
        })
        .unwrap();
        assert_eq!(
            w.get(&"amulet".into()).unwrap().container,
            Some("cellar".into())
        );
    }

    #[test]
    fn null_prop_removes() {
        let mut w = world();
        w.apply(&StateOp::SetProp {
            entity: "chest".into(),
            key: "locked".into(),
            value: json!(true),
        })
        .unwrap();
        w.apply(&StateOp::SetProp {
            entity: "chest".into(),
            key: "locked".into(),
            value: Value::Null,
        })
        .unwrap();
        assert!(w.get(&"chest".into()).unwrap().props.is_empty());
    }
}
