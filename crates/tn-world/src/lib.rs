//! World files: the format for hand-built worlds (design §18) and the importer.
//!
//! A world file is TOML. Importing one creates a world and a `main` branch and
//! writes one `StateChange` event that creates every location, exit, item and
//! character, so hand-built and generated content are stored the same way. The
//! parsed definition is kept with the world for the engine: rules, tone, minds,
//! watchers.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tn_core::{
    Branch, EntityId, EntityKind, EventDraft, EventKind, ExitTarget, Props, Source, StateOp,
    Visibility, World, WorldDuration, WorldId, WorldState, WorldTime,
};
use tn_store::{Store, StoreError};

pub mod generate;
pub mod geo;

#[derive(Debug, Error)]
pub enum WorldError {
    #[error("world file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("world file: {0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("stored world definition: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldFile {
    pub world: WorldMeta,
    #[serde(default, rename = "region")]
    pub regions: Vec<RegionDef>,
    #[serde(default, rename = "location")]
    pub locations: Vec<LocationDef>,
    #[serde(default, rename = "exit")]
    pub exits: Vec<ExitDef>,
    #[serde(default, rename = "item")]
    pub items: Vec<ItemDef>,
    #[serde(default, rename = "character")]
    pub characters: Vec<CharacterDef>,
    #[serde(default, rename = "channel")]
    pub channels: Vec<ChannelDef>,
    #[serde(default, rename = "watcher")]
    pub watchers: Vec<WatcherDef>,
    #[serde(default, rename = "schedule")]
    pub schedules: Vec<ScheduleDef>,
    #[serde(default)]
    pub rulebook: Vec<RulebookDef>,
    #[serde(default, rename = "quest")]
    pub quests: Vec<QuestDef>,
    #[serde(default, rename = "choice")]
    pub choices: Vec<ChoiceDef>,
    /// Pickable things for choices and character creation (design §11.3),
    /// listed here or loaded from the files in `world.catalogs`.
    #[serde(default, rename = "entry")]
    pub catalog: Vec<OptionDef>,
    #[serde(default, rename = "faction")]
    pub factions: Vec<FactionDef>,
}

/// A faction (design §12.1): a group with goals, resources and a private plan
/// that acts offscreen on a coarse clock.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactionDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// What it wants.
    #[serde(default)]
    pub goals: String,
    /// What it has to work with: money, people, influence.
    #[serde(default)]
    pub resources: String,
    /// How it stands with other factions and people.
    #[serde(default)]
    pub relationships: String,
    /// Its private plan to start with.
    #[serde(default)]
    pub plan: String,
    /// Characters who belong to it; what they perceive reaches it as reports.
    #[serde(default)]
    pub members: Vec<String>,
    /// Hours of world time between its turns; the world's `faction_hours` if
    /// not set.
    #[serde(default)]
    pub every_hours: Option<f64>,
}

/// A catalog file: `[[entry]]` tables, the same shape as a choice's options.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogFile {
    #[serde(default, rename = "entry")]
    pub entries: Vec<OptionDef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldMeta {
    pub name: String,
    /// World time when the story starts, in seconds since the world epoch.
    #[serde(default)]
    pub start_secs: i64,
    /// How the world works, given to the resolver and summarized for characters.
    #[serde(default)]
    pub rules: String,
    /// The content profile (design §10.4): tone and explicit-content guidelines.
    #[serde(default)]
    pub tone: String,
    /// Whether the referee may add objects the world file doesn't list.
    #[serde(default)]
    pub improvise: Improvise,
    /// How many summoned people one character may have at once, when their
    /// powers, technology or authority let them call someone into being (a
    /// summoning spell, a holodeck, a cloning vat). 0, the default: nobody
    /// can.
    #[serde(default)]
    pub summons: u32,
    /// Something that hears speech everywhere and may act on it: "the ship's
    /// computer, which obeys the crew's spoken commands". Empty: nothing
    /// does. Places and things can listen on their own with a `listens` prop.
    #[serde(default)]
    pub listens: String,
    /// When the referee rolls dice.
    #[serde(default)]
    pub dice: DicePolicy,
    /// The mechanics the referee rules by.
    #[serde(default)]
    pub ruleset: Ruleset,
    /// Who makes development choices, unless a choice or character says
    /// otherwise.
    #[serde(default)]
    pub chooser: Chooser,
    /// XP needed for each level after the first: `[100, 300, 600]`.
    #[serde(default)]
    pub levels: Vec<i64>,
    /// A choice id offered on each level gained.
    #[serde(default)]
    pub level_up: Option<String>,
    /// Catalog files to load, relative to the world file (design §11.3).
    /// Read by `WorldFile::load`; empty in a stored definition.
    #[serde(default)]
    pub catalogs: Vec<String>,
    /// Reference wikis the referee may search and read (design §8.3).
    #[serde(default, rename = "wiki")]
    pub wikis: Vec<WikiDef>,
    /// Hours of world time between faction turns (default 24).
    #[serde(default)]
    pub faction_hours: Option<f64>,
    /// How hard the director pushes the story (design §12.2).
    #[serde(default)]
    pub director: Director,
    /// Which rulings deserve a second, more careful look by the `review`
    /// model: "any use of magic; anything that grants lasting power".
    #[serde(default)]
    pub review: Option<String>,
    /// Time travel (design §4.4): who returns to an earlier moment instead of
    /// dying, and who can make save points and return to them.
    #[serde(default)]
    pub time_travel: Option<TimeTravel>,
    /// Kinds of weather outdoor places cycle through, a new pick every six
    /// hours: `["clear", "overcast", "light rain", "fog"]`. Empty: none.
    #[serde(default)]
    pub weather: Vec<String>,
    /// Whether characters grow hungry and tired over time (default true).
    /// Injuries heal either way.
    #[serde(default = "yes")]
    pub needs: bool,
}

/// `[world.time_travel]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeTravel {
    /// Where a traveller who would die goes instead.
    #[serde(default)]
    pub on_death: OnDeath,
    /// Character ids it applies to; empty means every character in the file.
    #[serde(default)]
    pub who: Vec<String>,
    /// Save points each traveller can hold; 0 means they can't make any.
    /// Saving when full replaces the oldest.
    #[serde(default)]
    pub saves: u32,
    /// The most times one traveller may go back, by death or on purpose.
    #[serde(default)]
    pub max_returns: Option<u32>,
    /// Keep the places explored in the abandoned timeline (default true).
    #[serde(default = "yes")]
    pub keep_places: bool,
    /// Keep the traveller's XP, perks, skills and quests across a return.
    #[serde(default)]
    pub keep_progress: bool,
}

fn yes() -> bool {
    true
}

impl Default for TimeTravel {
    fn default() -> Self {
        Self {
            on_death: OnDeath::default(),
            who: Vec::new(),
            saves: 0,
            max_returns: None,
            keep_places: true,
            keep_progress: false,
        }
    }
}

impl TimeTravel {
    pub fn applies_to(&self, character: &str) -> bool {
        self.who.is_empty() || self.who.iter().any(|w| w == character)
    }
}

/// Where a time traveller goes instead of dying.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnDeath {
    /// They die like anyone else.
    Off,
    /// Back to the start of the story (or when they entered it).
    #[default]
    Start,
    /// Back to their latest save point, or the start if they have none.
    LastSave,
}

/// Director intensity (design §12.2): how often the story-planning agent looks
/// at the world, and how much it may do each time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Director {
    #[default]
    Off,
    Light,
    Medium,
    Heavy,
}

impl Director {
    /// World hours between looks, and the most actions per look.
    pub fn cadence(self) -> Option<(f64, usize)> {
        match self {
            Director::Off => None,
            Director::Light => Some((8.0, 1)),
            Director::Medium => Some((3.0, 2)),
            Director::Heavy => Some((1.0, 3)),
        }
    }
}

/// A MediaWiki site the referee may consult. Only declared sites are reachable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiDef {
    pub id: String,
    pub name: String,
    /// The site's api.php URL, e.g. "https://coppermind.net/w/api.php".
    pub api: String,
    /// What it covers, for the referee.
    #[serde(default)]
    pub about: String,
}

/// Who makes a development choice (design §11.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Chooser {
    /// The character's own mind.
    #[default]
    Agent,
    /// A human, in the web UI.
    Human,
    /// The mind picks and explains; a human confirms or overrides.
    AgentProposes,
}

/// Something pickable in a choice: a perk, a skill, a power, a drawback.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Added to the sheet when picked; the description if not given.
    #[serde(default)]
    pub sheet: Option<String>,
    /// Points it costs under a budget. Negative for drawbacks that grant points.
    #[serde(default = "one")]
    pub cost: i64,
    /// Most points that can go into it when allocating.
    #[serde(default)]
    pub max: Option<i64>,
    /// Each must hold: an option id the character has, or "level>=N", "xp>=N".
    #[serde(default)]
    pub requires: Vec<String>,
    /// Option ids it can't be taken with.
    #[serde(default)]
    pub excludes: Vec<String>,
    /// In a catalog: what kind of thing it is ("power", "perk", "drawback").
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Rules text the referee uses for whoever has it.
    #[serde(default)]
    pub rules: Option<String>,
    /// A quest it gives (a mission).
    #[serde(default)]
    pub quest: Option<String>,
    /// An item it gives.
    #[serde(default)]
    pub give: Option<String>,
}

fn one() -> i64 {
    1
}

/// A development choice (design §11.2), offered by a watcher's `choose` or on
/// levelling up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChoiceDef {
    pub id: String,
    /// "You have reached a new level. Choose one perk."
    pub prompt: String,
    /// Pick this many options (the default is 1, unless points or budget is set).
    #[serde(default)]
    pub pick: Option<u32>,
    /// Spread this many points among the options (each up to its `max`).
    #[serde(default)]
    pub points: Option<i64>,
    /// Pick any options whose costs fit this budget; drawbacks add points.
    #[serde(default)]
    pub budget: Option<i64>,
    #[serde(default, rename = "option")]
    pub options: Vec<OptionDef>,
    /// Instead of (or as well as) fixed options, have a model propose this
    /// many, grounded in what the character has done.
    #[serde(default)]
    pub generate: Option<u32>,
    /// What generated options should be: "a perk", "a combat technique".
    #[serde(default)]
    pub about: Option<String>,
    /// Framed as something the character does in the world (training), taking
    /// this long; otherwise it is out of character and takes no time.
    #[serde(default)]
    pub takes_minutes: Option<i64>,
    #[serde(default)]
    pub chooser: Option<Chooser>,
    /// Also offer the catalog entries in this category whose requirements the
    /// character meets.
    #[serde(default)]
    pub from: Option<String>,
    /// With `from`: only entries with at least one of these tags.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl ChoiceDef {
    /// The fixed options, then the matching catalog entries.
    pub fn all_options(&self, catalog: &[OptionDef]) -> Vec<OptionDef> {
        let mut out = self.options.clone();
        if let Some(cat) = &self.from {
            for e in catalog {
                if e.category.as_deref() == Some(cat.as_str())
                    && (self.tags.is_empty() || e.tags.iter().any(|t| self.tags.contains(t)))
                    && !out.iter().any(|o| o.id == e.id)
                {
                    out.push(e.clone());
                }
            }
        }
        out
    }
}

/// CYOA-style creation (design §11.3): before entering the world, the
/// character makes these choices in order, sharing one pool of points, and is
/// then placed in the world.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildDef {
    /// Points shared by every budget section; drawbacks add to them.
    #[serde(default)]
    pub points: i64,
    /// Choice ids, made in this order.
    pub sections: Vec<String>,
}

/// When the referee rolls dice (design §8.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DicePolicy {
    /// Never: every ruling is narrative.
    Never,
    /// When the referee judges an outcome uncertain.
    #[default]
    Discretion,
    /// For every attempt that is opposed or uncertain.
    Contested,
}

/// Built-in mechanics. Anything more specific goes in `[[rulebook]]` entries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ruleset {
    /// Rulings in prose against the sheet and the situation.
    #[default]
    Narrative,
    /// d20 + modifier against a difficulty class.
    D20,
    /// 2d6 + stat: 10+ full success, 7-9 success at a cost, 6- trouble.
    Pbta,
}

impl Ruleset {
    /// How the referee should use this ruleset, for its instructions.
    pub fn summary(self) -> &'static str {
        match self {
            Ruleset::Narrative => {
                "Narrative: rule in prose against the character's sheet and the situation. \
                 When a roll is called for, roll 1d20: 1-5 fails, 6-10 succeeds at a cost, \
                 11-19 succeeds, 20 succeeds remarkably. Adjust the bands for how hard the task is."
            }
            Ruleset::D20 => {
                "d20: roll 1d20 plus a modifier from the sheet (+0 untrained, +2 trained, +4 expert, \
                 +6 master) against a difficulty class: 5 easy, 10 moderate, 15 hard, 20 very hard, \
                 25 nearly impossible. Meet or beat the DC to succeed. A natural 20 always succeeds \
                 and a natural 1 always fails. Opposed actions: both sides roll, higher wins. \
                 Advantage: 2d20kh1+mod; disadvantage: 2d20kl1+mod."
            }
            Ruleset::Pbta => {
                "Powered by the Apocalypse: roll 2d6 plus the most relevant stat from the sheet \
                 (-1 to +3). 10 or more: full success. 7-9: success with a cost, a hard choice or a \
                 complication. 6 or less: things go wrong, and the world makes a move against the \
                 character."
            }
        }
    }
}

/// A rules document the referee can search (design §8.3): a magic system, a
/// combat procedure, house rules. Markdown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulebookDef {
    pub id: String,
    pub title: String,
    pub text: String,
}

/// Split rules documents into searchable passages of about `max` characters,
/// breaking at headings and paragraphs. Each passage starts with its document's
/// title and nearest heading.
pub fn rule_chunks(docs: &[RulebookDef], max: usize) -> Vec<String> {
    let mut out = Vec::new();
    for d in docs {
        let mut heading = String::new();
        let mut cur = String::new();
        let flush = |cur: &mut String, heading: &str, out: &mut Vec<String>| {
            let body = cur.trim();
            if !body.is_empty() {
                let label = if heading.is_empty() {
                    d.title.clone()
                } else {
                    format!("{} > {heading}", d.title)
                };
                out.push(format!("[{label}] {body}"));
            }
            cur.clear();
        };
        for para in d.text.split("\n\n") {
            let para = para.trim();
            if para.is_empty() {
                continue;
            }
            if let Some(h) = para.strip_prefix('#') {
                flush(&mut cur, &heading, &mut out);
                let mut lines = h.trim_start_matches('#').trim().splitn(2, '\n');
                heading = lines.next().unwrap_or("").trim().to_owned();
                if let Some(rest) = lines.next() {
                    cur.push_str(rest.trim());
                    cur.push_str("\n\n");
                }
                continue;
            }
            if !cur.is_empty() && cur.len() + para.len() > max {
                flush(&mut cur, &heading, &mut out);
            }
            cur.push_str(para);
            cur.push_str("\n\n");
        }
        flush(&mut cur, &heading, &mut out);
    }
    out
}

/// How freely the referee may bring things into existence when a character
/// reaches for them or the narration introduces them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Improvise {
    /// Only what the world file and earlier events created.
    Strict,
    /// Everyday objects that plausibly belong (a mug in a tavern). Nothing
    /// valuable, rare or important to anyone's goals.
    #[default]
    Mundane,
    /// Anything plausible for the place, including people's belongings.
    Free,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocationDef {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The region it belongs to.
    #[serde(default)]
    pub region: Option<String>,
    /// Metres east and north. Places without them are laid out from their exits.
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    /// Under the open sky: lit by day, dark at night, and showing the weather.
    #[serde(default)]
    pub outdoors: bool,
    /// "bright", "dim" or "dark", whatever the hour: a windowless cellar is
    /// "dark". Unset: bright indoors, by the sky outdoors.
    #[serde(default)]
    pub light: Option<String>,
    /// Named spots within it: `["at the bar", "by the hearth"]`.
    #[serde(default)]
    pub spots: Vec<String>,
    #[serde(default)]
    pub props: toml::Table,
}

/// An area places belong to (design §9.1): a village, a forest, a city ward.
/// Its summary is what the worldbuilder reads before adding a place there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionDef {
    pub id: String,
    pub name: String,
    /// Geography, climate, people, what's there, the feel of the place.
    #[serde(default)]
    pub summary: String,
    /// The larger region this one is part of.
    #[serde(rename = "in", default)]
    pub parent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitDef {
    pub id: String,
    pub from: String,
    /// Where it leads. Without it, the exit is unexplored: the place beyond is
    /// generated when someone first goes through, guided by `hint`.
    #[serde(default)]
    pub to: Option<String>,
    /// For an unexplored exit: what lies that way ("a muddy track toward the
    /// hills").
    #[serde(default)]
    pub hint: Option<String>,
    /// What the exit is called from `from`: "the trapdoor", "a narrow path".
    pub name: String,
    /// Compass direction or "up"/"down", shown with the name.
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Seconds to walk through.
    #[serde(default = "default_travel")]
    pub travel_secs: i64,
    /// Also create the reverse exit, called this from `to`.
    #[serde(default)]
    pub back: Option<String>,
    #[serde(default)]
    pub back_direction: Option<String>,
    /// What sight and sound pass through to someone watching or listening at
    /// it: "open", "sound", "muffled" or "none". Unset: open for a short,
    /// open way; muffled when closed; none for a long way.
    #[serde(default)]
    pub through: Option<String>,
    /// For example `locked = true` and `key = "iron_key"`.
    #[serde(default)]
    pub props: toml::Table,
}

fn default_travel() -> i64 {
    10
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemDef {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The location, character or container that holds it.
    #[serde(rename = "in")]
    pub container: String,
    /// Where in its location it lies: one of the location's `spots`.
    #[serde(default)]
    pub spot: Option<String>,
    /// For example `container = true`, `closed = true`, `locked = true`,
    /// `key = "iron_key"`, `hidden = true`, `fixed = true`.
    #[serde(default)]
    pub props: toml::Table,
}

/// An in-world channel (design §7.3): a place without bodies where members
/// perceive each other's posts. A direct-message thread, a guild's sending
/// stones, a gossip board.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Character ids who can always post and receive. Anyone carrying an item
    /// with `channel = "<this id>"` in its props can too, so a sending stone
    /// passes its access on with it.
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MindKind {
    /// Its own agent loop with notes and memory (tier 2).
    #[default]
    Player,
    /// A lighter mind on the `location` role (tier 1).
    Npc,
    /// Never acts on its own.
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CharacterDef {
    pub id: String,
    pub name: String,
    /// What others see.
    pub description: String,
    /// Who they are and what they can do. Visible only to this character's mind.
    #[serde(default)]
    pub sheet: String,
    /// What they want. Visible only to this character's mind.
    #[serde(default)]
    pub goals: String,
    /// Where they start. A character with `build` can leave it out, to be
    /// placed by the worldbuilder once built.
    #[serde(rename = "in", default)]
    pub location: String,
    /// Where in that place they start: one of the location's `spots`.
    #[serde(default)]
    pub spot: Option<String>,
    /// Build this character from catalogs before they enter the world.
    #[serde(default)]
    pub build: Option<BuildDef>,
    /// A short look others see before they know the name ("a wiry woman in a
    /// green cloak"). Defaults to the first clause of the description.
    #[serde(default)]
    pub looks: Option<String>,
    /// Characters this one already knows by name. Everyone else is a stranger
    /// until introduced.
    #[serde(default)]
    pub knows: Vec<String>,
    #[serde(default)]
    pub mind: MindKind,
    /// A model profile from torment.toml, overriding the role default.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub props: toml::Table,
}

/// A structured condition over world state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionDef {
    pub entity: String,
    /// True when the entity is inside this one, at any depth.
    #[serde(default)]
    pub within: Option<String>,
    /// True when the entity's location is this one.
    #[serde(default)]
    pub at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatcherDef {
    pub id: String,
    pub description: String,
    /// All must hold.
    #[serde(default)]
    pub when: Vec<ConditionDef>,
    /// `end_scenario`, `set_prop` (with `set`) or `reward`. Without it: `reward`
    /// when a reward is given, otherwise `end_scenario`.
    #[serde(default)]
    pub effect: Option<String>,
    /// For `set_prop`: the property to set once the conditions hold.
    #[serde(default)]
    pub set: Option<SetDef>,
    /// Whose deeds count: a character id, or "any" (each character on their own).
    #[serde(default)]
    pub who: Option<String>,
    /// A question for a judge model about what someone did ("Did they spare an
    /// enemy they had beaten?"). Their actions are checked against it.
    #[serde(default)]
    pub judge: Option<String>,
    /// Only deeds done at this location count.
    #[serde(default)]
    pub at: Option<String>,
    /// Rewards for whoever earns it.
    #[serde(default)]
    pub xp: Option<i64>,
    /// Text added to their sheet: a new ability, a perk, a scar.
    #[serde(default)]
    pub sheet: Option<String>,
    /// An item id that is given to them.
    #[serde(default)]
    pub give: Option<String>,
    /// Listed among their achievements, by its description.
    #[serde(default)]
    pub achievement: bool,
    /// A quest id offered to them.
    #[serde(default)]
    pub offer: Option<String>,
    /// Characters told when it fires, wherever they are.
    #[serde(default)]
    pub notify: Vec<String>,
    /// What they are told; the description if not given.
    #[serde(default)]
    pub message: Option<String>,
    /// A choice id offered to the earner.
    #[serde(default)]
    pub choose: Option<String>,
}

impl WatcherDef {
    /// Whether firing gives the earner something.
    pub fn rewards(&self) -> bool {
        self.xp.is_some()
            || self.sheet.is_some()
            || self.give.is_some()
            || self.achievement
            || self.offer.is_some()
            || self.choose.is_some()
            || !self.notify.is_empty()
    }

    /// The effect, with its default.
    pub fn effect(&self) -> &str {
        match &self.effect {
            Some(e) => e,
            None if self.rewards() || self.judge.is_some() => "reward",
            None => "end_scenario",
        }
    }
}

/// A quest (design §11.1): objectives that are watchers, and a reward for
/// completing all of them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestDef {
    pub id: String,
    pub title: String,
    pub description: String,
    /// Characters who have the quest from the start. Others can be offered it
    /// by a watcher's `offer`.
    #[serde(default, rename = "for")]
    pub holders: Vec<String>,
    /// Watcher ids; each must fire for the quest holder.
    pub objectives: Vec<String>,
    #[serde(default)]
    pub xp: Option<i64>,
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default)]
    pub give: Option<String>,
}

impl QuestDef {
    /// The quest as a character carries it in their `quests` prop.
    pub fn entry(&self, watchers: &[WatcherDef]) -> Value {
        json!({
            "title": self.title,
            "description": self.description,
            "objectives": self.objectives.iter().map(|o| json!({
                "id": o,
                "text": watchers.iter().find(|w| &w.id == o).map(|w| w.description.as_str()).unwrap_or(o),
                "done": false,
            })).collect::<Vec<_>>(),
            "complete": false,
        })
    }
}

/// A property a watcher sets: `{ entity = "stowaway", key = "hidden", value = false }`.
/// Without a value, the property is removed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDef {
    pub entity: String,
    pub key: String,
    #[serde(default)]
    pub value: Option<toml::Value>,
}

/// `[[schedule]]`: a change the world makes by itself, at a time, every day
/// at a time, or once conditions hold (a ship docking, a shop opening at
/// dawn, a guard's shift changing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleDef {
    pub id: String,
    #[serde(default)]
    pub description: String,
    /// Once, at this world time: "day 2, 14:00" (or "14:00" for day 1).
    #[serde(default)]
    pub at: Option<String>,
    /// Every day at this time: "06:00".
    #[serde(default)]
    pub daily: Option<String>,
    /// All must hold. Alone, the schedule fires once when they first do; with
    /// `at` or `daily`, only if they hold at that time.
    #[serde(default)]
    pub when: Vec<ConditionDef>,
    /// Properties to set.
    #[serde(default)]
    pub set: Vec<SetDef>,
    /// Exits to point somewhere else: `{ exit = "airlock", to = "station" }`,
    /// or `hint` instead of `to` for somewhere unexplored.
    #[serde(default)]
    pub link: Vec<LinkDef>,
    /// Things or people to move: `{ entity = "cart", to = "market" }`.
    #[serde(default, rename = "move")]
    pub moves: Vec<MoveDef>,
    /// What people at a place perceive: `{ at = "dock", text = "..." }`.
    #[serde(default)]
    pub announce: Vec<AnnounceDef>,
    /// A nudge to a character, in their own head: `{ who = "baker", text =
    /// "Dawn: time to open the shop." }`. Wakes them.
    #[serde(default)]
    pub tell: Vec<TellDef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDef {
    pub exit: String,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveDef {
    pub entity: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnounceDef {
    pub at: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TellDef {
    pub who: String,
    pub text: String,
}

/// Seconds since the world epoch for "day 2, 14:00", "day 2 14:00:30" or
/// "14:00" (day 1).
pub fn parse_when(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase();
    let (day, clock) = match s.strip_prefix("day") {
        Some(rest) => {
            let rest = rest.trim_start();
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let day: i64 = rest[..end].parse().ok()?;
            (day, rest[end..].trim_start_matches([',', ' ']).trim())
        }
        None => (1, s.as_str()),
    };
    if day < 1 {
        return None;
    }
    Some((day - 1) * 86_400 + parse_clock(clock)?)
}

/// Seconds into the day for "06:00" or "18:30:15".
pub fn parse_clock(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    let n = |i: usize| -> Option<i64> { parts.get(i).map_or(Some(0), |p| p.trim().parse().ok()) };
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let (h, m, sec) = (n(0)?, n(1)?, n(2)?);
    ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&sec))
        .then_some(h * 3600 + m * 60 + sec)
}

impl SetDef {
    pub fn op(&self) -> StateOp {
        StateOp::SetProp {
            entity: self.entity.as_str().into(),
            key: self.key.clone(),
            value: self
                .value
                .as_ref()
                .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
                .unwrap_or(Value::Null),
        }
    }
}

fn to_json(t: &toml::Table) -> Props {
    t.iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect()
}

impl WorldFile {
    pub fn parse(text: &str) -> Result<Self, WorldError> {
        let mut wf: WorldFile = toml::from_str(text)?;
        wf.tidy();
        wf.validate()?;
        Ok(wf)
    }

    /// Read a world file, with the catalog files it names (relative to it).
    pub fn load(path: &std::path::Path) -> Result<Self, WorldError> {
        let read = |p: &std::path::Path| {
            std::fs::read_to_string(p)
                .map_err(|e| WorldError::Invalid(format!("reading {}: {e}", p.display())))
        };
        let mut wf: WorldFile = toml::from_str(&read(path)?)?;
        let dir = path.parent().unwrap_or(std::path::Path::new("."));
        for c in std::mem::take(&mut wf.world.catalogs) {
            let file: CatalogFile = toml::from_str(&read(&dir.join(&c))?)
                .map_err(|e| WorldError::Invalid(format!("catalog {c}: {e}")))?;
            wf.catalog.extend(file.entries);
        }
        wf.tidy();
        wf.validate()?;
        Ok(wf)
    }

    /// Say which part of the file a failed op came from, and what to fix.
    fn explain(&self, op: &StateOp, e: &tn_core::StateError) -> String {
        let kind_of = |id: &str| {
            if self.items.iter().any(|i| i.id == id) {
                "item"
            } else if self.characters.iter().any(|c| c.id == id) {
                "character"
            } else if self.locations.iter().any(|l| l.id == id) {
                "location"
            } else if self.regions.iter().any(|r| r.id == id) {
                "region"
            } else {
                "entity"
            }
        };
        let missing = match e {
            tn_core::StateError::Missing(m) => Some(m.as_str().to_owned()),
            _ => None,
        };
        let named = |m: &str| {
            if m.is_empty() {
                "an empty id \"\"".to_owned()
            } else {
                format!("{m:?}, which doesn't exist")
            }
        };
        match (op, &missing) {
            (
                StateOp::Create {
                    id,
                    container: Some(c),
                    ..
                },
                Some(m),
            ) if c.as_str() == m => {
                let what = kind_of(id.as_str());
                format!(
                    "{what} {id}: `in` names {} (list an item after the item or character that holds it)",
                    named(m)
                )
            }
            (StateOp::Link { exit, to, .. }, Some(m)) => {
                let base = exit
                    .as_str()
                    .strip_suffix("_back")
                    .filter(|b| self.exits.iter().any(|x| x.id == *b));
                match (base, to) {
                    (Some(b), _) => {
                        format!("exit {b}: `back` leads to `from`, which names {}", named(m))
                    }
                    (None, ExitTarget::Location { id }) if id.as_str() == m => {
                        format!(
                            "exit {exit}: `to` names {} (leave `to` out for an unexplored exit with a `hint`)",
                            named(m)
                        )
                    }
                    _ => format!("exit {exit}: `from` names {}", named(m)),
                }
            }
            (StateOp::Create { id, .. }, _)
            | (StateOp::SetProp { entity: id, .. }, _)
            | (StateOp::MoveTo { entity: id, .. }, _)
            | (StateOp::Rename { entity: id, .. }, _)
            | (StateOp::Destroy { entity: id }, _) => {
                format!("{} {id}: {e}", kind_of(id.as_str()))
            }
            (StateOp::Equip { character, .. }, _) | (StateOp::Unequip { character, .. }, _) => {
                format!("character {character}: {e}")
            }
            (StateOp::Link { exit, .. }, None) => format!("exit {exit}: {e}"),
        }
    }

    /// Treat optional references written as empty strings (`to = ""`, as
    /// generated files sometimes have) as left out.
    fn tidy(&mut self) {
        fn none_if_blank(v: &mut Option<String>) {
            if v.as_deref().is_some_and(|s| s.trim().is_empty()) {
                *v = None;
            }
        }
        for r in &mut self.regions {
            none_if_blank(&mut r.parent);
        }
        for l in &mut self.locations {
            none_if_blank(&mut l.region);
        }
        for e in &mut self.exits {
            none_if_blank(&mut e.to);
            none_if_blank(&mut e.hint);
            none_if_blank(&mut e.back);
            none_if_blank(&mut e.back_direction);
            none_if_blank(&mut e.direction);
        }
        for c in &mut self.characters {
            none_if_blank(&mut c.spot);
        }
        for i in &mut self.items {
            none_if_blank(&mut i.spot);
        }
    }

    pub fn start_time(&self) -> WorldTime {
        WorldTime::EPOCH + WorldDuration::secs(self.world.start_secs)
    }

    pub fn character(&self, id: &EntityId) -> Option<&CharacterDef> {
        self.characters.iter().find(|c| c.id == id.0)
    }

    /// Check ids are unique and every reference resolves.
    pub fn validate(&self) -> Result<(), WorldError> {
        let mut ids = BTreeSet::new();
        let mut add = |id: &str| {
            if id.is_empty() || !ids.insert(id.to_owned()) {
                Err(WorldError::Invalid(format!("duplicate or empty id {id:?}")))
            } else {
                Ok(())
            }
        };
        for r in &self.regions {
            add(&r.id)?;
        }
        for r in &self.regions {
            if let Some(p) = &r.parent
                && !self.regions.iter().any(|o| &o.id == p)
            {
                return Err(WorldError::Invalid(format!(
                    "region {} is in unknown region {p}",
                    r.id
                )));
            }
        }
        for l in &self.locations {
            add(&l.id)?;
            if let Some(r) = &l.region
                && !self.regions.iter().any(|o| &o.id == r)
            {
                return Err(WorldError::Invalid(format!(
                    "location {} is in unknown region {r}",
                    l.id
                )));
            }
            if l.x.is_some() != l.y.is_some() {
                return Err(WorldError::Invalid(format!(
                    "location {} needs both x and y, or neither",
                    l.id
                )));
            }
        }
        for e in &self.exits {
            add(&e.id)?;
            if let Some(t) = &e.through
                && !["open", "sound", "muffled", "none"].contains(&t.trim().to_lowercase().as_str())
            {
                return Err(WorldError::Invalid(format!(
                    "exit {}: through is \"open\", \"sound\", \"muffled\" or \"none\", not {t:?}",
                    e.id
                )));
            }
            match (&e.to, &e.hint) {
                (Some(_), _) => {}
                (None, Some(h)) if !h.trim().is_empty() => {
                    if e.back.is_some() {
                        return Err(WorldError::Invalid(format!(
                            "exit {} is unexplored (no `to`), so it can't have `back` yet",
                            e.id
                        )));
                    }
                }
                (None, _) => {
                    return Err(WorldError::Invalid(format!(
                        "exit {} needs `to`, or a `hint` if it is unexplored",
                        e.id
                    )));
                }
            }
            if e.back.is_some() {
                add(&format!("{}_back", e.id))?;
            }
        }
        for i in &self.items {
            add(&i.id)?;
        }
        for c in &self.characters {
            add(&c.id)?;
            if c.location.is_empty() && c.build.is_none() {
                return Err(WorldError::Invalid(format!(
                    "character {} needs a location (in), unless it has a build",
                    c.id
                )));
            }
        }
        // A spot is somewhere in a place, not in someone's pocket.
        let is_place = |id: &str| self.locations.iter().any(|l| l.id == id);
        for (what, id, within, spot) in self
            .characters
            .iter()
            .map(|c| ("character", &c.id, &c.location, &c.spot))
            .chain(
                self.items
                    .iter()
                    .map(|i| ("item", &i.id, &i.container, &i.spot)),
            )
        {
            if let Some(s) = spot
                && !is_place(within)
            {
                return Err(WorldError::Invalid(format!(
                    "{what} {id}: `spot = {s:?}` needs `in` to name a location, not {within:?}"
                )));
            }
        }
        // Folding the ops checks every reference and containment.
        let mut state = WorldState::new();
        let ops = self.to_ops();
        state
            .apply_all(&ops)
            .map_err(|(i, e)| WorldError::Invalid(self.explain(&ops[i], &e)))?;
        for f in &self.factions {
            add(&f.id)?;
        }
        for ch in &self.channels {
            add(&ch.id)?;
            for m in &ch.members {
                if !self.characters.iter().any(|c| &c.id == m) {
                    return Err(WorldError::Invalid(format!(
                        "channel {} has unknown member {m}",
                        ch.id
                    )));
                }
            }
        }
        if let Some(t) = &self.world.time_travel {
            for w in &t.who {
                if !self.characters.iter().any(|c| &c.id == w) {
                    return Err(WorldError::Invalid(format!(
                        "time_travel names unknown character {w}"
                    )));
                }
            }
        }
        for c in &self.characters {
            for k in &c.knows {
                if !self.characters.iter().any(|o| &o.id == k) {
                    return Err(WorldError::Invalid(format!(
                        "character {} knows unknown character {k}",
                        c.id
                    )));
                }
            }
        }
        for w in &self.watchers {
            for c in &w.when {
                for r in [Some(&c.entity), c.within.as_ref(), c.at.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    if state.get(&r.as_str().into()).is_none() {
                        return Err(WorldError::Invalid(format!(
                            "watcher {} names unknown entity {r}",
                            w.id
                        )));
                    }
                }
            }
            let character = |id: &str| {
                state
                    .get(&id.into())
                    .is_some_and(|e| e.kind == EntityKind::Character)
            };
            let bad = |what: String| Err(WorldError::Invalid(format!("watcher {}: {what}", w.id)));
            if let Some(who) = &w.who
                && who != "any"
                && !character(who)
            {
                return bad(format!("who = {who:?} is not a character or \"any\""));
            }
            if w.judge.is_some() && w.who.is_none() {
                return bad("a judged watcher needs who (a character id or \"any\")".into());
            }
            if w.judge.is_none() && w.when.is_empty() {
                return bad("needs when conditions or a judge question".into());
            }
            if let Some(at) = &w.at
                && state.get(&at.as_str().into()).is_none()
            {
                return bad(format!("unknown location {at}"));
            }
            if let Some(g) = &w.give
                && state
                    .get(&g.as_str().into())
                    .is_none_or(|e| e.kind != EntityKind::Item)
            {
                return bad(format!("gives unknown item {g}"));
            }
            if let Some(q) = &w.offer
                && !self.quests.iter().any(|x| &x.id == q)
            {
                return bad(format!("offers unknown quest {q}"));
            }
            if let Some(c) = &w.choose
                && !self.choices.iter().any(|x| &x.id == c)
            {
                return bad(format!("offers unknown choice {c}"));
            }
            for n in &w.notify {
                if !character(n) {
                    return bad(format!("notifies unknown character {n}"));
                }
            }
            if w.judge.is_some() && !matches!(w.effect(), "reward" | "end_scenario") {
                return bad("a judged watcher's effect is reward or end_scenario".into());
            }
            if w.effect() == "reward" {
                // The earner: who, or a character the conditions are about,
                // or one something must be within.
                let earner = w.who.clone().or_else(|| {
                    w.when
                        .iter()
                        .flat_map(|c| std::iter::once(c.entity.clone()).chain(c.within.clone()))
                        .find(|e| character(e))
                });
                if earner.is_none() {
                    return bad(
                        "a reward needs who, or a condition about a character or something within one"
                            .into(),
                    );
                }
                if w.who.as_deref() == Some("any") && w.judge.is_none() {
                    return bad("who = \"any\" needs a judge question".into());
                }
            }
            match (w.effect(), &w.set) {
                ("end_scenario", None) | ("reward", None) => {}
                ("set_prop", Some(set)) => {
                    if state.get(&set.entity.as_str().into()).is_none() {
                        return Err(WorldError::Invalid(format!(
                            "watcher {} sets a property on unknown entity {}",
                            w.id, set.entity
                        )));
                    }
                }
                ("set_prop", None) => {
                    return Err(WorldError::Invalid(format!(
                        "watcher {}: set_prop needs set = {{ entity, key, value }}",
                        w.id
                    )));
                }
                ("end_scenario", Some(_)) => {
                    return Err(WorldError::Invalid(format!(
                        "watcher {}: set only goes with effect = \"set_prop\"",
                        w.id
                    )));
                }
                (other, _) => {
                    return Err(WorldError::Invalid(format!(
                        "watcher {}: unsupported effect {other}",
                        w.id
                    )));
                }
            }
        }
        let mut schedules = BTreeSet::new();
        for s in &self.schedules {
            let bad = |m: String| Err(WorldError::Invalid(format!("schedule {}: {m}", s.id)));
            if s.id.is_empty() || !schedules.insert(s.id.as_str()) {
                return bad("duplicate or empty id".into());
            }
            if let Some(a) = &s.at
                && parse_when(a).is_none()
            {
                return bad(format!("at should look like \"day 2, 14:00\", not {a:?}"));
            }
            if let Some(d) = &s.daily
                && parse_clock(d).is_none()
            {
                return bad(format!("daily should look like \"06:00\", not {d:?}"));
            }
            if s.at.is_some() && s.daily.is_some() {
                return bad("use at or daily, not both".into());
            }
            if s.at.is_none() && s.daily.is_none() && s.when.is_empty() {
                return bad("needs at, daily or when".into());
            }
            let exists = |id: &str| state.get(&id.into()).is_some();
            for c in &s.when {
                if !exists(&c.entity) {
                    return bad(format!("when names unknown {}", c.entity));
                }
            }
            for x in &s.set {
                if !exists(&x.entity) {
                    return bad(format!("set names unknown {}", x.entity));
                }
            }
            for l in &s.link {
                match state.get(&l.exit.as_str().into()) {
                    Some(e) if e.kind == EntityKind::Exit => {}
                    _ => return bad(format!("link names unknown exit {}", l.exit)),
                }
                match (&l.to, &l.hint) {
                    (Some(to), _)
                        if state
                            .get(&to.as_str().into())
                            .is_some_and(|e| e.kind == EntityKind::Location) => {}
                    (Some(to), _) => return bad(format!("link to unknown place {to}")),
                    (None, Some(h)) if !h.trim().is_empty() => {}
                    _ => return bad(format!("link {} needs to or hint", l.exit)),
                }
            }
            for m in &s.moves {
                if !exists(&m.entity) || !exists(&m.to) {
                    return bad(format!("move names unknown {} or {}", m.entity, m.to));
                }
            }
            for a in &s.announce {
                if !exists(&a.at) {
                    return bad(format!("announce at unknown place {}", a.at));
                }
            }
            for t in &s.tell {
                if !state
                    .get(&t.who.as_str().into())
                    .is_some_and(|e| e.kind == EntityKind::Character)
                {
                    return bad(format!("tell names unknown character {}", t.who));
                }
            }
        }
        let mut quests = BTreeSet::new();
        for q in &self.quests {
            if q.id.is_empty() || !quests.insert(q.id.as_str()) {
                return Err(WorldError::Invalid(format!(
                    "duplicate or empty quest id {:?}",
                    q.id
                )));
            }
            if q.objectives.is_empty() {
                return Err(WorldError::Invalid(format!(
                    "quest {} has no objectives",
                    q.id
                )));
            }
            for o in &q.objectives {
                if !self.watchers.iter().any(|w| &w.id == o) {
                    return Err(WorldError::Invalid(format!(
                        "quest {} has unknown objective {o} (objectives are watcher ids)",
                        q.id
                    )));
                }
            }
            for h in &q.holders {
                if !self.characters.iter().any(|c| &c.id == h) {
                    return Err(WorldError::Invalid(format!(
                        "quest {} is for unknown character {h}",
                        q.id
                    )));
                }
            }
            if let Some(g) = &q.give
                && !self.items.iter().any(|i| &i.id == g)
            {
                return Err(WorldError::Invalid(format!(
                    "quest {} gives unknown item {g}",
                    q.id
                )));
            }
        }
        let mut choice_ids = BTreeSet::new();
        for c in &self.choices {
            let bad = |what: String| Err(WorldError::Invalid(format!("choice {}: {what}", c.id)));
            if c.id.is_empty() || !choice_ids.insert(c.id.as_str()) {
                return bad("duplicate or empty id".into());
            }
            let modes = [c.pick.is_some(), c.points.is_some(), c.budget.is_some()];
            if modes.iter().filter(|m| **m).count() > 1 {
                return bad("use only one of pick, points and budget".into());
            }
            if c.options.is_empty() && c.generate.is_none() && c.from.is_none() {
                return bad("needs options, from (a catalog category) or generate".into());
            }
            if let Some(cat) = &c.from
                && c.generate.is_none()
                && c.all_options(&self.catalog).is_empty()
            {
                return bad(format!("no catalog entries in category {cat}"));
            }
            let mut seen = BTreeSet::new();
            for o in &c.options {
                if o.id.is_empty() || !seen.insert(o.id.as_str()) {
                    return bad(format!("duplicate or empty option id {:?}", o.id));
                }
            }
        }
        let mut entries = BTreeSet::new();
        for e in &self.catalog {
            if e.id.is_empty() || !entries.insert(e.id.as_str()) {
                return Err(WorldError::Invalid(format!(
                    "duplicate or empty catalog entry id {:?}",
                    e.id
                )));
            }
        }
        for (o, whose) in self
            .catalog
            .iter()
            .map(|o| (o, "catalog".to_owned()))
            .chain(
                self.choices
                    .iter()
                    .flat_map(|c| c.options.iter().map(|o| (o, format!("choice {}", c.id)))),
            )
        {
            if let Some(q) = &o.quest
                && !self.quests.iter().any(|x| &x.id == q)
            {
                return Err(WorldError::Invalid(format!(
                    "{whose}: {} gives unknown quest {q}",
                    o.id
                )));
            }
            if let Some(g) = &o.give
                && !self.items.iter().any(|i| &i.id == g)
            {
                return Err(WorldError::Invalid(format!(
                    "{whose}: {} gives unknown item {g}",
                    o.id
                )));
            }
        }
        for c in &self.characters {
            if let Some(b) = &c.build {
                if !c.location.is_empty() && !self.locations.iter().any(|l| l.id == c.location) {
                    return Err(WorldError::Invalid(format!(
                        "character {} starts in unknown location {}",
                        c.id, c.location
                    )));
                }
                for s in &b.sections {
                    if !self.choices.iter().any(|x| &x.id == s) {
                        return Err(WorldError::Invalid(format!(
                            "character {} builds with unknown choice {s}",
                            c.id
                        )));
                    }
                }
            }
        }
        for f in &self.factions {
            if f.id.is_empty() || f.name.trim().is_empty() {
                return Err(WorldError::Invalid(
                    "a faction needs an id and a name".into(),
                ));
            }
            for m in &f.members {
                if !self.characters.iter().any(|c| &c.id == m) {
                    return Err(WorldError::Invalid(format!(
                        "faction {} has unknown member {m}",
                        f.id
                    )));
                }
            }
            if f.every_hours.is_some_and(|h| h <= 0.0) {
                return Err(WorldError::Invalid(format!(
                    "faction {}: every_hours must be positive",
                    f.id
                )));
            }
        }
        let mut wikis = BTreeSet::new();
        for w in &self.world.wikis {
            if w.id.is_empty() || !wikis.insert(w.id.as_str()) {
                return Err(WorldError::Invalid(format!(
                    "duplicate or empty wiki id {:?}",
                    w.id
                )));
            }
            if !w.api.starts_with("https://") {
                return Err(WorldError::Invalid(format!(
                    "wiki {}: api must be an https URL",
                    w.id
                )));
            }
        }
        if !self.world.catalogs.is_empty() {
            return Err(WorldError::Invalid(
                "catalogs are files next to the world file; load it with WorldFile::load".into(),
            ));
        }
        if let Some(l) = &self.world.level_up
            && !self.choices.iter().any(|c| &c.id == l)
        {
            return Err(WorldError::Invalid(format!(
                "level_up names unknown choice {l}"
            )));
        }
        if self.world.levels.windows(2).any(|w| w[0] >= w[1]) {
            return Err(WorldError::Invalid("levels must increase".into()));
        }
        let mut books = BTreeSet::new();
        for b in &self.rulebook {
            if b.id.is_empty() || !books.insert(b.id.as_str()) {
                return Err(WorldError::Invalid(format!(
                    "duplicate or empty rulebook id {:?}",
                    b.id
                )));
            }
        }
        Ok(())
    }

    /// The ops that create this world, in dependency order.
    /// Every location's coordinates: as given, or laid out from the exits.
    pub fn positions(&self) -> std::collections::BTreeMap<EntityId, (f64, f64)> {
        let locations: Vec<(EntityId, Option<(f64, f64)>)> = self
            .locations
            .iter()
            .map(|l| (l.id.as_str().into(), l.x.zip(l.y)))
            .collect();
        let exits: Vec<(EntityId, EntityId, Option<String>, i64)> = self
            .exits
            .iter()
            .filter_map(|e| {
                Some((
                    e.from.as_str().into(),
                    e.to.as_deref()?.into(),
                    e.direction.clone(),
                    e.travel_secs,
                ))
            })
            .collect();
        geo::layout(&locations, &exits)
    }

    pub fn to_ops(&self) -> Vec<StateOp> {
        let mut ops = Vec::new();
        // Parents first, so a region can sit inside one listed after it.
        let mut placed: Vec<&str> = Vec::new();
        while placed.len() < self.regions.len() {
            let before = placed.len();
            for r in &self.regions {
                if placed.contains(&r.id.as_str())
                    || r.parent.as_deref().is_some_and(|p| {
                        !placed.contains(&p) && self.regions.iter().any(|o| o.id == p)
                    })
                {
                    continue;
                }
                let mut props = tn_core::Props::new();
                props.insert("summary".into(), json!(r.summary));
                ops.push(StateOp::Create {
                    id: r.id.as_str().into(),
                    kind: EntityKind::Region,
                    name: r.name.clone(),
                    container: r.parent.as_deref().map(EntityId::from),
                    props,
                });
                placed.push(&r.id);
            }
            if placed.len() == before {
                break; // a cycle; validation reports the missing parent
            }
        }
        let positions = self.positions();
        for l in &self.locations {
            let mut props = to_json(&l.props);
            props.insert("description".into(), json!(l.description));
            if l.outdoors {
                props.insert("outdoors".into(), json!(true));
            }
            if let Some(light) = &l.light {
                props.insert("light".into(), json!(light.trim().to_lowercase()));
            }
            if !l.spots.is_empty() {
                props.insert("spots".into(), json!(l.spots));
            }
            if let Some((x, y)) = positions.get(&EntityId::from(l.id.as_str())) {
                props.insert("x".into(), json!((x * 10.0).round() / 10.0));
                props.insert("y".into(), json!((y * 10.0).round() / 10.0));
            }
            if let Some(r) = &l.region {
                props.insert("region".into(), json!(r));
            }
            ops.push(StateOp::Create {
                id: l.id.as_str().into(),
                kind: EntityKind::Location,
                name: l.name.clone(),
                container: None,
                props,
            });
        }
        for e in &self.exits {
            let mut exit =
                |id: String, from: &str, to: ExitTarget, name: &str, dir: &Option<String>| {
                    let mut props = to_json(&e.props);
                    props.insert("travel_secs".into(), json!(e.travel_secs));
                    if let Some(t) = &e.through {
                        props.insert("through".into(), json!(t));
                    }
                    if let Some(d) = dir {
                        props.insert("direction".into(), json!(d));
                    }
                    if let Some(d) = &e.description {
                        props.insert("description".into(), json!(d));
                    }
                    ops.push(StateOp::Create {
                        id: id.as_str().into(),
                        kind: EntityKind::Exit,
                        name: name.to_owned(),
                        container: None,
                        props,
                    });
                    ops.push(StateOp::Link {
                        exit: id.into(),
                        from: from.into(),
                        to,
                    });
                };
            let target = match (&e.to, &e.hint) {
                (Some(to), _) => ExitTarget::Location {
                    id: to.as_str().into(),
                },
                (None, hint) => ExitTarget::Stub {
                    hint: hint.clone().unwrap_or_default(),
                },
            };
            exit(e.id.clone(), &e.from, target, &e.name, &e.direction);
            if let (Some(back), Some(to)) = (&e.back, &e.to) {
                exit(
                    format!("{}_back", e.id),
                    to,
                    ExitTarget::Location {
                        id: e.from.as_str().into(),
                    },
                    back,
                    &e.back_direction,
                );
            }
        }
        for c in &self.characters {
            let mut props = to_json(&c.props);
            props.insert("description".into(), json!(c.description));
            props.insert("sheet".into(), json!(c.sheet));
            props.insert("goals".into(), json!(c.goals));
            if let Some(l) = &c.looks {
                props.insert("looks".into(), json!(l));
            }
            if let Some(s) = &c.spot {
                props.insert("spot".into(), json!(s));
            }
            if !c.knows.is_empty() {
                props.insert("knows".into(), json!(c.knows));
            }
            let quests: serde_json::Map<String, Value> = self
                .quests
                .iter()
                .filter(|q| q.holders.contains(&c.id))
                .map(|q| (q.id.clone(), q.entry(&self.watchers)))
                .collect();
            if !quests.is_empty() {
                props.insert("quests".into(), Value::Object(quests));
            }
            if let Some(t) = &self.world.time_travel
                && t.applies_to(&c.id)
            {
                props.insert(
                    "time_travel".into(),
                    json!({"saves": t.saves, "on_death": t.on_death}),
                );
            }
            if let Some(b) = &c.build {
                props.insert(
                    "build".into(),
                    json!({"points": b.points, "left": b.points, "sections": b.sections, "next": 0,
                           "start": (!c.location.is_empty()).then_some(&c.location)}),
                );
            }
            ops.push(StateOp::Create {
                id: c.id.as_str().into(),
                kind: EntityKind::Character,
                name: c.name.clone(),
                // Someone still to be built waits outside the world.
                container: (c.build.is_none() && !c.location.is_empty())
                    .then(|| c.location.as_str().into()),
                props,
            });
        }
        for i in &self.items {
            let mut props = to_json(&i.props);
            props.insert("description".into(), json!(i.description));
            if let Some(s) = &i.spot {
                props.insert("spot".into(), json!(s));
            }
            ops.push(StateOp::Create {
                id: i.id.as_str().into(),
                kind: EntityKind::Item,
                name: i.name.clone(),
                container: Some(i.container.as_str().into()),
                props,
            });
        }
        for f in &self.factions {
            let mut props = tn_core::Props::new();
            for (k, v) in [
                ("description", &f.description),
                ("goals", &f.goals),
                ("resources", &f.resources),
                ("relationships", &f.relationships),
                ("plan", &f.plan),
            ] {
                if !v.trim().is_empty() {
                    props.insert(k.into(), json!(v.trim()));
                }
            }
            props.insert("members".into(), json!(f.members));
            let hours = f.every_hours.or(self.world.faction_hours).unwrap_or(24.0);
            props.insert("every_secs".into(), json!((hours * 3600.0).round() as i64));
            ops.push(StateOp::Create {
                id: f.id.as_str().into(),
                kind: EntityKind::Faction,
                name: f.name.clone(),
                container: None,
                props,
            });
        }
        for ch in &self.channels {
            let mut props = tn_core::Props::new();
            props.insert("description".into(), json!(ch.description));
            props.insert("members".into(), json!(ch.members));
            ops.push(StateOp::Create {
                id: ch.id.as_str().into(),
                kind: EntityKind::Channel,
                name: ch.name.clone(),
                container: None,
                props,
            });
        }
        ops
    }
}

/// Create a world and its `main` branch from a world file.
pub async fn import(store: &Store, wf: &WorldFile) -> Result<(World, Branch), WorldError> {
    wf.validate()?;
    let world = store.create_world(&wf.world.name).await?;
    store
        .set_world_definition(world.id, &serde_json::to_string(wf)?)
        .await?;
    let branch = store.create_branch(world.id, "main").await?;
    store
        .append(
            branch.id,
            EventDraft::new(
                wf.start_time(),
                EventKind::StateChange(wf.to_ops()),
                Visibility::System,
            )
            .source(Source::Import),
            vec![],
        )
        .await?;
    Ok((world, branch))
}

/// The definition stored with a world at import.
pub async fn load_definition(store: &Store, world: WorldId) -> Result<WorldFile, WorldError> {
    let json = store
        .world_definition(world)
        .await?
        .ok_or_else(|| WorldError::Invalid(format!("world {world} has no stored definition")))?;
    Ok(serde_json::from_str(&json)?)
}

#[cfg(test)]
mod tests {

    #[test]
    fn times() {
        assert_eq!(parse_when("day 2, 14:00"), Some(86_400 + 14 * 3600));
        assert_eq!(
            parse_when("Day 3 06:30:15"),
            Some(2 * 86_400 + 6 * 3600 + 1815)
        );
        assert_eq!(parse_when("08:10"), Some(8 * 3600 + 600));
        assert_eq!(parse_when("day 0, 08:00"), None);
        assert_eq!(parse_clock("25:00"), None);
        assert_eq!(parse_clock("noon"), None);
    }
    use super::*;

    const AMULET: &str = include_str!("../../../worlds/amulet.toml");

    const SMALL: &str = r#"
[world]
name = "Small"

[[location]]
id = "yard"
name = "The Yard"
description = "A yard."

[[exit]]
id = "lane"
from = "yard"
name = "the lane"
"#;

    fn err(text: &str) -> String {
        WorldFile::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn empty_to_means_unexplored_and_errors_name_the_entry() {
        // `to = ""` beside a hint is an unexplored exit, as if `to` were left out.
        let wf = WorldFile::parse(&format!("{SMALL}to = \"\"\nhint = \"a muddy lane\"\n")).unwrap();
        assert_eq!(wf.exits[0].to, None);

        let e = err(&format!("{SMALL}to = \"barn\"\n"));
        assert!(
            e.contains("exit lane: `to` names \"barn\", which doesn't exist"),
            "{e}"
        );
        let e = err(&format!(
            "{SMALL}to = \"yard\"\n\n[[item]]\nid = \"pail\"\nname = \"a pail\"\ndescription = \"x\"\nin = \"shed\"\n"
        ));
        assert!(
            e.contains("item pail: `in` names \"shed\", which doesn't exist"),
            "{e}"
        );
        let e = err(&format!(
            "{SMALL}to = \"yard\"\n\n[[character]]\nid = \"bo\"\nname = \"Bo\"\nin = \"loft\"\ndescription = \"x\"\n"
        ));
        assert!(e.contains("character bo: `in` names \"loft\""), "{e}");
        assert!(!e.contains('#'), "{e}");
    }

    #[test]
    fn catalogs_load_from_files_and_feed_choices() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("cat")).unwrap();
        std::fs::write(
            dir.path().join("cat/powers.toml"),
            r#"
[[entry]]
id = "flight"
name = "Flight"
category = "power"
cost = 4
tags = ["mover"]

[[entry]]
id = "brute"
name = "Brute"
category = "power"
cost = 3
tags = ["brute"]
"#,
        )
        .unwrap();
        let world = r#"
[world]
name = "Test"
catalogs = ["cat/powers.toml"]

[[location]]
id = "yard"
name = "Yard"
description = "A yard."

[[character]]
id = "ash"
name = "Ash"
description = "A stranger."
build = { points = 5, sections = ["movers"] }

[[choice]]
id = "movers"
prompt = "Pick a movement power."
from = "power"
tags = ["mover"]
"#;
        std::fs::write(dir.path().join("w.toml"), world).unwrap();
        let wf = WorldFile::load(&dir.path().join("w.toml")).unwrap();
        assert!(wf.world.catalogs.is_empty());
        assert_eq!(wf.catalog.len(), 2);
        let opts: Vec<String> = wf.choices[0]
            .all_options(&wf.catalog)
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert_eq!(opts, ["flight"]);
        // The catalog is part of the stored definition.
        let back: WorldFile = serde_json::from_str(&serde_json::to_string(&wf).unwrap()).unwrap();
        assert_eq!(back, wf);
        // Parsing alone can't read the files.
        assert!(WorldFile::parse(world).is_err());
        // A built character waits outside the world.
        let mut state = WorldState::new();
        state.apply_all(&wf.to_ops()).unwrap();
        let ash = state.get(&"ash".into()).unwrap();
        assert_eq!(ash.container, None);
        assert_eq!(ash.props["build"]["left"], json!(5));
        // Without a build, a character needs a place.
        let bad = world
            .replace("catalogs = [\"cat/powers.toml\"]", "")
            .replace("build = { points = 5, sections = [\"movers\"] }", "")
            .replace("from = \"power\"\ntags = [\"mover\"]", "generate = 1");
        let err = WorldFile::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("needs a location"), "{err}");
    }

    #[test]
    fn rulebooks_parse_and_chunk() {
        let wf = WorldFile::parse(
            r##"
[world]
name = "Test"
dice = "contested"
ruleset = "pbta"

[[rulebook]]
id = "metals"
title = "Metal magic"
text = """
Burning a metal grants a power.

## Iron
Pulls on nearby metal.

## Steel
Pushes on nearby metal.
"""
"##,
        )
        .unwrap();
        assert_eq!(wf.world.dice, DicePolicy::Contested);
        assert_eq!(wf.world.ruleset, Ruleset::Pbta);
        let chunks = rule_chunks(&wf.rulebook, 800);
        assert_eq!(
            chunks,
            [
                "[Metal magic] Burning a metal grants a power.",
                "[Metal magic > Iron] Pulls on nearby metal.",
                "[Metal magic > Steel] Pushes on nearby metal.",
            ]
        );
    }

    #[test]
    fn amulet_world_parses_and_validates() {
        let wf = WorldFile::parse(AMULET).unwrap();
        let mut state = WorldState::new();
        state.apply_all(&wf.to_ops()).unwrap();
        assert_eq!(
            state.location_of(&"amulet".into()),
            Some(&EntityId::from("cellar"))
        );
        assert!(wf.characters.iter().any(|c| c.mind == MindKind::Npc));
        assert_eq!(wf.watchers.len(), 1);
    }

    #[test]
    fn spaceship_world_parses_and_validates() {
        let wf = WorldFile::parse(include_str!("../../../worlds/spaceship.toml")).unwrap();
        let mut state = WorldState::new();
        state.apply_all(&wf.to_ops()).unwrap();
        let pip = state.get(&"pip".into()).unwrap();
        assert_eq!(pip.props["hidden"], json!(true));
        assert_eq!(
            state.location_of(&"coupling".into()),
            Some(&EntityId::from("crawlway"))
        );
        for (who, quest) in [("imani", "air"), ("sol", "stowaway"), ("vesna", "mutiny")] {
            let c = state.get(&who.into()).unwrap();
            assert!(c.props["quests"].get(quest).is_some(), "{who}");
        }
        assert_eq!(wf.world.ruleset, Ruleset::D20);
        assert_eq!(wf.choices[0].all_options(&wf.catalog).len(), 4);
    }

    #[test]
    fn characters_and_items_start_at_spots() {
        let world = |item_in: &str| {
            format!(
                r#"
            [world]
            name = "inn"
            [[location]]
            id = "taproom"
            name = "Taproom"
            description = "."
            spots = ["the bar", "the hearth"]
            [[character]]
            id = "rye"
            name = "Rye"
            description = "."
            in = "taproom"
            spot = "the bar"
            [[item]]
            id = "knife"
            name = "a knife"
            description = "."
            in = "{item_in}"
            spot = "the hearth"
            [[item]]
            id = "cup"
            name = "a cup"
            description = "."
            in = "taproom"
            spot = ""
            "#
            )
        };
        let wf = WorldFile::parse(&world("taproom")).unwrap();
        let mut state = WorldState::new();
        state.apply_all(&wf.to_ops()).unwrap();
        let spot = |id: &str| state.get(&id.into()).unwrap().props.get("spot").cloned();
        assert_eq!(spot("rye"), Some(json!("the bar")));
        assert_eq!(spot("knife"), Some(json!("the hearth")));
        assert_eq!(spot("cup"), None);
        let e = err(&world("rye"));
        assert!(e.contains("item knife") && e.contains("spot"), "{e}");
    }

    #[test]
    fn rejects_dangling_references() {
        let bad = r#"
            [world]
            name = "bad"
            [[location]]
            id = "a"
            name = "A"
            description = "."
            [[item]]
            id = "x"
            name = "X"
            description = "."
            in = "nowhere"
        "#;
        assert!(matches!(WorldFile::parse(bad), Err(WorldError::Invalid(_))));
    }

    #[test]
    fn set_prop_watchers() {
        let base = r#"
            [world]
            name = "w"
            [[location]]
            id = "a"
            name = "A"
            description = "."
            [[character]]
            id = "sam"
            name = "Sam"
            in = "a"
            description = "."
            props = { hidden = true }
            [[watcher]]
            id = "found"
            description = "Found."
            when = [{ entity = "sam", at = "a" }]
        "#;
        let ok = format!(
            "{base}effect = \"set_prop\"\nset = {{ entity = \"sam\", key = \"hidden\", value = false }}\n"
        );
        let wf = WorldFile::parse(&ok).unwrap();
        assert_eq!(
            wf.watchers[0].set.as_ref().unwrap().op(),
            StateOp::SetProp {
                entity: "sam".into(),
                key: "hidden".into(),
                value: Value::Bool(false)
            }
        );
        for bad in [
            format!("{base}effect = \"set_prop\"\n"),
            format!("{base}set = {{ entity = \"sam\", key = \"hidden\" }}\n"),
            format!(
                "{base}effect = \"set_prop\"\nset = {{ entity = \"nobody\", key = \"hidden\" }}\n"
            ),
        ] {
            assert!(
                matches!(WorldFile::parse(&bad), Err(WorldError::Invalid(_))),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn import_writes_state_and_definition() {
        let store = Store::open_in_memory().await.unwrap();
        let wf = WorldFile::parse(AMULET).unwrap();
        let (world, branch) = import(&store, &wf).await.unwrap();
        let (_, state) = store.head_state(branch.id).await.unwrap();
        assert!(state.get(&"tower".into()).is_some());
        assert_eq!(
            state.get(&"trapdoor_back".into()).unwrap().target,
            Some(ExitTarget::Location {
                id: "tavern".into()
            })
        );
        assert_eq!(load_definition(&store, world.id).await.unwrap(), wf);
    }
}
