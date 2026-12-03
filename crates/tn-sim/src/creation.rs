//! Character creation from catalogs (design §11.3).
//!
//! A character with a `build` waits outside the world until built. Each
//! section of the build is a choice, offered in order and marked as part of
//! the build: budget sections share one pool of points (drawbacks add to it),
//! later sections see what earlier ones picked, and the picks' grants (sheet
//! text, rules for the referee, quests, items) land as for any other choice.
//! The character's author makes each pick out of character: their own mind
//! as author, or a human in the web UI, per the chooser. Once every section is
//! made, the character is inserted: at their given start, or wherever the
//! worldbuilder places them.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tn_core::Entity;
use tn_world::WorldFile;

use crate::choices::{self, Pending, Rule};

/// The build in progress, on the character. Removed on insertion.
pub const BUILD: &str = "build";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Build {
    #[serde(default)]
    pub points: i64,
    /// Points left in the pool.
    #[serde(default)]
    pub left: i64,
    pub sections: Vec<String>,
    /// The next section to offer.
    #[serde(default)]
    pub next: usize,
    /// Where they start, if the world file says.
    #[serde(default)]
    pub start: Option<String>,
}

/// `e`'s build, if they are still being built.
pub fn build_of(e: &Entity) -> Option<Build> {
    e.props
        .get(BUILD)
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

pub fn building(e: &Entity) -> bool {
    build_of(e).is_some()
}

/// What a character being built needs next.
#[derive(Debug, PartialEq)]
pub enum Next {
    /// A section is waiting to be chosen.
    Waiting(String, Box<Pending>),
    /// Offer this section (a choice id).
    Offer(String),
    /// Every section is made: put them in the world.
    Insert(Option<String>),
}

pub fn next(e: &Entity, b: &Build) -> Next {
    if let Some((id, p)) = choices::pending(e).into_iter().find(|(_, p)| p.build) {
        return Next::Waiting(id, Box::new(p));
    }
    match b.sections.get(b.next) {
        Some(s) => Next::Offer(s.clone()),
        None => Next::Insert(b.start.clone()),
    }
}

/// The section `def` as a choice for `e`: catalog options they could take,
/// and for budget sections the pool's points as the budget.
pub fn section(wf: &WorldFile, e: &Entity, def: &str, b: &Build) -> Option<Pending> {
    let def = wf.choices.iter().find(|c| c.id == def)?;
    let options = choices::eligible(e, def.all_options(&wf.catalog));
    let chooser = choices::chooser_for(e, def, wf.world.chooser);
    let mut p = Pending::new(def, options, chooser).with_quests(wf);
    p.build = true;
    p.takes_minutes = None;
    if let Rule::Budget { budget } = &mut p.rule {
        *budget = b.left;
    }
    Some(p)
}

/// What earlier sections picked, one line each.
pub fn earlier(e: &Entity) -> Vec<String> {
    e.props
        .get(choices::CHOSEN)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| {
                    let picks: Vec<&str> = c
                        .get("picks")
                        .and_then(Value::as_array)
                        .map(|p| p.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    format!(
                        "- {}: {}",
                        c.get("prompt").and_then(Value::as_str).unwrap_or("").trim(),
                        if picks.is_empty() {
                            "nothing".into()
                        } else {
                            picks.join(", ")
                        }
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}
