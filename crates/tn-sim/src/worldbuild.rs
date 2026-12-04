//! Growing the world on demand (design §9.3).
//!
//! An unexplored exit (a stub) leads somewhere not generated yet. When someone
//! goes through, the worldbuilder makes the place, in two passes:
//!
//! - **Plan**: name, gist, region, how the way back is called, which other
//!   stubs nearby lead to the same place, which nearby places it should link
//!   to, and which new unexplored exits it opens.
//! - **Detail**: the description, things, people and lasting facts.
//!
//! Both passes see a context bundle built by queries rather than guesses: the
//! region chain's summaries, places within reach of the implied position with
//! their exits, other stubs pointing the same way, lore about the area, and the
//! world's rules. Merging stubs and linking to nearby places is what keeps the
//! map a dense graph instead of an endless tree.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tn_core::{
    Entity, EntityId, EntityKind, ExitTarget, LlmCallId, LoreFact, Props, StateOp, WorldState,
};
use tn_llm::{CallContext, CompletionRequest, ContentBlock, Gateway, LlmError, Message, ToolDef};
use tn_world::geo;

use crate::describe::description;

/// Most recent facts about the area given to the worldbuilder.
const LOCAL_LORE: usize = 30;
/// Most facts from farther away, chosen by relevance.
const RELATED_LORE: usize = 15;

/// Roles tried in order for folding facts into region summaries.
const FOLD_ROLES: &[&str] = &["summarize", "worldbuild", "resolver", "narrator", "player"];
/// A region's summary is rewritten once this many new facts are about it.
pub const FOLD_AFTER: usize = 8;
/// The prop on a region holding the seq of the last fact folded into it.
pub const FOLDED_SEQ: &str = "folded_seq";

/// Roles tried in order for building places.
const ROLES: &[&str] = &["worldbuild", "resolver", "narrator", "player"];

/// A place and everything that comes with it, ready to apply.
#[derive(Clone, Debug)]
pub struct Built {
    pub location: EntityId,
    pub ops: Vec<StateOp>,
    /// People created with it, who need minds.
    pub people: Vec<EntityId>,
    pub facts: Vec<String>,
    pub calls: Vec<LlmCallId>,
}

/// Where a new character enters the world.
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub location: EntityId,
    /// How they come to be there, as others nearby see it.
    pub arrival: String,
    /// Their starting situation, for their sheet.
    pub situation: String,
}

#[derive(Clone)]
pub struct Worldbuilder {
    gateway: Arc<Gateway>,
    ctx: CallContext,
    rules: String,
    tone: String,
}

#[derive(Debug, Deserialize)]
struct Plan {
    name: String,
    #[serde(default)]
    gist: String,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    new_region: Option<NewRegion>,
    #[serde(default)]
    back_name: Option<String>,
    #[serde(default)]
    back_direction: Option<String>,
    #[serde(default)]
    same_as_stubs: Vec<String>,
    #[serde(default)]
    connect_to: Vec<Connection>,
    #[serde(default)]
    new_stubs: Vec<NewStub>,
}

#[derive(Debug, Deserialize)]
struct NewRegion {
    name: String,
    #[serde(default)]
    summary: String,
    #[serde(default, rename = "in")]
    parent: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Connection {
    location: String,
    name: String,
    #[serde(default)]
    direction: Option<String>,
    back_name: String,
    #[serde(default)]
    back_direction: Option<String>,
    #[serde(default)]
    travel_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct NewStub {
    name: String,
    #[serde(default)]
    direction: Option<String>,
    hint: String,
    #[serde(default)]
    travel_secs: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Detail {
    description: String,
    #[serde(default)]
    outdoors: bool,
    #[serde(default)]
    light: Option<String>,
    #[serde(default)]
    spots: Vec<String>,
    #[serde(default)]
    items: Vec<NewItem>,
    #[serde(default)]
    people: Vec<NewPerson>,
    #[serde(default)]
    facts: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct NewItem {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    fixed: bool,
    #[serde(default)]
    container: bool,
}

#[derive(Debug, Deserialize)]
struct NewPerson {
    name: String,
    #[serde(default)]
    looks: Option<String>,
    description: String,
    #[serde(default)]
    sheet: String,
    #[serde(default)]
    goals: String,
}

fn plan_tool() -> ToolDef {
    ToolDef {
        name: "plan_place".into(),
        description: "Plan the place this unexplored way leads to.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The place's name, e.g. \"The Drowned Mill\"."},
                "gist": {"type": "string", "description": "One sentence: what it is and why it's interesting."},
                "region": {"type": "string", "description": "Id of an existing region it belongs to, if any."},
                "new_region": {"type": "object", "description": "Only if it begins a new area no listed region covers.", "properties": {"name": {"type": "string"}, "summary": {"type": "string"}, "in": {"type": "string", "description": "Id of the larger region it is part of."}}, "required": ["name", "summary"]},
                "back_name": {"type": "string", "description": "What the way back is called from the new place, e.g. \"the track back down to the village\"."},
                "back_direction": {"type": "string", "description": "Compass direction of the way back, usually the opposite of the way in."},
                "same_as_stubs": {"type": "array", "items": {"type": "string"}, "description": "Ids of other unexplored exits listed nearby that clearly lead to this same place."},
                "connect_to": {"type": "array", "description": "Ways between the new place and existing nearby places it should plausibly link to (a shared lane, a back door). Only listed places; usually zero to two.", "items": {"type": "object", "properties": {"location": {"type": "string", "description": "Existing location id."}, "name": {"type": "string", "description": "What the way is called from the new place."}, "direction": {"type": "string"}, "back_name": {"type": "string", "description": "What it's called from the other place."}, "back_direction": {"type": "string"}, "travel_secs": {"type": "integer"}}, "required": ["location", "name", "back_name"]}},
                "new_stubs": {"type": "array", "description": "New unexplored ways onward from here, one to three, pointing where the area could grow.", "items": {"type": "object", "properties": {"name": {"type": "string"}, "direction": {"type": "string"}, "hint": {"type": "string", "description": "What lies that way, as a traveller would guess it."}, "travel_secs": {"type": "integer"}}, "required": ["name", "hint"]}}
            },
            "required": ["name", "gist", "back_name"]
        }),
    }
}

fn detail_tool() -> ToolDef {
    ToolDef {
        name: "describe_place".into(),
        description: "Describe the planned place and what's in it.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "description": {"type": "string", "description": "What anyone there sees: layout, fixed scenery, notable features, and which way each way out lies. Two to five sentences."},
                "spots": {"type": "array", "items": {"type": "string"}, "description": "For a room where it matters where people stand, two to five named spots within it, as phrases: \"at the bar\", \"by the hearth\", \"behind the curtain\". Leave out for small or open places."},
                "outdoors": {"type": "boolean", "description": "True if it is under the open sky: lit by day, dark at night, with weather."},
                "light": {"type": "string", "enum": ["bright", "dim", "dark"], "description": "Only for a place lit the same at every hour: \"dark\" for a windowless cellar or cave, \"dim\" for a candlelit crypt. Leave out otherwise."},
                "items": {"type": "array", "description": "Things worth handling or searching, zero to four.", "items": {"type": "object", "properties": {"name": {"type": "string", "description": "Reads naturally in a sentence: \"a rusted lantern\"."}, "description": {"type": "string"}, "hidden": {"type": "boolean"}, "fixed": {"type": "boolean"}, "container": {"type": "boolean"}}, "required": ["name", "description"]}},
                "people": {"type": "array", "description": "People who belong here, zero to two. Only where someone plausibly would be.", "items": {"type": "object", "properties": {"name": {"type": "string"}, "looks": {"type": "string", "description": "A short look for strangers: \"a stooped miller dusted with flour\"."}, "description": {"type": "string"}, "sheet": {"type": "string", "description": "Who they are and what they can do."}, "goals": {"type": "string", "description": "What they want, in the second person."}}, "required": ["name", "description", "sheet", "goals"]}},
                "facts": {"type": "array", "items": {"type": "string"}, "description": "Lasting facts this establishes about the place and area (names, histories, who owns what)."}
            },
            "required": ["description"]
        }),
    }
}

/// A fresh id from a name, unique in `state` and among `taken`.
pub fn fresh_id(state: &WorldState, taken: &[EntityId], name: &str) -> EntityId {
    let lower = name.trim().to_lowercase();
    let base = ["a ", "an ", "the "]
        .iter()
        .find_map(|a| lower.strip_prefix(a))
        .unwrap_or(&lower);
    let mut slug: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug.trim_matches('_');
    let slug: String = if slug.is_empty() {
        "place".into()
    } else {
        slug.chars().take(40).collect()
    };
    let mut id = EntityId::from(slug.as_str());
    let mut n = 2;
    while state.get(&id).is_some() || taken.contains(&id) {
        id = EntityId::from(format!("{slug}_{n}").as_str());
        n += 1;
    }
    id
}

fn round(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Locations within reach of where `stub` leads, nearest first: what a new place
/// there should fit with, and whose lore matters.
pub fn nearby(state: &WorldState, stub: &Entity) -> Vec<EntityId> {
    let origin = stub.container.as_ref().and_then(|c| state.get(c));
    let from = origin.and_then(geo::position);
    let Some(at) = geo::implied_position(state, stub).or(from) else {
        return origin.map(|o| vec![o.id.clone()]).unwrap_or_default();
    };
    let reach = (geo::dist(at, from.unwrap_or(at)) * 4.0).clamp(300.0, 5000.0);
    let mut near: Vec<(EntityId, f64)> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .filter_map(|l| geo::position(l).map(|p| (l.id.clone(), geo::dist(at, p))))
        .filter(|(_, d)| *d <= reach)
        .collect();
    near.sort_by(|a, b| a.1.total_cmp(&b.1));
    near.truncate(15);
    near.into_iter().map(|(id, _)| id).collect()
}

/// The queries behind a new place: what the worldbuilder reads.
pub fn context(state: &WorldState, stub: &Entity, lore: &[String]) -> String {
    let origin = stub.container.as_ref().and_then(|c| state.get(c));
    let hint = match &stub.target {
        Some(ExitTarget::Stub { hint }) => hint.as_str(),
        _ => "",
    };
    let at = geo::implied_position(state, stub)
        .or_else(|| origin.and_then(geo::position))
        .unwrap_or((0.0, 0.0));
    let mut out = String::new();
    if let Some(o) = origin {
        out.push_str(&format!(
            "The traveller leaves {} [{}] by {} [{}]{}, which leads to an unexplored place: \"{hint}\". \
             The new place is around x={:.0}, y={:.0} (metres east and north).\n\n",
            o.name,
            o.id,
            stub.name,
            stub.id,
            stub.prop_str("direction")
                .map(|d| format!(" ({d})"))
                .unwrap_or_default(),
            at.0,
            at.1
        ));
        let chain = geo::regions(state, o);
        if !chain.is_empty() {
            out.push_str("Regions, outermost first:\n");
            for r in chain.iter().rev() {
                out.push_str(&format!(
                    "- {} [{}]: {}\n",
                    r.name,
                    r.id,
                    r.prop_str("summary").unwrap_or("").trim()
                ));
            }
            out.push('\n');
        }
    }
    let regions: Vec<&Entity> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Region)
        .collect();
    if !regions.is_empty() {
        out.push_str("All regions: ");
        out.push_str(
            &regions
                .iter()
                .map(|r| format!("{} [{}]", r.name, r.id))
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push_str("\n\n");
    }
    let reach =
        (geo::dist(at, origin.and_then(geo::position).unwrap_or(at)) * 4.0).clamp(300.0, 5000.0);
    let mut near: Vec<(&Entity, (f64, f64), f64)> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .filter_map(|l| geo::position(l).map(|p| (l, p, geo::dist(at, p))))
        .filter(|(_, _, d)| *d <= reach)
        .collect();
    near.sort_by(|a, b| a.2.total_cmp(&b.2));
    near.truncate(15);
    if !near.is_empty() {
        out.push_str("Places nearby, nearest first:\n");
        for (l, p, d) in &near {
            let desc = description(l);
            let short: String = desc.chars().take(240).collect();
            let exits: Vec<String> = state
                .contents(&l.id)
                .filter(|e| e.kind == EntityKind::Exit)
                .map(|x| {
                    let to = match &x.target {
                        Some(ExitTarget::Location { id }) => {
                            state.get(id).map(|t| t.name.clone()).unwrap_or_default()
                        }
                        Some(ExitTarget::Stub { hint }) => format!("unexplored: {hint}"),
                        None => String::new(),
                    };
                    format!(
                        "{}{} -> {to}",
                        x.name,
                        x.prop_str("direction")
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default()
                    )
                })
                .collect();
            out.push_str(&format!(
                "- {} [{}], {:.0} m {} of the new place{}: {short}\n  Ways out: {}\n",
                l.name,
                l.id,
                d,
                geo::compass(at, *p),
                l.prop_str("region")
                    .map(|r| format!(", region {r}"))
                    .unwrap_or_default(),
                if exits.is_empty() {
                    "none".into()
                } else {
                    exits.join("; ")
                }
            ));
        }
        out.push('\n');
    }
    let others: Vec<String> = geo::stubs(state)
        .into_iter()
        .filter(|s| s.id != stub.id)
        .filter_map(|s| {
            let p = geo::implied_position(state, s)?;
            let d = geo::dist(at, p);
            (d <= reach).then(|| {
                let hint = match &s.target {
                    Some(ExitTarget::Stub { hint }) => hint.clone(),
                    _ => String::new(),
                };
                format!(
                    "- [{}] {} from {}: \"{hint}\", its far end {:.0} m {} of the new place",
                    s.id,
                    s.name,
                    s.container
                        .as_ref()
                        .and_then(|c| state.get(c))
                        .map(|c| c.name.clone())
                        .unwrap_or_default(),
                    d,
                    geo::compass(at, p)
                )
            })
        })
        .collect();
    if !others.is_empty() {
        out.push_str("Other unexplored ways nearby (list any that clearly lead to this same place in same_as_stubs):\n");
        out.push_str(&others.join("\n"));
        out.push_str("\n\n");
    }
    if !lore.is_empty() {
        out.push_str("Established facts about the area:\n");
        for f in lore {
            out.push_str(&format!("- {f}\n"));
        }
        out.push('\n');
    }
    out
}

impl Worldbuilder {
    pub fn new(gateway: Arc<Gateway>, rules: String, tone: String, ctx: CallContext) -> Self {
        Self {
            gateway,
            ctx,
            rules,
            tone,
        }
    }

    fn system(&self) -> String {
        format!(
            "You are the worldbuilder of a shared story world that grows as its characters explore it. \
             Someone has just set off along a way nobody has explored, and you make the place it leads to.\n\n\
             World rules:\n{}\n\nTone:\n{}\n\n\
             Make places that fit their surroundings and the regions they are in, stay consistent with every \
             established fact, and give the story somewhere to go: a detail worth investigating, someone with \
             their own wants, a way onward. Ordinary places are fine; not everything is a dungeon. \
             Keep the map coherent: distances and directions should agree with the coordinates given, and a \
             place reached from several sides should be one place, not several.",
            if self.rules.trim().is_empty() {
                "(none given)"
            } else {
                self.rules.trim()
            },
            if self.tone.trim().is_empty() {
                "(none given)"
            } else {
                self.tone.trim()
            },
        )
    }

    /// Fold facts established since a region's summary was written into a new
    /// summary. None when the answer couldn't be used.
    pub async fn fold_region(
        &self,
        region: &Entity,
        facts: &[String],
    ) -> Result<Option<(String, LlmCallId)>, LlmError> {
        let role = FOLD_ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("summarize".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let summary = region.prop_str("summary").unwrap_or("").trim();
        let ask = format!(
            "The region {} [{}] is summarized as:\n{}\n\nFacts established since:\n{}\n\n\
             Rewrite the summary so it stays true to everything above and covers what matters for \
             making more places here: geography, settlements, people and factions, dangers, history, \
             notable places. Keep it under 250 words. Call update_summary once.",
            region.name,
            region.id,
            if summary.is_empty() {
                "(none yet)"
            } else {
                summary
            },
            facts
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let req = CompletionRequest::new()
            .system_cached(self.system())
            .user(ask)
            .tool(ToolDef {
                name: "update_summary".into(),
                description: "Replace the region's summary.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"summary": {"type": "string"}},
                    "required": ["summary"]
                }),
            })
            .max_tokens(1500);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = LlmCallId(out.id);
        let text = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "update_summary")
            .and_then(|(_, _, i)| i.get("summary").and_then(Value::as_str).map(str::to_owned));
        Ok(text
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .map(|t| (t, call)))
    }

    /// Choose where a newly built character enters the world (design §11.3),
    /// consistent with what they picked: one of `places` (id, name, what it
    /// is), how they come to be there, and a line for their sheet about their
    /// starting situation (a cover identity, ties, what they know).
    pub async fn place(
        &self,
        who: &Entity,
        places: &[(EntityId, String, String)],
    ) -> Result<(Option<Placement>, LlmCallId), LlmError> {
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let ask = format!(
            "A new character is entering the world.\n\n{} [{}]\nLooks: {}\nSheet:\n{}\n\nWhat they want:\n{}\n\n\
             Places they could start:\n{}\n\nChoose where they enter, consistent with who they are and what they \
             picked: somewhere they have a reason to be, with room for their goals to make trouble. Say how they \
             come to be there (a sentence others nearby could see), and give them a starting situation for their \
             sheet: a cover identity if they need one, ties to people or factions, what they know on arrival. \
             Call insert_character once.",
            who.name,
            who.id,
            description(who),
            who.prop_str("sheet").unwrap_or("").trim(),
            who.prop_str("goals").unwrap_or("").trim(),
            places
                .iter()
                .map(|(id, name, what)| {
                    let what: String = what.chars().take(200).collect();
                    format!("- {name} [{id}]: {}", what.trim())
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
        let req = CompletionRequest::new()
            .system_cached(self.system())
            .user(ask)
            .tool(ToolDef {
                name: "insert_character".into(),
                description: "Put the character into the world.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "location": {"type": "string", "description": "A place id from the list."},
                        "arrival": {"type": "string", "description": "How they come to be there, as others nearby would see it."},
                        "situation": {"type": "string", "description": "Their starting situation, for their sheet."}
                    },
                    "required": ["location", "arrival"]
                }),
            })
            .max_tokens(1500);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = LlmCallId(out.id);
        let placed = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "insert_character")
            .and_then(|(_, _, i)| {
                let i = crate::resolver::unstring(i.clone());
                let text = |k: &str| {
                    i.get(k)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned()
                };
                let location = EntityId::from(text("location").as_str());
                places
                    .iter()
                    .any(|(id, _, _)| id == &location)
                    .then(|| Placement {
                        location,
                        arrival: text("arrival"),
                        situation: text("situation"),
                    })
            });
        Ok((placed, call))
    }

    /// What the worldbuilder should know when building beyond `stub`: the
    /// latest facts about places nearby and the regions around them, plus the
    /// facts from anywhere in the world most related to the hint, the regions
    /// and the names of places nearby (by embedding when an `embedding` role is
    /// configured, otherwise by shared words).
    pub async fn lore_for(
        &self,
        cache: &dyn crate::memory::EmbeddingCache,
        state: &WorldState,
        stub: &Entity,
        facts: &[LoreFact],
    ) -> Result<Vec<String>, crate::SimError> {
        let near = nearby(state, stub);
        let origin = stub.container.as_ref().and_then(|c| state.get(c));
        let regions: Vec<&Entity> = origin.map(|o| geo::regions(state, o)).unwrap_or_default();
        let region_ids: Vec<&EntityId> = regions.iter().map(|r| &r.id).collect();
        let (local, far): (Vec<&LoreFact>, Vec<&LoreFact>) = facts.iter().partition(|f| {
            f.location.as_ref().is_some_and(|l| near.contains(l))
                || f.region.as_ref().is_some_and(|r| region_ids.contains(&r))
        });
        let local = &local[local.len().saturating_sub(LOCAL_LORE)..];
        let mut query = vec![stub.name.clone()];
        if let Some(ExitTarget::Stub { hint }) = &stub.target {
            query.push(hint.clone());
        }
        query.extend(regions.iter().map(|r| r.name.clone()));
        query.extend(
            near.iter()
                .filter_map(|id| state.get(id))
                .map(|l| l.name.clone()),
        );
        let far_texts: Vec<String> = far.iter().map(|f| f.text.clone()).collect();
        let profile = self.gateway.profile_for_role("embedding");
        let hits = crate::memory::rank(
            &self.gateway,
            profile,
            cache,
            &query.join("; "),
            &far_texts,
            RELATED_LORE,
        )
        .await?;
        let mut out: Vec<String> = hits.into_iter().map(|i| far_texts[i].clone()).collect();
        for f in local {
            if !out.contains(&f.text) {
                out.push(f.text.clone());
            }
        }
        Ok(out)
    }

    /// Make the place `stub` leads to. Each pass is retried with its problem
    /// until the result fits the world, up to three times.
    pub async fn build(
        &self,
        state: &WorldState,
        stub: &EntityId,
        lore: &[String],
    ) -> Result<Result<Built, String>, LlmError> {
        let Some(exit) = state.get(stub) else {
            return Ok(Err(format!("no exit {stub}")));
        };
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let bundle = context(state, exit, lore);
        let mut calls = Vec::new();

        let mut req = CompletionRequest::new()
            .system_cached(self.system())
            .user(format!("{bundle}Plan the new place. Call plan_place once."))
            .tool(plan_tool())
            .max_tokens(2000);
        let mut plan = None;
        let mut problem = String::new();
        for _ in 0..3 {
            let out = self.gateway.complete(&ctx, &req).await?;
            calls.push(LlmCallId(out.id));
            match parse::<Plan>(&out.response, "plan_place")
                .and_then(|p| check_plan(state, exit, &p).map(|_| p))
            {
                Ok(p) => {
                    plan = Some((p, out.response.clone()));
                    break;
                }
                Err(e) => {
                    problem = e;
                    retry(&mut req, &out.response, &problem, "plan_place");
                }
            }
        }
        let Some((plan, plan_reply)) = plan else {
            return Ok(Err(format!("no usable plan: {problem}")));
        };

        // The detail pass is a fresh conversation that is handed the plan, not a
        // continuation of the plan pass: replaying the plan reply would send its
        // thinking blocks back with a different tool list (or after retries the
        // plan pass never saw), which the Anthropic API rejects.
        let plan_json = plan_reply
            .tool_uses()
            .find(|(_, n, _)| *n == "plan_place")
            .map(|(_, _, input)| input.to_string())
            .unwrap_or_else(|| plan_reply.text());
        let ask = format!(
            "{bundle}The new place has been planned:\n{plan_json}\n\n\
             Now describe {}: what's there, what's in it, who is there if anyone. Its ways out are: {}. \
             Call describe_place once.",
            plan.name,
            ways_out(state, exit, &plan).join("; ")
        );
        let mut req = CompletionRequest::new()
            .system_cached(self.system())
            .user(ask)
            .tool(detail_tool())
            .max_tokens(4000);
        for _ in 0..3 {
            let out = self.gateway.complete(&ctx, &req).await?;
            calls.push(LlmCallId(out.id));
            let built = parse::<Detail>(&out.response, "describe_place")
                .and_then(|d| assemble(state, exit, &plan, &d));
            match built {
                Ok(mut b) => {
                    b.calls = calls;
                    return Ok(Ok(b));
                }
                Err(e) => {
                    problem = e;
                    retry(&mut req, &out.response, &problem, "describe_place");
                }
            }
        }
        Ok(Err(format!("no usable description: {problem}")))
    }

    /// Rewrite the description of a place, thing or person after the referee
    /// ruled that it changed: from its old description, what changed and the
    /// recent events that changed it. For someone with a short `looks`, a new
    /// one too.
    pub async fn revise(
        &self,
        state: &WorldState,
        id: &EntityId,
        change: &str,
        recent: &[String],
    ) -> Result<Result<Revised, String>, LlmError> {
        let Some(e) = state.get(id) else {
            return Ok(Err(format!("nothing called {id}")));
        };
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let what = match e.kind {
            EntityKind::Location => "place",
            EntityKind::Character => "person",
            _ => "thing",
        };
        let mut bundle = format!(
            "The {what}: {} [{}]\nIts description until now:\n{}\n",
            e.name,
            e.id,
            description(e)
        );
        if e.kind == EntityKind::Character
            && let Some(l) = e.prop_str("looks")
        {
            bundle.push_str(&format!("How they look at a glance until now: {l}\n"));
        }
        if e.kind == EntityKind::Location {
            let here: Vec<String> = state
                .contents(id)
                .filter(|c| c.kind != EntityKind::Character)
                .map(|c| c.name.clone())
                .collect();
            if !here.is_empty() {
                bundle.push_str(&format!(
                    "Things listed separately there (don't describe them): {}\n",
                    here.join(", ")
                ));
            }
            let spots = crate::positions::listed(state, id);
            bundle.push_str(&format!(
                "Its named spots until now: {}\n",
                if spots.is_empty() {
                    "none".to_owned()
                } else {
                    spots.join("; ")
                }
            ));
        }
        if !recent.is_empty() {
            bundle.push_str(&format!(
                "\nWhat happened recently, oldest first:\n{}\n",
                recent.join("\n")
            ));
        }
        bundle.push_str(&format!("\nWhat the referee ruled changed: {change}\n"));
        let looks = if e.kind == EntityKind::Character {
            json!({"type": "string", "description": "How they look at a glance now, a short phrase with an article such as \"a soot-streaked woman with a bandaged arm\". Never their name."})
        } else {
            json!({"type": "string", "description": "Leave out."})
        };
        let spots = if e.kind == EntityKind::Location {
            json!({"type": "array", "items": {"type": "string"}, "description": "Only if the change reshaped the place: its named spots now, each like \"by the stove\" or \"at the control arch\", keeping those that still exist. Leave out if they still fit."})
        } else {
            json!({"type": "array", "items": {"type": "string"}, "description": "Leave out."})
        };
        let mut req = CompletionRequest::new()
            .system_cached(format!(
                "You keep the descriptions of a shared story world true to what has happened in it.\n\n\
                 World rules:\n{}\n\nTone:\n{}\n\n\
                 Rewrite a description so it shows the world as it is now: keep everything that still holds, \
                 change what the events changed, and keep the length and style of the old one. Describe the \
                 lasting state, not the events themselves: \"a scorched hole gapes in the east wall\", not \
                 \"someone blasted a hole\". Never name who did it unless it would be plain to anyone looking.",
                self.rules.trim(),
                self.tone.trim()
            ))
            .user(format!("{bundle}\nCall redescribe once."))
            .tool(ToolDef {
                name: "redescribe".into(),
                description: "The new description.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "description": {"type": "string", "description": "What anyone there now sees."},
                        "looks": looks,
                        "name": {"type": "string", "description": format!("Only if the change gave the {what} a new name: the name. Otherwise leave out.")},
                        "spots": spots
                    },
                    "required": ["description"]
                }),
            })
            .max_tokens(1500);
        let mut problem = String::new();
        for _ in 0..3 {
            let out = self.gateway.complete(&ctx, &req).await?;
            match parse::<Revised>(&out.response, "redescribe") {
                Ok(mut r) if !r.description.trim().is_empty() => {
                    r.description = r.description.trim().to_owned();
                    r.looks = r
                        .looks
                        .map(|l| l.trim().to_owned())
                        .filter(|l| !l.is_empty() && e.kind == EntityKind::Character);
                    r.name = r
                        .name
                        .map(|n| n.trim().to_owned())
                        .filter(|n| !n.is_empty() && *n != e.name);
                    r.spots = r
                        .spots
                        .map(|s| {
                            s.into_iter()
                                .map(|x| x.trim().to_owned())
                                .filter(|x| !x.is_empty())
                                .collect::<Vec<_>>()
                        })
                        .filter(|s| !s.is_empty() && e.kind == EntityKind::Location);
                    r.call = Some(LlmCallId(out.id));
                    return Ok(Ok(r));
                }
                Ok(_) => problem = "the description is empty".into(),
                Err(e) => problem = e,
            }
            retry(&mut req, &out.response, &problem, "redescribe");
        }
        Ok(Err(format!("no usable description: {problem}")))
    }
}

/// A rewritten description.
#[derive(Clone, Debug, Deserialize)]
pub struct Revised {
    pub description: String,
    #[serde(default)]
    pub looks: Option<String>,
    /// A new name, if the change renamed it.
    #[serde(default)]
    pub name: Option<String>,
    /// For a place: its named spots now, if they changed.
    #[serde(default)]
    pub spots: Option<Vec<String>>,
    #[serde(skip)]
    pub call: Option<LlmCallId>,
}

fn parse<T: for<'de> Deserialize<'de>>(
    resp: &tn_llm::CompletionResponse,
    tool: &str,
) -> Result<T, String> {
    if let Some((_, _, input)) = resp.tool_uses().find(|(_, n, _)| *n == tool) {
        return serde_json::from_value(crate::resolver::unstring(input.clone()))
            .map_err(|e| format!("{tool} input: {e}"));
    }
    let text = resp.text();
    let start = text.find('{').ok_or(format!("no {tool} call"))?;
    let end = text.rfind('}').ok_or(format!("no {tool} call"))?;
    serde_json::from_str(&text[start..=end]).map_err(|e| format!("{tool} JSON: {e}"))
}

fn retry(
    req: &mut CompletionRequest,
    resp: &tn_llm::CompletionResponse,
    problem: &str,
    tool: &str,
) {
    req.messages.push(Message::assistant(resp.content.clone()));
    let note = format!("That doesn't fit the world: {problem}. Call {tool} again, corrected.");
    req.messages.push(
        match resp.tool_uses().next().map(|(id, _, _)| id.to_owned()) {
            Some(id) => Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: id,
                content: note,
                is_error: true,
            }]),
            None => Message::user(note),
        },
    );
}

fn check_plan(state: &WorldState, exit: &Entity, plan: &Plan) -> Result<(), String> {
    if plan.name.trim().is_empty() {
        return Err("the place needs a name".into());
    }
    if let Some(r) = &plan.region
        && !r.trim().is_empty()
        && state
            .get(&r.as_str().into())
            .is_none_or(|e| e.kind != EntityKind::Region)
    {
        return Err(format!("there is no region {r}"));
    }
    for s in &plan.same_as_stubs {
        let ok = state.get(&s.as_str().into()).is_some_and(|e| {
            e.kind == EntityKind::Exit && matches!(e.target, Some(ExitTarget::Stub { .. }))
        });
        if !ok || s.as_str() == exit.id.as_str() {
            return Err(format!("{s} is not another unexplored exit"));
        }
    }
    for c in &plan.connect_to {
        if state
            .get(&c.location.as_str().into())
            .is_none_or(|e| e.kind != EntityKind::Location)
        {
            return Err(format!("there is no location {} to connect to", c.location));
        }
    }
    for s in &plan.new_stubs {
        if s.hint.trim().is_empty() || s.name.trim().is_empty() {
            return Err("each new unexplored way needs a name and a hint".into());
        }
    }
    Ok(())
}

/// The ways out of the planned place, for the description pass.
fn ways_out(state: &WorldState, exit: &Entity, plan: &Plan) -> Vec<String> {
    let origin = exit
        .container
        .as_ref()
        .and_then(|c| state.get(c))
        .map(|o| o.name.clone())
        .unwrap_or_default();
    let dir = |d: &Option<String>| d.as_ref().map(|d| format!(" ({d})")).unwrap_or_default();
    let mut out = vec![format!(
        "{}{} back to {origin}",
        plan.back_name.as_deref().unwrap_or("the way back"),
        dir(&plan.back_direction)
    )];
    for s in &plan.same_as_stubs {
        if let Some(o) = state
            .get(&s.as_str().into())
            .and_then(|e| e.container.as_ref())
            .and_then(|c| state.get(c))
        {
            out.push(format!("a way to {}", o.name));
        }
    }
    for c in &plan.connect_to {
        out.push(format!(
            "{}{} to {}",
            c.name,
            dir(&c.direction),
            state
                .get(&c.location.as_str().into())
                .map(|l| l.name.clone())
                .unwrap_or_default()
        ));
    }
    for s in &plan.new_stubs {
        out.push(format!(
            "{}{} (unexplored: {})",
            s.name,
            dir(&s.direction),
            s.hint
        ));
    }
    out
}

pub(crate) fn opposite(direction: Option<&str>) -> Option<String> {
    let d = direction?.trim().to_lowercase();
    Some(
        match d.as_str() {
            "north" | "n" => "south",
            "south" | "s" => "north",
            "east" | "e" => "west",
            "west" | "w" => "east",
            "northeast" | "ne" => "southwest",
            "southwest" | "sw" => "northeast",
            "northwest" | "nw" => "southeast",
            "southeast" | "se" => "northwest",
            "up" => "down",
            "down" => "up",
            _ => return None,
        }
        .to_owned(),
    )
}

/// Turn a plan and its detail into ops, and check they apply.
fn assemble(
    state: &WorldState,
    exit: &Entity,
    plan: &Plan,
    detail: &Detail,
) -> Result<Built, String> {
    if detail.description.trim().is_empty() {
        return Err("the place needs a description".into());
    }
    let origin = exit
        .container
        .clone()
        .ok_or("the exit is not in any place")?;
    let secs = |e: &Entity| {
        e.props
            .get("travel_secs")
            .and_then(Value::as_i64)
            .unwrap_or(10)
    };
    let mut taken: Vec<EntityId> = Vec::new();
    let fresh = |name: &str, taken: &mut Vec<EntityId>| {
        let id = fresh_id(state, taken, name);
        taken.push(id.clone());
        id
    };
    let loc = fresh(&plan.name, &mut taken);
    let mut ops = Vec::new();

    // Where it is: the far end of the way in, averaged with any other way that
    // leads here too.
    let mut points: Vec<(f64, f64)> = geo::implied_position(state, exit).into_iter().collect();
    for s in &plan.same_as_stubs {
        if let Some(p) = state
            .get(&s.as_str().into())
            .and_then(|e| geo::implied_position(state, e))
        {
            points.push(p);
        }
    }
    let at = if points.is_empty() {
        None
    } else {
        let n = points.len() as f64;
        Some((
            points.iter().map(|p| p.0).sum::<f64>() / n,
            points.iter().map(|p| p.1).sum::<f64>() / n,
        ))
    };

    let mut region = plan.region.clone().filter(|r| !r.trim().is_empty());
    if let Some(nr) = &plan.new_region {
        let rid = fresh(&nr.name, &mut taken);
        let parent = nr
            .parent
            .as_deref()
            .map(EntityId::from)
            .filter(|p| state.get(p).is_some_and(|e| e.kind == EntityKind::Region));
        let mut props = Props::new();
        props.insert("summary".into(), json!(nr.summary));
        props.insert("generated".into(), json!(true));
        ops.push(StateOp::Create {
            id: rid.clone(),
            kind: EntityKind::Region,
            name: nr.name.clone(),
            container: parent,
            props,
        });
        region = Some(rid.0);
    }
    if region.is_none() {
        region = state
            .get(&origin)
            .and_then(|o| o.prop_str("region"))
            .map(str::to_owned);
    }

    let mut props = Props::new();
    props.insert("description".into(), json!(detail.description.trim()));
    if detail.outdoors {
        props.insert("outdoors".into(), json!(true));
    }
    if let Some(l) = detail
        .light
        .as_deref()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| ["bright", "dim", "dark"].contains(&l.as_str()))
    {
        props.insert("light".into(), json!(l));
    }
    let spots: Vec<&str> = detail
        .spots
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !spots.is_empty() {
        props.insert("spots".into(), json!(spots));
    }
    props.insert("gist".into(), json!(plan.gist.trim()));
    props.insert("generated".into(), json!(true));
    if let Some((x, y)) = at {
        props.insert("x".into(), json!(round(x)));
        props.insert("y".into(), json!(round(y)));
    }
    if let Some(r) = &region {
        props.insert("region".into(), json!(r));
    }
    ops.push(StateOp::Create {
        id: loc.clone(),
        kind: EntityKind::Location,
        name: plan.name.trim().to_owned(),
        container: None,
        props,
    });

    let link = |ops: &mut Vec<StateOp>,
                id: EntityId,
                from: &EntityId,
                to: ExitTarget,
                name: &str,
                direction: Option<String>,
                travel: i64,
                hint: Option<&str>| {
        let mut props = Props::new();
        props.insert("travel_secs".into(), json!(travel.clamp(5, 6 * 3600)));
        if let Some(d) = direction.filter(|d| !d.trim().is_empty()) {
            props.insert("direction".into(), json!(d));
        }
        if let Some(h) = hint {
            props.insert("description".into(), json!(h));
        }
        ops.push(StateOp::Create {
            id: id.clone(),
            kind: EntityKind::Exit,
            name: name.trim().to_owned(),
            container: None,
            props,
        });
        ops.push(StateOp::Link {
            exit: id,
            from: from.clone(),
            to,
        });
    };

    // The way in now leads here, and there is a way back.
    ops.push(StateOp::Link {
        exit: exit.id.clone(),
        from: origin.clone(),
        to: ExitTarget::Location { id: loc.clone() },
    });
    let origin_name = state
        .get(&origin)
        .map(|o| o.name.clone())
        .unwrap_or_default();
    let back = fresh(&format!("{}_back", exit.id), &mut taken);
    link(
        &mut ops,
        back,
        &loc,
        ExitTarget::Location { id: origin.clone() },
        plan.back_name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&format!("the way back to {origin_name}")),
        plan.back_direction
            .clone()
            .or_else(|| opposite(exit.prop_str("direction"))),
        secs(exit),
        None,
    );
    // Other ways that turn out to lead here.
    for s in &plan.same_as_stubs {
        let Some(other) = state.get(&s.as_str().into()) else {
            continue;
        };
        let Some(from) = other.container.clone() else {
            continue;
        };
        ops.push(StateOp::Link {
            exit: other.id.clone(),
            from: from.clone(),
            to: ExitTarget::Location { id: loc.clone() },
        });
        let from_name = state.get(&from).map(|f| f.name.clone()).unwrap_or_default();
        let back = fresh(&format!("{}_back", other.id), &mut taken);
        link(
            &mut ops,
            back,
            &loc,
            ExitTarget::Location { id: from },
            &format!("the way to {from_name}"),
            opposite(other.prop_str("direction")),
            secs(other),
            None,
        );
    }
    // Links to nearby places.
    for c in &plan.connect_to {
        let to = EntityId::from(c.location.as_str());
        let travel =
            c.travel_secs
                .unwrap_or_else(|| match (at, state.get(&to).and_then(geo::position)) {
                    (Some(a), Some(b)) => (geo::dist(a, b) / geo::WALK_M_PER_S).round() as i64,
                    _ => 60,
                });
        let there = fresh(&format!("{loc}_to_{to}"), &mut taken);
        link(
            &mut ops,
            there,
            &loc,
            ExitTarget::Location { id: to.clone() },
            &c.name,
            c.direction.clone(),
            travel,
            None,
        );
        let back = fresh(&format!("{to}_to_{loc}"), &mut taken);
        link(
            &mut ops,
            back,
            &to,
            ExitTarget::Location { id: loc.clone() },
            &c.back_name,
            c.back_direction
                .clone()
                .or_else(|| opposite(c.direction.as_deref())),
            travel,
            None,
        );
    }
    // New unexplored ways onward.
    for s in &plan.new_stubs {
        let id = fresh(&format!("{loc}_{}", s.name), &mut taken);
        link(
            &mut ops,
            id,
            &loc,
            ExitTarget::Stub {
                hint: s.hint.trim().to_owned(),
            },
            &s.name,
            s.direction.clone(),
            s.travel_secs.unwrap_or(120),
            None,
        );
    }
    // Things and people.
    for i in &detail.items {
        if i.name.trim().is_empty() {
            continue;
        }
        let id = fresh(&i.name, &mut taken);
        let mut props = Props::new();
        props.insert("description".into(), json!(i.description.trim()));
        for (k, on) in [
            ("hidden", i.hidden),
            ("fixed", i.fixed),
            ("container", i.container),
        ] {
            if on {
                props.insert(k.into(), json!(true));
            }
        }
        ops.push(StateOp::Create {
            id,
            kind: EntityKind::Item,
            name: i.name.trim().to_owned(),
            container: Some(loc.clone()),
            props,
        });
    }
    let mut people = Vec::new();
    for p in &detail.people {
        if p.name.trim().is_empty() {
            continue;
        }
        let id = fresh(&p.name, &mut taken);
        let mut props = Props::new();
        props.insert("description".into(), json!(p.description.trim()));
        props.insert("sheet".into(), json!(p.sheet.trim()));
        props.insert("goals".into(), json!(p.goals.trim()));
        props.insert("mind".into(), json!("npc"));
        props.insert("generated".into(), json!(true));
        if let Some(l) = p.looks.as_deref().filter(|l| !l.trim().is_empty()) {
            props.insert("looks".into(), json!(l.trim()));
        }
        ops.push(StateOp::Create {
            id: id.clone(),
            kind: EntityKind::Character,
            name: p.name.trim().to_owned(),
            container: Some(loc.clone()),
            props,
        });
        people.push(id);
    }
    let mut trial = state.clone();
    trial
        .apply_all(&ops)
        .map_err(|(i, e)| format!("change {i}: {e}"))?;
    Ok(Built {
        location: loc,
        ops,
        people,
        facts: detail
            .facts
            .iter()
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
            .collect(),
        calls: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORLD: &str = r#"
[world]
name = "Vale"

[[region]]
id = "vale"
name = "The Vale"
summary = "A green farming valley ringed by hills."

[[location]]
id = "green"
name = "Village Green"
region = "vale"
description = "A village green."

[[location]]
id = "mill"
name = "The Mill"
region = "vale"
description = "A creaking watermill."

[[exit]]
id = "lane"
from = "green"
to = "mill"
name = "the mill lane"
direction = "east"
travel_secs = 100
back = "the lane to the green"
back_direction = "west"

[[exit]]
id = "north_track"
from = "green"
name = "a muddy track"
direction = "north"
hint = "a muddy track toward the hills"
travel_secs = 300

[[exit]]
id = "mill_path"
from = "mill"
name = "a path along the stream"
direction = "northwest"
hint = "a path following the stream up toward the hills"
travel_secs = 300
"#;

    fn state() -> WorldState {
        let wf = tn_world::WorldFile::parse(WORLD).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    #[test]
    fn context_lists_regions_neighbours_and_other_stubs() {
        let s = state();
        let c = context(
            &s,
            s.get(&"north_track".into()).unwrap(),
            &["The hills are haunted.".into()],
        );
        assert!(c.contains("The Vale [vale]: A green farming valley"), "{c}");
        assert!(c.contains("Village Green [green]"), "{c}");
        assert!(c.contains("The Mill [mill]"), "{c}");
        assert!(c.contains("[mill_path] a path along the stream"), "{c}");
        assert!(c.contains("The hills are haunted."), "{c}");
        assert!(c.contains("x=0, y=420"), "{c}");
    }

    #[test]
    fn assembling_merges_stubs_links_and_opens_new_ways() {
        let s = state();
        let plan: Plan = serde_json::from_value(json!({
            "name": "Hill Farm",
            "gist": "A lonely farm where the track and the stream path meet.",
            "region": "vale",
            "back_name": "the track down to the green",
            "same_as_stubs": ["mill_path"],
            "connect_to": [],
            "new_stubs": [{"name": "a sheep path", "direction": "north", "hint": "a sheep path up onto the moor"}]
        }))
        .unwrap();
        check_plan(&s, s.get(&"north_track".into()).unwrap(), &plan).unwrap();
        let detail: Detail = serde_json::from_value(json!({
            "description": "A stone farmhouse.",
            "items": [{"name": "a milk churn", "description": "Dented."}],
            "people": [{"name": "Old Wenna", "description": "A farmer.", "sheet": "Tough.", "goals": "You want rain."}],
            "facts": ["Wenna has farmed here forty years."]
        }))
        .unwrap();
        let b = assemble(&s, s.get(&"north_track".into()).unwrap(), &plan, &detail).unwrap();
        let mut after = s.clone();
        after.apply_all(&b.ops).unwrap();
        assert_eq!(b.location, EntityId::from("hill_farm"));
        let farm = after.get(&b.location).unwrap();
        assert_eq!(farm.prop_str("region"), Some("vale"));
        // Between the two stubs' far ends.
        let (x, y) = geo::position(farm).unwrap();
        assert!(x < 0.0 && y > 300.0, "{x},{y}");
        for stub in ["north_track", "mill_path"] {
            assert_eq!(
                after.get(&stub.into()).unwrap().target,
                Some(ExitTarget::Location {
                    id: b.location.clone()
                })
            );
        }
        let exits: Vec<&Entity> = after
            .contents(&b.location)
            .filter(|e| e.kind == EntityKind::Exit)
            .collect();
        assert_eq!(exits.len(), 3, "back, back to the mill, and the sheep path");
        assert!(
            exits.iter().any(|e| e.name == "the track down to the green"
                && e.prop_str("direction") == Some("south"))
        );
        assert_eq!(geo::stubs(&after).len(), 1);
        assert_eq!(b.people, vec![EntityId::from("old_wenna")]);
        assert_eq!(
            after.get(&"old_wenna".into()).unwrap().prop_str("mind"),
            Some("npc")
        );
        assert_eq!(b.facts.len(), 1);

        // A plan naming things that don't exist is refused.
        let bad: Plan = serde_json::from_value(
            json!({"name": "X", "back_name": "b", "same_as_stubs": ["lane"]}),
        )
        .unwrap();
        assert!(check_plan(&s, s.get(&"north_track".into()).unwrap(), &bad).is_err());
    }
}
