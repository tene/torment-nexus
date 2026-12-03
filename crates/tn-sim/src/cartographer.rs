//! The cartographer pass (design §9.3): keeping the map a dense graph.
//!
//! Places are built one at a time as characters explore, so two of them can end
//! up a few minutes' walk apart on the map with no way between them, or only a
//! long way round. The cartographer finds such pairs by geometry alone (no model
//! call when there are none), then asks a model which of them plausibly connect
//! (a shortcut, a shared yard, a ford) and adds the ways in both directions.
//!
//! Every pair it shows the model is marked `surveyed` on both places, linked or
//! not, so it is never asked about the same pair twice. Each new way comes with a
//! line for anyone standing at either end ("You notice a gap in the hedge...").

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tn_core::{Entity, EntityId, EntityKind, ExitTarget, LlmCallId, Props, StateOp, WorldState};
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmError, ToolDef};
use tn_world::geo;

use crate::describe::description;
use crate::worldbuild::{fresh_id, opposite};

/// Roles tried in order for the survey.
const ROLES: &[&str] = &["worldbuild", "resolver", "narrator", "player"];

/// The prop on a location listing the places it has been surveyed against.
pub const SURVEYED: &str = "surveyed";

/// Two places close on the map with no short way between them.
#[derive(Clone, Debug, PartialEq)]
pub struct Gap {
    pub a: EntityId,
    pub b: EntityId,
    /// Straight-line distance in metres.
    pub metres: f64,
    /// The quickest known route in seconds, if there is one.
    pub route_secs: Option<i64>,
}

/// A way the cartographer added, with how each end notices it.
#[derive(Clone, Debug)]
pub struct NewWay {
    /// The exit, inside the place it leaves from.
    pub exit: EntityId,
    pub notice: Option<String>,
}

/// The result of a survey, ready to apply.
#[derive(Clone, Debug, Default)]
pub struct Survey {
    pub ops: Vec<StateOp>,
    pub ways: Vec<NewWay>,
    /// Lasting facts, with the place each is about.
    pub facts: Vec<(EntityId, String)>,
    pub calls: Vec<LlmCallId>,
}

fn surveyed(e: &Entity) -> Vec<EntityId> {
    e.props
        .get(SURVEYED)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(EntityId::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Quickest travel time, in seconds, from `from` to every place reachable from
/// it, giving up beyond `limit`.
fn routes(state: &WorldState, from: &EntityId, limit: i64) -> BTreeMap<EntityId, i64> {
    let mut best: BTreeMap<EntityId, i64> = BTreeMap::new();
    let mut heap = BinaryHeap::new();
    best.insert(from.clone(), 0);
    heap.push(Reverse((0i64, from.clone())));
    while let Some(Reverse((t, at))) = heap.pop() {
        if best.get(&at).is_some_and(|b| *b < t) || t > limit {
            continue;
        }
        for exit in state.contents(&at).filter(|e| e.kind == EntityKind::Exit) {
            let Some(ExitTarget::Location { id }) = &exit.target else {
                continue;
            };
            let secs = exit
                .props
                .get("travel_secs")
                .and_then(Value::as_i64)
                .unwrap_or(10)
                .max(1);
            let next = t + secs;
            if best.get(id).is_none_or(|b| next < *b) {
                best.insert(id.clone(), next);
                heap.push(Reverse((next, id.clone())));
            }
        }
    }
    best
}

/// Pairs of places within `radius` metres of each other whose quickest route is
/// missing or much longer than walking straight there, nearest first. Pairs
/// already surveyed are left out.
pub fn gaps(state: &WorldState, radius: f64, max: usize) -> Vec<Gap> {
    let places: Vec<(&Entity, (f64, f64))> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .filter_map(|e| geo::position(e).map(|p| (e, p)))
        .collect();
    let mut out = Vec::new();
    for (i, (a, pa)) in places.iter().enumerate() {
        let near: Vec<(&Entity, f64)> = places[i + 1..]
            .iter()
            .map(|(b, pb)| (*b, geo::dist(*pa, *pb)))
            .filter(|(_, d)| *d <= radius)
            .collect();
        if near.is_empty() {
            continue;
        }
        let done = surveyed(a);
        // A route is "long" beyond three times the straight walk plus five
        // minutes.
        let slack = |d: f64| (3.0 * d / geo::WALK_M_PER_S) as i64 + 300;
        let best = routes(state, &a.id, 24 * 3600);
        for (b, d) in near {
            if done.contains(&b.id) || surveyed(b).contains(&a.id) {
                continue;
            }
            let route = best.get(&b.id).copied();
            if route.is_some_and(|r| r <= slack(d)) {
                continue;
            }
            out.push(Gap {
                a: a.id.clone(),
                b: b.id.clone(),
                metres: d,
                route_secs: route,
            });
        }
    }
    out.sort_by(|x, y| x.metres.total_cmp(&y.metres));
    out.truncate(max);
    out
}

#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    links: Vec<Link>,
}

#[derive(Debug, Deserialize)]
struct Link {
    pair: usize,
    a_name: String,
    #[serde(default)]
    a_direction: Option<String>,
    b_name: String,
    #[serde(default)]
    b_direction: Option<String>,
    #[serde(default)]
    travel_secs: Option<i64>,
    #[serde(default)]
    notice_a: Option<String>,
    #[serde(default)]
    notice_b: Option<String>,
    #[serde(default)]
    fact: Option<String>,
}

fn link_tool() -> ToolDef {
    let s = |d: &str| json!({"type": "string", "description": d});
    ToolDef {
        name: "link_places".into(),
        description: "Add ways between the pairs of places that plausibly connect. Leave out pairs that shouldn't.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "links": {"type": "array", "items": {"type": "object", "properties": {
                    "pair": {"type": "integer", "description": "The pair's number."},
                    "a_name": s("What the way is called from place A, e.g. \"a gap in the hedge\"."),
                    "a_direction": s("Its direction from A, usually a compass direction."),
                    "b_name": s("What the way is called from place B."),
                    "b_direction": s("Its direction from B."),
                    "travel_secs": {"type": "integer", "description": "How long the way takes, in seconds."},
                    "notice_a": s("One sentence, second person, for someone standing at A who now notices the way, e.g. \"You notice a gap in the hedge to the east that you hadn't seen before.\""),
                    "notice_b": s("The same for someone at B."),
                    "fact": s("Optional lasting fact about the way, e.g. who cut the path or when the ferry runs.")
                }, "required": ["pair", "a_name", "b_name"]}}
            },
            "required": ["links"]
        }),
    }
}

fn place_summary(state: &WorldState, e: &Entity) -> String {
    let regions: Vec<&str> = geo::regions(state, e)
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    let mut desc = e
        .prop_str("gist")
        .map(str::to_owned)
        .unwrap_or_else(|| description(e));
    if desc.chars().count() > 400 {
        desc = desc.chars().take(400).collect::<String>() + "...";
    }
    let ways: Vec<String> = state
        .contents(&e.id)
        .filter(|x| x.kind == EntityKind::Exit)
        .map(|x| {
            format!(
                "{}{}",
                x.name,
                x.prop_str("direction")
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            )
        })
        .collect();
    format!(
        "{} [{}]{}: {}\n  Ways out: {}",
        e.name,
        e.id,
        if regions.is_empty() {
            String::new()
        } else {
            format!(", in {}", regions.join(", "))
        },
        desc,
        if ways.is_empty() {
            "none".into()
        } else {
            ways.join("; ")
        }
    )
}

fn minutes(secs: f64) -> String {
    let m = (secs / 60.0).round() as i64;
    if m <= 1 {
        "about a minute".into()
    } else {
        format!("about {m} minutes")
    }
}

pub struct Cartographer {
    gateway: Arc<Gateway>,
    ctx: CallContext,
    rules: String,
    tone: String,
    /// How far apart, in metres, two places can be and still be considered.
    pub radius: f64,
    /// Most pairs shown in one survey.
    pub max_pairs: usize,
    /// Survey after every this many places built.
    pub every: u32,
}

impl Cartographer {
    pub fn new(gateway: Arc<Gateway>, rules: String, tone: String, ctx: CallContext) -> Self {
        Self {
            gateway,
            ctx,
            rules,
            tone,
            radius: 600.0,
            max_pairs: 6,
            every: 3,
        }
    }

    pub fn every(mut self, n: u32) -> Self {
        self.every = n.max(1);
        self
    }

    fn system(&self) -> String {
        let or_none = |s: &str| {
            if s.trim().is_empty() {
                "(none given)".to_owned()
            } else {
                s.trim().to_owned()
            }
        };
        format!(
            "You are the cartographer of a shared story world that grows as its characters explore it. \
             Places were made one at a time, so some lie close together on the map with no way between \
             them, or only a long way round. For each pair you are shown, decide whether a direct way \
             plausibly exists (a shortcut, a footpath, a shared yard, a ford, a ladder, a ferry) and, if \
             so, name it from both ends. Leave a pair out when a way would make no sense: a cliff, a \
             wall, a locked estate, a private room, places at different levels with nothing between.\n\n\
             World rules:\n{}\n\nTone:\n{}\n\n\
             Directions should agree with the compass bearings given. Call link_places once, with an \
             empty list if nothing connects.",
            or_none(&self.rules),
            or_none(&self.tone),
        )
    }

    /// Look for gaps and ask which to close. Ok(None) when there are no gaps
    /// (no model call is made); Ok(Some(Err)) when the answer couldn't be used.
    pub async fn survey(
        &self,
        state: &WorldState,
    ) -> Result<Option<Result<Survey, String>>, LlmError> {
        let gaps = gaps(state, self.radius, self.max_pairs);
        if gaps.is_empty() {
            return Ok(None);
        }
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let mut ask = String::new();
        for (i, g) in gaps.iter().enumerate() {
            let (Some(a), Some(b)) = (state.get(&g.a), state.get(&g.b)) else {
                continue;
            };
            let bearing = match (geo::position(a), geo::position(b)) {
                (Some(pa), Some(pb)) => geo::compass(pa, pb),
                _ => "here",
            };
            ask.push_str(&format!(
                "Pair {}:\n  A = {}\n  B = {}\n  B is {:.0} m {} of A ({} on foot). Known route: {}.\n\n",
                i + 1,
                place_summary(state, a),
                place_summary(state, b),
                g.metres,
                if bearing == "here" {
                    "away (at the same spot on the map, perhaps a different level)"
                } else {
                    bearing
                },
                minutes(g.metres / geo::WALK_M_PER_S),
                g.route_secs
                    .map(|s| format!("{} the long way round", minutes(s as f64)))
                    .unwrap_or_else(|| "none".into()),
            ));
        }
        ask.push_str("Which of these pairs connect directly? Call link_places once.");
        let req = CompletionRequest::new()
            .system_cached(self.system())
            .user(ask)
            .tool(link_tool())
            .max_tokens(3000);
        let out = self.gateway.complete(&ctx, &req).await?;
        let calls = vec![LlmCallId(out.id)];
        let answer: Answer = match out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "link_places")
        {
            Some((_, _, input)) => {
                match serde_json::from_value(crate::resolver::unstring(input.clone())) {
                    Ok(a) => a,
                    Err(e) => return Ok(Some(Err(format!("link_places input: {e}")))),
                }
            }
            None => Answer { links: vec![] },
        };
        Ok(Some(assemble(state, &gaps, answer, calls)))
    }
}

/// Turn the answer into ops: the ways asked for, and every pair marked surveyed.
fn assemble(
    state: &WorldState,
    gaps: &[Gap],
    answer: Answer,
    calls: Vec<LlmCallId>,
) -> Result<Survey, String> {
    let mut survey = Survey {
        calls,
        ..Default::default()
    };
    let mut taken: Vec<EntityId> = Vec::new();
    let mut linked: Vec<usize> = Vec::new();
    for l in answer.links {
        let Some(g) = l.pair.checked_sub(1).and_then(|i| gaps.get(i)) else {
            continue;
        };
        if linked.contains(&l.pair) || l.a_name.trim().is_empty() || l.b_name.trim().is_empty() {
            continue;
        }
        linked.push(l.pair);
        let bearing = match (
            state.get(&g.a).and_then(geo::position),
            state.get(&g.b).and_then(geo::position),
        ) {
            (Some(pa), Some(pb)) if geo::dist(pa, pb) >= 1.0 => {
                Some(geo::compass(pa, pb).to_owned())
            }
            _ => None,
        };
        let a_dir = l.a_direction.filter(|d| !d.trim().is_empty()).or(bearing);
        let b_dir = l
            .b_direction
            .filter(|d| !d.trim().is_empty())
            .or_else(|| opposite(a_dir.as_deref()));
        let travel = l
            .travel_secs
            .unwrap_or((g.metres * 1.3 / geo::WALK_M_PER_S).round() as i64)
            .clamp(10, 3 * 3600);
        for (from, to, name, dir, notice) in [
            (&g.a, &g.b, &l.a_name, a_dir, l.notice_a),
            (&g.b, &g.a, &l.b_name, b_dir, l.notice_b),
        ] {
            let id = fresh_id(state, &taken, &format!("{from}_to_{to}"));
            taken.push(id.clone());
            let mut props = Props::new();
            props.insert("travel_secs".into(), json!(travel));
            if let Some(d) = dir {
                props.insert("direction".into(), json!(d));
            }
            survey.ops.push(StateOp::Create {
                id: id.clone(),
                kind: EntityKind::Exit,
                name: name.trim().to_owned(),
                container: None,
                props,
            });
            survey.ops.push(StateOp::Link {
                exit: id.clone(),
                from: from.clone(),
                to: ExitTarget::Location { id: to.clone() },
            });
            survey.ways.push(NewWay {
                exit: id,
                notice: notice.filter(|n| !n.trim().is_empty()),
            });
        }
        if let Some(f) = l.fact.filter(|f| !f.trim().is_empty()) {
            survey.facts.push((g.a.clone(), f.trim().to_owned()));
        }
    }
    // Mark every pair shown, so it isn't asked about again.
    let mut marks: BTreeMap<EntityId, Vec<EntityId>> = BTreeMap::new();
    for g in gaps {
        marks.entry(g.a.clone()).or_default().push(g.b.clone());
        marks.entry(g.b.clone()).or_default().push(g.a.clone());
    }
    for (place, more) in marks {
        let Some(e) = state.get(&place) else {
            continue;
        };
        let mut all = surveyed(e);
        for m in more {
            if !all.contains(&m) {
                all.push(m);
            }
        }
        survey.ops.push(StateOp::SetProp {
            entity: place,
            key: SURVEYED.into(),
            value: json!(all),
        });
    }
    let mut trial = state.clone();
    trial
        .apply_all(&survey.ops)
        .map_err(|(i, e)| format!("op {i}: {e}"))?;
    Ok(survey)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(extra: &str) -> WorldState {
        let src = format!(
            r#"
[world]
name = "Test"

[[location]]
id = "green"
name = "The Green"
x = 0
y = 0
description = "A village green."

[[location]]
id = "mill"
name = "The Mill"
x = 200
y = 0
description = "A watermill."

[[location]]
id = "far"
name = "Far Hill"
x = 5000
y = 0
description = "A distant hill."
{extra}
"#
        );
        let wf = tn_world::WorldFile::parse(&src).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        s
    }

    #[test]
    fn finds_close_places_without_a_short_way() {
        let s = world("");
        let g = gaps(&s, 600.0, 10);
        assert_eq!(g.len(), 1);
        assert_eq!((g[0].a.as_str(), g[0].b.as_str()), ("green", "mill"));
        assert_eq!(g[0].route_secs, None);

        // A direct path closes the gap.
        let s = world(
            r#"
[[exit]]
id = "lane"
from = "green"
to = "mill"
name = "the mill lane"
direction = "east"
travel_secs = 150
back = "the lane to the green"
"#,
        );
        assert!(gaps(&s, 600.0, 10).is_empty());

        // A long way round doesn't.
        let s = world(
            r#"
[[exit]]
id = "lane"
from = "green"
to = "far"
name = "the long road"
travel_secs = 3000
back = "the road back"

[[exit]]
id = "lane2"
from = "far"
to = "mill"
name = "the road down"
travel_secs = 3000
back = "the road up"
"#,
        );
        let g = gaps(&s, 600.0, 10);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].route_secs, Some(6000));
    }

    #[test]
    fn assembles_ways_and_marks_pairs() {
        let s = world("");
        let g = gaps(&s, 600.0, 10);
        let answer = Answer {
            links: vec![Link {
                pair: 1,
                a_name: "a footpath by the stream".into(),
                a_direction: None,
                b_name: "the footpath to the green".into(),
                b_direction: None,
                travel_secs: None,
                notice_a: Some("You notice a footpath by the stream.".into()),
                notice_b: None,
                fact: Some("The miller cut the footpath.".into()),
            }],
        };
        let survey = assemble(&s, &g, answer, vec![]).unwrap();
        let mut after = s.clone();
        after.apply_all(&survey.ops).unwrap();
        assert_eq!(survey.ways.len(), 2);
        let there = after.get(&survey.ways[0].exit).unwrap();
        assert_eq!(there.container, Some("green".into()));
        assert_eq!(there.prop_str("direction"), Some("east"));
        assert_eq!(
            after
                .get(&survey.ways[1].exit)
                .unwrap()
                .prop_str("direction"),
            Some("west")
        );
        assert_eq!(survey.facts.len(), 1);
        // Linked and surveyed: nothing left to ask.
        assert!(gaps(&after, 600.0, 10).is_empty());

        // A pair the model leaves out is still marked, and not asked again.
        let survey = assemble(&s, &g, Answer { links: vec![] }, vec![]).unwrap();
        let mut after = s.clone();
        after.apply_all(&survey.ops).unwrap();
        assert!(survey.ways.is_empty());
        assert!(gaps(&after, 600.0, 10).is_empty());
    }
}
