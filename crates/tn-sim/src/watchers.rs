//! Rewards, quests and judges (design §11.1).
//!
//! A watcher that fires for a character can give them XP, an achievement, an
//! item, text on their sheet or a new quest. Everything a character earns is
//! ordinary state on them, so it branches and the referee sees it:
//!
//! - `earned`: ids of the watchers that have fired for them (each fires once);
//! - `xp`: a number;
//! - `achievements`: descriptions;
//! - `quests`: `{ id: { title, description, objectives: [{ id, text, done }],
//!   complete } }`, ticked off as their objective watchers fire.
//!
//! Fuzzy conditions ("showed mercy to an enemy") go to a judge model. Only the
//! deeds that pass a watcher's structured filter (who did it, where) are judged,
//! in batches.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tn_core::{EntityId, LlmCallId, StateOp, WorldState};
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmError, ToolDef};
use tn_world::{WatcherDef, WorldFile};

/// Roles tried in order for judging.
const ROLES: &[&str] = &["judge", "summarize", "resolver", "narrator", "player"];

pub const EARNED: &str = "earned";
pub const XP: &str = "xp";
pub const ACHIEVEMENTS: &str = "achievements";
pub const QUESTS: &str = "quests";

fn list(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Whether `watcher` has already fired for `who`.
pub fn has_earned(state: &WorldState, who: &EntityId, watcher: &str) -> bool {
    state.get(who).is_some_and(|e| {
        list(e.props.get(EARNED))
            .iter()
            .any(|v| v.as_str() == Some(watcher))
    })
}

/// What awarding a watcher to someone changes, and what they are told.
#[derive(Clone, Debug, Default)]
pub struct Award {
    pub ops: Vec<StateOp>,
    /// Out-of-character notices for the earner.
    pub notices: Vec<String>,
}

struct Gain<'a> {
    xp: Option<i64>,
    sheet: Option<&'a str>,
    give: Option<&'a str>,
}

/// Award `w` to `who`: its rewards, any quest it offers, and progress on their
/// quests (with the rewards of any quest it completes).
pub fn award(state: &WorldState, wf: &WorldFile, who: &EntityId, w: &WatcherDef) -> Award {
    let Some(e) = state.get(who) else {
        return Award::default();
    };
    let mut props = e.props.clone();
    let mut out = Award::default();
    let mut gives = Vec::new();

    let mut earned = list(props.get(EARNED));
    earned.push(json!(w.id));
    props.insert(EARNED.into(), Value::Array(earned.clone()));

    let mut gain = |props: &mut tn_core::Props, g: Gain, what: &str| {
        let mut parts = Vec::new();
        if let Some(xp) = g.xp {
            let now = props.get(XP).and_then(Value::as_i64).unwrap_or(0) + xp;
            props.insert(XP.into(), json!(now));
            parts.push(format!("{xp} XP (now {now})"));
        }
        if let Some(text) = g.sheet.filter(|t| !t.trim().is_empty()) {
            let sheet = props
                .get("sheet")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            props.insert(
                "sheet".into(),
                json!(
                    format!("{sheet}\n\nEarned ({what}): {}", text.trim())
                        .trim()
                        .to_owned()
                ),
            );
            parts.push(format!("on your sheet: {}", text.trim()));
        }
        if let Some(item) = g.give {
            gives.push(item.to_owned());
            let name = state
                .get(&item.into())
                .map(|i| i.name.clone())
                .unwrap_or_else(|| item.into());
            parts.push(format!("{name}, now in your hands"));
        }
        parts
    };

    let mut parts = gain(
        &mut props,
        Gain {
            xp: w.xp,
            sheet: w.sheet.as_deref(),
            give: w.give.as_deref(),
        },
        &w.description,
    );
    if w.achievement {
        let mut a = list(props.get(ACHIEVEMENTS));
        a.push(json!(w.description));
        props.insert(ACHIEVEMENTS.into(), Value::Array(a));
        parts.insert(0, "an achievement".into());
    }
    if !parts.is_empty() {
        out.notices.push(format!(
            "You earned {} for: {}.",
            parts.join("; "),
            w.description
        ));
    }

    let mut quests = props
        .get(QUESTS)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(q) = w
        .offer
        .as_ref()
        .and_then(|q| wf.quests.iter().find(|x| &x.id == q))
        && !quests.contains_key(&q.id)
    {
        quests.insert(q.id.clone(), q.entry(&wf.watchers));
        out.notices
            .push(format!("New quest: {}. {}", q.title, q.description.trim()));
    }
    // Tick off objectives already earned, and complete finished quests.
    let done: Vec<&str> = earned.iter().filter_map(Value::as_str).collect();
    for (id, q) in quests.iter_mut() {
        if q.get("complete").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let mut all = true;
        if let Some(objs) = q.get_mut("objectives").and_then(Value::as_array_mut) {
            for o in objs.iter_mut() {
                let hit = o
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|i| done.contains(&i));
                if hit {
                    o["done"] = json!(true);
                }
                all &= hit;
            }
        }
        if all {
            q["complete"] = json!(true);
            let title = q
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned();
            let def = wf.quests.iter().find(|x| &x.id == id);
            let parts = gain(
                &mut props,
                Gain {
                    xp: def.and_then(|d| d.xp),
                    sheet: def.and_then(|d| d.sheet.as_deref()),
                    give: def.and_then(|d| d.give.as_deref()),
                },
                &title,
            );
            out.notices.push(if parts.is_empty() {
                format!("Quest complete: {title}.")
            } else {
                format!("Quest complete: {title}. You earned {}.", parts.join("; "))
            });
        }
    }
    if !quests.is_empty() {
        props.insert(QUESTS.into(), Value::Object(quests));
    }

    for (k, v) in &props {
        if e.props.get(k) != Some(v) {
            out.ops.push(StateOp::SetProp {
                entity: who.clone(),
                key: k.clone(),
                value: v.clone(),
            });
        }
    }
    for item in gives {
        if state.get(&item.as_str().into()).is_some() {
            out.ops.push(StateOp::MoveTo {
                entity: item.as_str().into(),
                container: who.clone(),
            });
        }
    }
    out
}

/// A character's quests, for their own turn: open ones with their
/// objectives, then the names of finished ones.
pub fn quest_lines(e: &tn_core::Entity) -> Vec<String> {
    let Some(quests) = e.props.get(QUESTS).and_then(Value::as_object) else {
        return vec![];
    };
    let mut open = Vec::new();
    let mut done = Vec::new();
    for q in quests.values() {
        let title = q.get("title").and_then(Value::as_str).unwrap_or("?");
        if q.get("complete").and_then(Value::as_bool).unwrap_or(false) {
            done.push(title.to_owned());
            continue;
        }
        let mut line = format!(
            "{title}: {}",
            q.get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
        );
        for o in list(q.get("objectives")) {
            line.push_str(&format!(
                "\n    [{}] {}",
                if o.get("done").and_then(Value::as_bool).unwrap_or(false) {
                    "x"
                } else {
                    " "
                },
                o.get("text").and_then(Value::as_str).unwrap_or("")
            ));
        }
        open.push(line);
    }
    if !done.is_empty() {
        open.push(format!("Completed: {}", done.join(", ")));
    }
    open
}

/// A deed for the judge: who did it, where, and what happened.
#[derive(Clone, Debug)]
pub struct Deed {
    pub actor: EntityId,
    pub location: Option<EntityId>,
    pub line: String,
}

/// Which judged watchers a deed is a candidate for: the actor matches `who`,
/// the place matches `at`, and they haven't earned it yet.
pub fn candidates<'a>(wf: &'a WorldFile, state: &WorldState, deed: &Deed) -> Vec<&'a WatcherDef> {
    wf.watchers
        .iter()
        .filter(|w| w.judge.is_some())
        .filter(|w| match w.who.as_deref() {
            Some("any") => true,
            Some(id) => id == deed.actor.as_str(),
            None => false,
        })
        .filter(|w| {
            w.at.as_ref()
                .is_none_or(|at| deed.location.as_ref().is_some_and(|l| l.as_str() == at))
        })
        .filter(|w| !has_earned(state, &deed.actor, &w.id))
        .collect()
}

/// A judge's finding: this watcher fired for this character.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub watcher: String,
    pub character: EntityId,
    pub why: String,
}

#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    fired: Vec<Fired>,
}

#[derive(Debug, Deserialize)]
struct Fired {
    watcher: String,
    character: String,
    #[serde(default)]
    why: String,
}

pub struct Judge {
    gateway: Arc<Gateway>,
    ctx: CallContext,
}

impl Judge {
    pub fn new(gateway: Arc<Gateway>, ctx: CallContext) -> Self {
        Self { gateway, ctx }
    }

    /// Judge `deeds` against the watchers each is a candidate for. Only
    /// answers naming a candidate pair are kept.
    pub async fn judge(
        &self,
        wf: &WorldFile,
        state: &WorldState,
        deeds: &[Deed],
    ) -> Result<(Vec<Verdict>, Option<LlmCallId>), LlmError> {
        let mut pairs: Vec<(&WatcherDef, EntityId)> = Vec::new();
        let mut lines = Vec::new();
        for d in deeds {
            let c = candidates(wf, state, d);
            if c.is_empty() {
                continue;
            }
            lines.push(format!("- [{}] {}", d.actor, d.line));
            for w in c {
                if !pairs.iter().any(|(x, a)| x.id == w.id && a == &d.actor) {
                    pairs.push((w, d.actor.clone()));
                }
            }
        }
        if pairs.is_empty() {
            return Ok((vec![], None));
        }
        let role = ROLES
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("judge".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let mut questions: Vec<String> = Vec::new();
        for w in wf
            .watchers
            .iter()
            .filter(|w| pairs.iter().any(|(x, _)| x.id == w.id))
        {
            let who: Vec<String> = pairs
                .iter()
                .filter(|(x, _)| x.id == w.id)
                .map(|(_, a)| a.to_string())
                .collect();
            questions.push(format!(
                "- {} [{}]: {} (for: {})",
                w.description,
                w.id,
                w.judge.as_deref().unwrap_or(""),
                who.join(", ")
            ));
        }
        let ask = format!(
            "What happened recently in the story, by who did it:\n{}\n\nQuestions, each about the characters listed with it:\n{}\n\n\
             For each question and character, decide from what happened above whether the answer is clearly yes. \
             Be strict: only what the events show counts, not intentions or what might happen next. \
             Call verdicts once, listing only the clear yeses (an empty list is fine).",
            lines.join("\n"),
            questions.join("\n")
        );
        let req = CompletionRequest::new()
            .system_cached(
                "You judge whether characters in a story have done particular things, for a game's \
                 achievements and quests. You are fair and strict.",
            )
            .user(ask)
            .tool(ToolDef {
                name: "verdicts".into(),
                description: "The questions answered yes, and for whom.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"fired": {"type": "array", "items": {"type": "object", "properties": {
                        "watcher": {"type": "string", "description": "The question's id in brackets."},
                        "character": {"type": "string", "description": "The character's id."},
                        "why": {"type": "string", "description": "The event that shows it, briefly."}
                    }, "required": ["watcher", "character"]}}},
                    "required": ["fired"]
                }),
            })
            .max_tokens(1500);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = Some(LlmCallId(out.id));
        let answer: Answer = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "verdicts")
            .and_then(|(_, _, i)| serde_json::from_value(crate::resolver::unstring(i.clone())).ok())
            .unwrap_or(Answer { fired: vec![] });
        let mut verdicts = Vec::new();
        for f in answer.fired {
            let character = EntityId::from(f.character.trim());
            let ok = pairs
                .iter()
                .any(|(w, a)| w.id == f.watcher.trim() && *a == character);
            if ok
                && !verdicts
                    .iter()
                    .any(|v: &Verdict| v.watcher == f.watcher.trim() && v.character == character)
            {
                verdicts.push(Verdict {
                    watcher: f.watcher.trim().to_owned(),
                    character,
                    why: f.why,
                });
            }
        }
        Ok((verdicts, call))
    }
}

impl Judge {
    /// Propose `n` options for a choice, grounded in what the character has
    /// actually done, so growth follows play.
    pub async fn propose_options(
        &self,
        who: &tn_core::Entity,
        deeds: &[String],
        def: &tn_world::ChoiceDef,
        n: u32,
    ) -> Result<(Vec<tn_world::OptionDef>, Option<LlmCallId>), LlmError> {
        let role = ["worldbuild", "resolver", "narrator", "player"]
            .iter()
            .find(|r| self.gateway.profile_for_role(r).is_some())
            .ok_or_else(|| LlmError::UnknownRole("worldbuild".into()))?;
        let ctx = CallContext {
            role: (*role).into(),
            ..self.ctx.clone()
        };
        let existing: Vec<String> = def
            .options
            .iter()
            .map(|o| format!("- {}: {}", o.name, o.description))
            .collect();
        let ask = format!(
            "{} [{}]\nSheet:\n{}\n\nWhat they have done lately:\n{}\n\n{}\n\n\
             Propose {n} options for this choice: {}. Each should grow out of what they have actually done \
             (\"you spent the last weeks picking locks, so...\"), fit the world, and be concrete about what \
             it lets them do and its limits. Make them different from each other{}. Call propose_options once.",
            who.name,
            who.id,
            who.prop_str("sheet").unwrap_or("").trim(),
            if deeds.is_empty() {
                "(nothing yet)".into()
            } else {
                deeds.join("\n")
            },
            def.prompt.trim(),
            def.about.as_deref().unwrap_or("something they can pick"),
            if existing.is_empty() {
                String::new()
            } else {
                format!(" and from these existing options:\n{}", existing.join("\n"))
            }
        );
        let req = CompletionRequest::new()
            .system_cached(
                "You design character growth for a story game: perks, techniques and skills that \
                 reward what a character has actually done.",
            )
            .user(ask)
            .tool(ToolDef {
                name: "propose_options".into(),
                description: "The proposed options.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"options": {"type": "array", "items": {"type": "object", "properties": {
                        "id": {"type": "string", "description": "A short id, lowercase with hyphens."},
                        "name": {"type": "string"},
                        "description": {"type": "string", "description": "What it is, for choosing."},
                        "sheet": {"type": "string", "description": "What goes on the sheet: what it lets them do and its limits."}
                    }, "required": ["id", "name", "description"]}}},
                    "required": ["options"]
                }),
            })
            .max_tokens(2000);
        let out = self.gateway.complete(&ctx, &req).await?;
        let call = Some(LlmCallId(out.id));
        // Read leniently: models add fields of their own.
        let text = |v: &Value, k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        let mut options: Vec<tn_world::OptionDef> = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "propose_options")
            .and_then(|(_, _, i)| {
                crate::resolver::unstring(i.clone())
                    .get("options")
                    .and_then(Value::as_array)
                    .cloned()
            })
            .unwrap_or_default()
            .iter()
            .map(|v| tn_world::OptionDef {
                id: text(v, "id"),
                name: text(v, "name"),
                description: text(v, "description"),
                sheet: Some(text(v, "sheet")).filter(|s| !s.is_empty()),
                cost: 1,
                ..Default::default()
            })
            .collect();
        options.retain(|o| !o.id.trim().is_empty() && !o.name.trim().is_empty());
        let mut seen: Vec<String> = def.options.iter().map(|o| o.id.clone()).collect();
        for o in options.iter_mut() {
            let mut id = o.id.trim().to_lowercase().replace(' ', "-");
            while seen.contains(&id) {
                id.push('2');
            }
            seen.push(id.clone());
            o.id = id;
        }
        options.truncate(n as usize);
        Ok((options, call))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORLD: &str = r#"
[world]
name = "Test"

[[location]]
id = "yard"
name = "The Yard"
description = "A yard."

[[character]]
id = "ivy"
name = "Ivy"
in = "yard"
description = "A woman."
sheet = "A thief."

[[item]]
id = "medal"
name = "a medal"
description = "Bronze."
in = "yard"

[[watcher]]
id = "mercy"
description = "Spared a beaten enemy"
who = "any"
judge = "Did they spare an enemy they had beaten?"
xp = 50
sheet = "Merciful: enemies you spare remember it."
achievement = true

[[watcher]]
id = "yard_reached"
description = "Reached the yard"
when = [{ entity = "ivy", at = "yard" }]
offer = "trial"

[[watcher]]
id = "gate"
description = "Opened the gate"
who = "ivy"
judge = "Did Ivy open the gate?"

[[quest]]
id = "trial"
title = "The Trial"
description = "Prove yourself."
objectives = ["mercy", "gate"]
xp = 100
give = "medal"
"#;

    fn setup() -> (WorldFile, WorldState) {
        let wf = WorldFile::parse(WORLD).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        (wf, s)
    }

    fn w<'a>(wf: &'a WorldFile, id: &str) -> &'a WatcherDef {
        wf.watchers.iter().find(|w| w.id == id).unwrap()
    }

    #[test]
    fn rewards_quests_and_completion() {
        let (wf, mut s) = setup();
        let ivy = EntityId::from("ivy");
        assert_eq!(w(&wf, "mercy").effect(), "reward");
        assert_eq!(w(&wf, "yard_reached").effect(), "reward");

        // Offered the quest.
        let a = award(&s, &wf, &ivy, w(&wf, "yard_reached"));
        s.apply_all(&a.ops).unwrap();
        assert!(
            a.notices
                .iter()
                .any(|n| n.starts_with("New quest: The Trial"))
        );
        let e = s.get(&ivy).unwrap();
        assert!(quest_lines(e)[0].contains("[ ] Spared a beaten enemy"));

        // One objective: XP, sheet, achievement.
        let a = award(&s, &wf, &ivy, w(&wf, "mercy"));
        s.apply_all(&a.ops).unwrap();
        let e = s.get(&ivy).unwrap();
        assert_eq!(e.props[XP], json!(50));
        assert!(
            e.prop_str("sheet")
                .unwrap()
                .contains("Earned (Spared a beaten enemy): Merciful")
        );
        assert_eq!(e.props[ACHIEVEMENTS], json!(["Spared a beaten enemy"]));
        assert!(quest_lines(e)[0].contains("[x] Spared a beaten enemy"));
        assert!(has_earned(&s, &ivy, "mercy"));
        assert!(
            a.notices[0].contains("an achievement; 50 XP (now 50)"),
            "{:?}",
            a.notices
        );

        // The last objective completes the quest and pays out.
        let a = award(&s, &wf, &ivy, w(&wf, "gate"));
        s.apply_all(&a.ops).unwrap();
        let e = s.get(&ivy).unwrap();
        assert_eq!(e.props[XP], json!(150));
        assert_eq!(s.get(&"medal".into()).unwrap().container, Some(ivy.clone()));
        assert!(
            a.notices
                .iter()
                .any(|n| n.starts_with("Quest complete: The Trial"))
        );
        assert_eq!(quest_lines(e), ["Completed: The Trial"]);
    }

    #[test]
    fn deeds_are_judged_only_against_matching_watchers() {
        let (wf, mut s) = setup();
        let deed = |actor: &str| Deed {
            actor: actor.into(),
            location: Some("yard".into()),
            line: "x".into(),
        };
        let ids = |v: Vec<&WatcherDef>| v.iter().map(|w| w.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(candidates(&wf, &s, &deed("ivy"))), ["mercy", "gate"]);
        assert_eq!(ids(candidates(&wf, &s, &deed("bob"))), ["mercy"]);
        let a = award(&s, &wf, &"ivy".into(), w(&wf, "mercy"));
        s.apply_all(&a.ops).unwrap();
        assert_eq!(ids(candidates(&wf, &s, &deed("ivy"))), ["gate"]);
    }

    #[test]
    fn bad_watchers_are_rejected() {
        let bad = |extra: &str| {
            WorldFile::parse(&format!("{WORLD}\n{extra}"))
                .unwrap_err()
                .to_string()
        };
        assert!(bad("[[watcher]]\nid = \"x\"\ndescription = \"d\"\nwho = \"any\"\nxp = 1\nwhen = [{ entity = \"ivy\", at = \"yard\" }]\n").contains("needs a judge"));
        assert!(
            bad("[[watcher]]\nid = \"x\"\ndescription = \"d\"\njudge = \"?\"\n")
                .contains("needs who")
        );
        assert!(bad("[[watcher]]\nid = \"x\"\ndescription = \"d\"\nwho = \"ivy\"\njudge = \"?\"\noffer = \"nope\"\n").contains("unknown quest"));
        assert!(bad("[[quest]]\nid = \"q\"\ntitle = \"t\"\ndescription = \"d\"\nobjectives = [\"nope\"]\n").contains("unknown objective"));
    }
}
