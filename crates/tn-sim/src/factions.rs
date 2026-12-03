//! Factions (design §12.1): groups with goals, resources and a private plan
//! that act offscreen on a coarse clock.
//!
//! On each turn a faction reads its own view: its sheet and plan, what its
//! members perceived since its last turn (as reports), and the places it could
//! act in. It writes an updated plan, offscreen events (abstract, region-level
//! happenings that become lore at a place or region, so the referee and the
//! worldbuilder render their consequences when someone gets there), word to
//! its members, and now and then a real person on the road for players to
//! meet.

use std::sync::Arc;

use serde_json::{Value, json};
use tn_core::{Entity, EntityId, EntityKind, LlmCallId, WorldState, WorldTime};
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmError, ToolDef};

/// Roles tried for faction turns, in order.
const ROLES: &[&str] = &["faction", "worldbuild", "resolver", "narrator", "player"];
/// Reports kept per member per turn.
const REPORTS_PER_MEMBER: usize = 12;
/// Places listed for a faction.
const PLACES: usize = 60;

/// When the faction next acts, in world milliseconds.
pub const NEXT_TICK: &str = "next_tick";
/// Per member, the last perception seq reported.
pub const SEEN: &str = "seen";

/// What a faction knows when it takes its turn.
pub struct View {
    pub faction: Entity,
    pub now: WorldTime,
    /// "Name [id], at Place" for each member.
    pub members: Vec<String>,
    /// What members perceived since the last turn, as "Name: text".
    pub reports: Vec<String>,
    /// "Name [id] (region): description" for places it could act in.
    pub places: Vec<String>,
    /// "Name [id]: summary" for each region.
    pub regions: Vec<String>,
    /// Its own recent offscreen events, oldest first.
    pub recent: Vec<String>,
}

/// An offscreen happening.
#[derive(Clone, Debug, PartialEq)]
pub struct Offscreen {
    pub summary: String,
    pub location: Option<EntityId>,
    pub region: Option<EntityId>,
}

/// A person the faction puts on the road.
#[derive(Clone, Debug, PartialEq)]
pub struct Spawn {
    pub name: String,
    pub description: String,
    pub sheet: String,
    pub goals: String,
    pub location: EntityId,
}

/// What a faction decided on its turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turn {
    pub plan: String,
    pub resources: Option<String>,
    pub events: Vec<Offscreen>,
    /// Word sent to members: (member, text).
    pub orders: Vec<(EntityId, String)>,
    pub spawn: Vec<Spawn>,
    pub call: Option<LlmCallId>,
}

/// Runs faction turns through the gateway.
#[derive(Clone)]
pub struct Factions {
    gateway: Arc<Gateway>,
    ctx: CallContext,
    rules: String,
    tone: String,
}

impl Factions {
    pub fn new(gateway: Arc<Gateway>, rules: String, tone: String, ctx: CallContext) -> Self {
        Self {
            gateway,
            ctx,
            rules,
            tone,
        }
    }

    /// Take `view.faction`'s turn. Ids that don't exist are dropped by
    /// `Turn::checked`, not here.
    pub async fn turn(&self, view: &View) -> Result<Turn, LlmError> {
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("faction".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        }
        .actor(view.faction.id.to_string());
        let f = &view.faction;
        let field = |k: &str| f.prop_str(k).unwrap_or("").trim().to_owned();
        let or_none = |v: &[String]| {
            if v.is_empty() {
                "(none)".to_owned()
            } else {
                v.join("\n")
            }
        };
        let system = format!(
            "You play a faction in a shared story world: not one person, but a group acting offscreen over \
             days. Other agents play the characters. Each turn you review what you have learned, update your \
             private plan, and say what the faction does offscreen: deals made, people moved, tolls raised, \
             couriers sent, rumours spread. Keep events concrete, plausible for what the faction has, and \
             abstract enough to happen out of sight; never decide what characters do or feel, or narrate \
             scenes. Small, steady moves that open story hooks beat sweeping changes.\n\n\
             The world:\n{}\n\nTone:\n{}",
            self.rules.trim(),
            self.tone.trim()
        );
        let user = format!(
            "It is {}. You are {} [{}].\n{}\n\nGoals:\n{}\n\nResources:\n{}\n\nRelationships:\n{}\n\n\
             Your plan so far:\n{}\n\nMembers:\n{}\n\nReports from members since your last turn:\n{}\n\n\
             What you did lately:\n{}\n\nRegions:\n{}\n\nPlaces:\n{}\n\n\
             Take your turn with faction_turn: the updated plan, then up to three offscreen events (each at a \
             place or region id), word to any members, and at most one new person on the road if your plan \
             needs someone players could meet.",
            view.now,
            f.name,
            f.id,
            field("description"),
            field("goals"),
            field("resources"),
            field("relationships"),
            or_none(
                &[field("plan")]
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>()
            ),
            or_none(&view.members),
            or_none(&view.reports),
            or_none(&view.recent),
            or_none(&view.regions),
            or_none(&view.places),
        );
        let s = |d: &str| json!({"type": "string", "description": d});
        let req = CompletionRequest::new()
            .system_cached(system)
            .user(user)
            .tool(ToolDef {
                name: "faction_turn".into(),
                description: "The faction's turn.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "plan": s("The updated private plan: aims, next steps, what to watch for."),
                        "resources": s("Resources now, if they changed. Optional."),
                        "events": {"type": "array", "description": "Offscreen events, at most three.", "items": {"type": "object", "properties": {
                            "summary": s("What happened, as a fact: \"The Guild raised the bridge toll to two silver.\""),
                            "where": s("A place or region id.")
                        }, "required": ["summary"]}},
                        "orders": {"type": "array", "description": "Word sent to members.", "items": {"type": "object", "properties": {
                            "member": s("A member's id."),
                            "text": s("The message, in the faction's voice.")
                        }, "required": ["member", "text"]}},
                        "spawn": {"type": "array", "description": "At most one new person, on the road or at a place.", "items": {"type": "object", "properties": {
                            "name": s("Their name."),
                            "description": s("What others see; start with a short look."),
                            "sheet": s("Who they are and what they can do."),
                            "goals": s("What they want, second person."),
                            "location": s("A place id.")
                        }, "required": ["name", "description", "goals", "location"]}}
                    },
                    "required": ["plan"]
                }),
            })
            .max_tokens(2500);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = Some(LlmCallId(out.id));
        let Some(input) = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "faction_turn")
            .map(|(_, _, i)| crate::resolver::unstring(i.clone()))
        else {
            return Ok(Turn {
                plan: field("plan"),
                call,
                ..Default::default()
            });
        };
        let text = |v: &Value, k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let list = |k: &str| {
            input
                .get(k)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let plan = text(&input, "plan");
        Ok(Turn {
            plan: if plan.is_empty() { field("plan") } else { plan },
            resources: Some(text(&input, "resources")).filter(|r| !r.is_empty()),
            events: list("events")
                .iter()
                .take(3)
                .filter_map(|e| {
                    let summary = text(e, "summary");
                    let at = text(e, "where");
                    (!summary.is_empty()).then(|| Offscreen {
                        summary,
                        location: (!at.is_empty()).then(|| EntityId::from(at.as_str())),
                        region: None,
                    })
                })
                .collect(),
            orders: list("orders")
                .iter()
                .filter_map(|o| {
                    let (m, t) = (text(o, "member"), text(o, "text"));
                    (!m.is_empty() && !t.is_empty()).then(|| (EntityId::from(m.as_str()), t))
                })
                .collect(),
            spawn: list("spawn")
                .iter()
                .take(1)
                .filter_map(|p| {
                    let name = text(p, "name");
                    (!name.is_empty()).then(|| Spawn {
                        name,
                        description: text(p, "description"),
                        sheet: text(p, "sheet"),
                        goals: text(p, "goals"),
                        location: text(p, "location").as_str().into(),
                    })
                })
                .collect(),
            call,
        })
    }
}

impl Turn {
    /// Keep only what refers to things that exist: events at real places or
    /// regions (sorted into which), orders to the faction's members, people
    /// at real places.
    pub fn checked(mut self, state: &WorldState, faction: &Entity) -> Self {
        let members = members(faction);
        let kind = |id: &EntityId| state.get(id).map(|e| e.kind);
        for e in &mut self.events {
            match e.location.as_ref().and_then(kind) {
                Some(EntityKind::Location) => {
                    e.region = state
                        .get(e.location.as_ref().expect("matched"))
                        .and_then(|l| l.prop_str("region"))
                        .map(EntityId::from);
                }
                Some(EntityKind::Region) => {
                    e.region = e.location.take();
                }
                _ => e.location = None,
            }
        }
        self.orders.retain(|(m, _)| members.contains(m));
        self.spawn
            .retain(|p| kind(&p.location) == Some(EntityKind::Location));
        self
    }
}

/// The faction's member ids.
pub fn members(f: &Entity) -> Vec<EntityId> {
    f.props
        .get("members")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(EntityId::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the faction is due to act at `now`.
pub fn due(f: &Entity, now: WorldTime) -> bool {
    f.props
        .get(NEXT_TICK)
        .and_then(Value::as_i64)
        .is_none_or(|t| now.0 >= t)
}

/// Places and regions a faction could act in, for its view.
pub fn places(state: &WorldState) -> (Vec<String>, Vec<String>) {
    let mut places: Vec<String> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .map(|l| {
            let what: String = l
                .prop_str("description")
                .unwrap_or("")
                .trim()
                .chars()
                .take(120)
                .collect();
            match l.prop_str("region") {
                Some(r) => format!("{} [{}] (in {r}): {what}", l.name, l.id),
                None => format!("{} [{}]: {what}", l.name, l.id),
            }
        })
        .collect();
    places.truncate(PLACES);
    let regions = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Region)
        .map(|r| {
            format!(
                "{} [{}]: {}",
                r.name,
                r.id,
                r.prop_str("summary").unwrap_or("").trim()
            )
        })
        .collect();
    (places, regions)
}

/// The newest `REPORTS_PER_MEMBER` of `texts`.
pub fn recent_reports(name: &str, texts: Vec<String>) -> Vec<String> {
    let skip = texts.len().saturating_sub(REPORTS_PER_MEMBER);
    texts
        .into_iter()
        .skip(skip)
        .map(|t| format!("{name}: {}", t.replace('\n', " ")))
        .collect()
}
