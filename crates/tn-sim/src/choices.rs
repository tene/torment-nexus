//! Development choices (design §11.2): level-ups, perks, skill points.
//!
//! A choice offered to a character waits in their `choices` prop until it is
//! made. Their mind sees it each turn and can make it with the `choose` tool
//! (or leave it and act); a human can make it in the web UI. Picks are checked
//! in code against the choice's rules: how many, what they cost, what they
//! need and what they exclude. Making a choice adds the picks to the sheet and
//! to the character's `perks` (or `skills`, for points), and records it in
//! `chosen`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tn_core::{Entity, EntityId, StateOp, WorldState};
use tn_world::{ChoiceDef, Chooser, OptionDef};

pub const CHOICES: &str = "choices";
pub const CHOSEN: &str = "chosen";
pub const PERKS: &str = "perks";
pub const SKILLS: &str = "skills";
pub const LEVEL: &str = "level";
/// Rules text from what a character picked, for the referee.
pub const RULES: &str = "rules";

/// How picks are made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Pick { n: u32 },
    Points { points: i64 },
    Budget { budget: i64 },
}

/// What was picked, and by whom.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    #[serde(default)]
    pub picks: Vec<String>,
    #[serde(default)]
    pub points: BTreeMap<String, i64>,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default)]
    pub by: String,
}

/// A choice waiting on a character.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub def: String,
    pub prompt: String,
    pub rule: Rule,
    pub options: Vec<OptionDef>,
    pub chooser: Chooser,
    /// Minutes it takes in the world; None for an out-of-character choice.
    #[serde(default)]
    pub takes_minutes: Option<i64>,
    /// What the mind proposed, for a human to confirm.
    #[serde(default)]
    pub proposal: Option<Pick>,
    /// Quests the options give, as they go on the character, by quest id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quests: BTreeMap<String, Value>,
    /// A section of character creation (design §11.3): its budget is the
    /// creation pool, which picking spends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub build: bool,
}

impl Pending {
    pub fn new(def: &ChoiceDef, options: Vec<OptionDef>, chooser: Chooser) -> Self {
        let rule = match (def.points, def.budget) {
            (Some(points), _) => Rule::Points { points },
            (_, Some(budget)) => Rule::Budget { budget },
            _ => Rule::Pick {
                n: def.pick.unwrap_or(1).max(1),
            },
        };
        Self {
            def: def.id.clone(),
            prompt: def.prompt.clone(),
            rule,
            options,
            chooser,
            takes_minutes: def.takes_minutes,
            proposal: None,
            quests: BTreeMap::new(),
            build: false,
        }
    }

    /// Fill in what the options' quests look like on a character.
    pub fn with_quests(mut self, wf: &tn_world::WorldFile) -> Self {
        for o in &self.options {
            if let Some(q) = o
                .quest
                .as_ref()
                .and_then(|q| wf.quests.iter().find(|x| &x.id == q))
            {
                self.quests.insert(q.id.clone(), q.entry(&wf.watchers));
            }
        }
        self
    }

    /// The rules in a sentence.
    pub fn rule_text(&self) -> String {
        match &self.rule {
            Rule::Pick { n: 1 } => "pick one".into(),
            Rule::Pick { n } => format!("pick {n}"),
            Rule::Points { points } => format!("spend {points} points among them"),
            Rule::Budget { budget } => {
                format!(
                    "pick any whose costs total at most {budget} (drawbacks with negative cost add points)"
                )
            }
        }
    }

    /// The choice as a mind or a human reads it.
    pub fn describe(&self, id: &str) -> String {
        let mut out = format!("[{id}] {} ({}):", self.prompt.trim(), self.rule_text());
        for o in &self.options {
            out.push_str(&format!("\n    [{}] {}", o.id, o.name));
            if matches!(self.rule, Rule::Budget { .. }) {
                out.push_str(&format!(" (cost {})", o.cost));
            }
            if let (Rule::Points { .. }, Some(m)) = (&self.rule, o.max) {
                out.push_str(&format!(" (up to {m})"));
            }
            if !o.description.trim().is_empty() {
                out.push_str(&format!(": {}", o.description.trim()));
            }
            if !o.requires.is_empty() {
                out.push_str(&format!(" Requires {}.", o.requires.join(", ")));
            }
            if !o.excludes.is_empty() {
                out.push_str(&format!(" Not with {}.", o.excludes.join(", ")));
            }
        }
        out
    }
}

/// The choices waiting on `e`, by id.
pub fn pending(e: &Entity) -> BTreeMap<String, Pending> {
    e.props
        .get(CHOICES)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), serde_json::from_value(v.clone()).ok()?)))
                .collect()
        })
        .unwrap_or_default()
}

fn strings(e: &Entity, key: &str) -> Vec<String> {
    e.props
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn number(e: &Entity, key: &str) -> i64 {
    e.props.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// The options `e` could take: not already had, and with every requirement
/// met or among the other options.
pub fn eligible(e: &Entity, options: Vec<OptionDef>) -> Vec<OptionDef> {
    let have = strings(e, PERKS);
    let ids: Vec<String> = options.iter().map(|o| o.id.clone()).collect();
    options
        .into_iter()
        .filter(|o| {
            !have.contains(&o.id)
                && o.requires.iter().all(|r| ids.contains(r) || meets(e, r))
                && !o.excludes.iter().any(|x| have.contains(x))
        })
        .collect()
}

/// Whether `e` meets a requirement: an option id they have, or "level>=N",
/// "xp>=N".
fn meets(e: &Entity, req: &str) -> bool {
    let req = req.trim();
    for (key, prop) in [("level>=", LEVEL), ("xp>=", crate::watchers::XP)] {
        if let Some(n) = req
            .strip_prefix(key)
            .and_then(|n| n.trim().parse::<i64>().ok())
        {
            return number(e, prop) >= n;
        }
    }
    strings(e, PERKS).iter().any(|p| p == req)
}

/// Check `pick` against choice `id` waiting on `e`.
pub fn validate(e: &Entity, id: &str, pick: &Pick) -> Result<Pending, String> {
    let all = pending(e);
    let Some(c) = all.get(id) else {
        let open: Vec<&String> = all.keys().collect();
        return Err(if open.is_empty() {
            format!("there is no choice {id} waiting")
        } else {
            format!("there is no choice {id}; waiting: {open:?}")
        });
    };
    let option = |o: &str| {
        c.options
            .iter()
            .find(|x| x.id == o)
            .ok_or_else(|| format!("{o} is not one of the options"))
    };
    let chosen: Vec<&OptionDef> = match &c.rule {
        Rule::Points { points } => {
            if pick.points.is_empty() {
                return Err("give points as {option id: number}".into());
            }
            let mut total = 0;
            let mut out = Vec::new();
            for (o, n) in &pick.points {
                let opt = option(o)?;
                if *n < 0 {
                    return Err(format!("{o}: points can't be negative"));
                }
                if let Some(m) = opt.max
                    && *n > m
                {
                    return Err(format!("{o} takes at most {m} points"));
                }
                total += n;
                if *n > 0 {
                    out.push(opt);
                }
            }
            if total != *points {
                return Err(format!("spend exactly {points} points (that was {total})"));
            }
            out
        }
        rule => {
            let mut out = Vec::new();
            for o in &pick.picks {
                let opt = option(o)?;
                if out.iter().any(|x: &&OptionDef| x.id == opt.id) {
                    return Err(format!("{o} is picked twice"));
                }
                out.push(opt);
            }
            match rule {
                Rule::Pick { n } if out.len() != *n as usize => {
                    return Err(format!("pick exactly {n} (that was {})", out.len()));
                }
                Rule::Budget { budget } => {
                    let cost: i64 = out.iter().map(|o| o.cost).sum();
                    if cost > *budget {
                        return Err(format!("that costs {cost}, over the budget of {budget}"));
                    }
                }
                _ => {}
            }
            out
        }
    };
    let have = strings(e, PERKS);
    for o in &chosen {
        if have.contains(&o.id) && !matches!(c.rule, Rule::Points { .. }) {
            return Err(format!("you already have {}", o.id));
        }
        for r in &o.requires {
            let in_pick = chosen.iter().any(|x| &x.id == r);
            if !in_pick && !meets(e, r) {
                return Err(format!("{} requires {r}", o.id));
            }
        }
        for x in &o.excludes {
            if have.contains(x) || chosen.iter().any(|y| &y.id == x) {
                return Err(format!("{} can't be taken with {x}", o.id));
            }
        }
        // Exclusions work both ways.
        for x in c.options.iter().filter(|x| x.excludes.contains(&o.id)) {
            if have.contains(&x.id) || chosen.iter().any(|y| y.id == x.id) {
                return Err(format!("{} can't be taken with {}", o.id, x.id));
            }
        }
    }
    Ok(c.clone())
}

/// The state changes that make choice `id` for `who`, and a line saying what
/// was chosen.
pub fn apply(
    state: &WorldState,
    who: &EntityId,
    id: &str,
    pick: &Pick,
) -> Result<(Vec<StateOp>, String), String> {
    let e = state.get(who).ok_or("no such character")?;
    let c = validate(e, id, pick)?;
    let mut sheet = e.prop_str("sheet").unwrap_or("").trim().to_owned();
    let mut perks = strings(e, PERKS);
    let mut skills = e
        .props
        .get(SKILLS)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut names = Vec::new();
    let mut rules = strings(e, RULES);
    let mut quests = e
        .props
        .get(crate::watchers::QUESTS)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut gives = Vec::new();
    let mut spent = 0;
    match &c.rule {
        Rule::Points { .. } => {
            for (o, n) in pick.points.iter().filter(|(_, n)| **n > 0) {
                let opt = c.options.iter().find(|x| &x.id == o).expect("validated");
                let now = skills.get(o).and_then(Value::as_i64).unwrap_or(0) + n;
                skills.insert(o.clone(), json!(now));
                names.push(format!("{} +{n} (now {now})", opt.name));
            }
            let summary: Vec<String> = skills
                .iter()
                .filter_map(|(k, v)| {
                    let name = c
                        .options
                        .iter()
                        .find(|x| &x.id == k)
                        .map(|o| o.name.as_str())
                        .unwrap_or(k);
                    Some(format!("{name} {}", v.as_i64()?))
                })
                .collect();
            sheet = format!("{sheet}\n\nSkills: {}.", summary.join(", "))
                .trim()
                .to_owned();
        }
        _ => {
            for o in &pick.picks {
                let opt = c.options.iter().find(|x| &x.id == o).expect("validated");
                perks.push(opt.id.clone());
                names.push(opt.name.clone());
                spent += opt.cost;
                if let Some(r) = opt.rules.as_deref().filter(|r| !r.trim().is_empty()) {
                    rules.push(format!("{}: {}", opt.name, r.trim()));
                }
                if let Some(q) = opt.quest.as_ref().and_then(|q| c.quests.get(q))
                    && let Some(id) = &opt.quest
                {
                    quests.entry(id.clone()).or_insert_with(|| q.clone());
                }
                if let Some(g) = &opt.give
                    && state.get(&g.as_str().into()).is_some()
                {
                    gives.push(g.clone());
                }
                let text = opt
                    .sheet
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(opt.description.as_str())
                    .trim();
                let line = if text.starts_with(opt.name.as_str()) {
                    text.to_owned()
                } else {
                    format!("{}: {text}", opt.name)
                };
                sheet = format!("{sheet}\n\n{line}").trim().to_owned();
            }
        }
    }
    let mut waiting = e
        .props
        .get(CHOICES)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    waiting.remove(id);
    let mut chosen = e
        .props
        .get(CHOSEN)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    chosen.push(json!({"choice": id, "prompt": c.prompt, "picks": names, "by": pick.by, "reasoning": pick.reasoning}));
    let set = |key: &str, value: Value| StateOp::SetProp {
        entity: who.clone(),
        key: key.into(),
        value,
    };
    let mut ops = vec![
        set("sheet", json!(sheet)),
        set(
            CHOICES,
            if waiting.is_empty() {
                Value::Null
            } else {
                Value::Object(waiting)
            },
        ),
        set(CHOSEN, Value::Array(chosen)),
    ];
    match c.rule {
        Rule::Points { .. } => ops.push(set(SKILLS, Value::Object(skills))),
        _ => ops.push(set(PERKS, json!(perks))),
    }
    if rules != strings(e, RULES) {
        ops.push(set(RULES, json!(rules)));
    }
    if !quests.is_empty()
        && e.props.get(crate::watchers::QUESTS) != Some(&Value::Object(quests.clone()))
    {
        ops.push(set(crate::watchers::QUESTS, Value::Object(quests)));
    }
    if c.build
        && let Some(mut b) = e.props.get(crate::creation::BUILD).cloned()
    {
        let left = b.get("left").and_then(Value::as_i64).unwrap_or(0);
        let next = b.get("next").and_then(Value::as_i64).unwrap_or(0);
        if matches!(c.rule, Rule::Budget { .. }) {
            b["left"] = json!(left - spent);
        }
        b["next"] = json!(next + 1);
        ops.push(set(crate::creation::BUILD, b));
    }
    for g in gives {
        ops.push(StateOp::MoveTo {
            entity: g.as_str().into(),
            container: who.clone(),
        });
    }
    Ok((ops, names.join(", ")))
}

/// Record a proposal for a human to confirm.
pub fn propose(
    state: &WorldState,
    who: &EntityId,
    id: &str,
    pick: &Pick,
) -> Result<Vec<StateOp>, String> {
    let e = state.get(who).ok_or("no such character")?;
    validate(e, id, pick)?;
    let mut waiting = e
        .props
        .get(CHOICES)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(c) = waiting.get_mut(id) {
        c["proposal"] = serde_json::to_value(pick).unwrap_or(Value::Null);
    }
    Ok(vec![StateOp::SetProp {
        entity: who.clone(),
        key: CHOICES.into(),
        value: Value::Object(waiting),
    }])
}

/// Add choice `def` to `who`'s waiting choices, under a fresh id. Returns the
/// ops and the id.
pub fn offer(
    state: &WorldState,
    who: &EntityId,
    def: &ChoiceDef,
    options: Vec<OptionDef>,
    chooser: Chooser,
) -> Option<(Vec<StateOp>, String)> {
    let p = Pending::new(def, options, chooser);
    offer_pending(state, who, p)
}

/// Add `p` to `who`'s waiting choices, under a fresh id. Returns the ops and
/// the id.
pub fn offer_pending(
    state: &WorldState,
    who: &EntityId,
    p: Pending,
) -> Option<(Vec<StateOp>, String)> {
    let e = state.get(who)?;
    let mut waiting = e
        .props
        .get(CHOICES)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let taken = e
        .props
        .get(CHOSEN)
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut n = waiting.len() + taken + 1;
    let mut id = format!("{}_{n}", p.def);
    while waiting.contains_key(&id) {
        n += 1;
        id = format!("{}_{n}", p.def);
    }
    waiting.insert(id.clone(), serde_json::to_value(&p).ok()?);
    Some((
        vec![StateOp::SetProp {
            entity: who.clone(),
            key: CHOICES.into(),
            value: Value::Object(waiting),
        }],
        id,
    ))
}

/// Who makes choices for `e`: the choice's own setting, then the character's
/// `chooser` prop, then the world's.
pub fn chooser_for(e: &Entity, def: &ChoiceDef, world: Chooser) -> Chooser {
    def.chooser
        .or_else(|| {
            e.props
                .get("chooser")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        })
        .unwrap_or(world)
}

/// The level `xp` reaches, given the XP needed for each level after the first.
pub fn level_for(levels: &[i64], xp: i64) -> i64 {
    1 + levels.iter().filter(|l| xp >= **l).count() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORLD: &str = r#"
[world]
name = "Test"
levels = [100, 300]
level_up = "perk"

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

[[choice]]
id = "perk"
prompt = "Choose a perk."

[[choice.option]]
id = "fire"
name = "Fire Affinity"
description = "Fire bends to you."
excludes = ["frost"]

[[choice.option]]
id = "frost"
name = "Frost Affinity"
description = "Cold bends to you."

[[choice.option]]
id = "inferno"
name = "Inferno"
description = "Bigger fire."
requires = ["fire", "level>=3"]

[[choice]]
id = "skills"
prompt = "Spend your skill points."
points = 3

[[choice.option]]
id = "stealth"
name = "Stealth"
max = 2

[[choice.option]]
id = "locks"
name = "Locks"

[[choice]]
id = "build"
prompt = "Build your character."
budget = 2

[[choice.option]]
id = "strong"
name = "Strong"
cost = 2

[[choice.option]]
id = "fast"
name = "Fast"
cost = 1

[[choice.option]]
id = "hunted"
name = "Hunted"
cost = -1
"#;

    fn setup() -> (tn_world::WorldFile, WorldState) {
        let wf = tn_world::WorldFile::parse(WORLD).unwrap();
        let mut s = WorldState::new();
        s.apply_all(&wf.to_ops()).unwrap();
        (wf, s)
    }

    fn give(s: &mut WorldState, wf: &tn_world::WorldFile, def: &str) -> String {
        let d = wf.choices.iter().find(|c| c.id == def).unwrap();
        let (ops, id) = offer(s, &"ivy".into(), d, d.options.clone(), Chooser::Agent).unwrap();
        s.apply_all(&ops).unwrap();
        id
    }

    fn pick(ids: &[&str]) -> Pick {
        Pick {
            picks: ids.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn picks_are_validated_and_applied() {
        let (wf, mut s) = setup();
        let ivy = EntityId::from("ivy");
        let id = give(&mut s, &wf, "perk");
        let e = s.get(&ivy).unwrap().clone();
        assert!(
            pending(&e)[&id]
                .describe(&id)
                .contains("[inferno] Inferno: Bigger fire. Requires fire, level>=3.")
        );
        assert!(
            validate(&e, &id, &pick(&["fire", "frost"]))
                .unwrap_err()
                .contains("pick exactly 1")
        );
        assert!(
            validate(&e, &id, &pick(&["inferno"]))
                .unwrap_err()
                .contains("requires fire")
        );
        assert!(
            validate(&e, &id, &pick(&["ice"]))
                .unwrap_err()
                .contains("not one of the options")
        );
        assert!(
            validate(&e, "nope", &pick(&["fire"]))
                .unwrap_err()
                .contains("no choice nope")
        );
        let (ops, names) = apply(&s, &ivy, &id, &pick(&["fire"])).unwrap();
        s.apply_all(&ops).unwrap();
        assert_eq!(names, "Fire Affinity");
        let e = s.get(&ivy).unwrap().clone();
        assert!(pending(&e).is_empty());
        assert!(
            e.prop_str("sheet")
                .unwrap()
                .ends_with("Fire Affinity: Fire bends to you.")
        );
        // Excluded by what they have; required level not reached.
        let id = give(&mut s, &wf, "perk");
        let e = s.get(&ivy).unwrap().clone();
        assert!(
            validate(&e, &id, &pick(&["frost"]))
                .unwrap_err()
                .contains("can't be taken with fire")
        );
        assert!(
            validate(&e, &id, &pick(&["fire"]))
                .unwrap_err()
                .contains("already have")
        );
        assert!(
            validate(&e, &id, &pick(&["inferno"]))
                .unwrap_err()
                .contains("requires level>=3")
        );
        s.apply(&StateOp::SetProp {
            entity: ivy.clone(),
            key: LEVEL.into(),
            value: json!(3),
        })
        .unwrap();
        let e = s.get(&ivy).unwrap().clone();
        assert!(validate(&e, &id, &pick(&["inferno"])).is_ok());
    }

    #[test]
    fn points_and_budgets() {
        let (wf, mut s) = setup();
        let ivy = EntityId::from("ivy");
        let id = give(&mut s, &wf, "skills");
        let e = s.get(&ivy).unwrap().clone();
        let pts = |a: i64, b: i64| Pick {
            points: [("stealth".to_owned(), a), ("locks".to_owned(), b)].into(),
            ..Default::default()
        };
        assert!(
            validate(&e, &id, &pts(3, 0))
                .unwrap_err()
                .contains("at most 2")
        );
        assert!(
            validate(&e, &id, &pts(1, 1))
                .unwrap_err()
                .contains("exactly 3")
        );
        let (ops, _) = apply(&s, &ivy, &id, &pts(2, 1)).unwrap();
        s.apply_all(&ops).unwrap();
        let e = s.get(&ivy).unwrap().clone();
        assert_eq!(e.props[SKILLS], json!({"stealth": 2, "locks": 1}));
        assert!(
            e.prop_str("sheet")
                .unwrap()
                .ends_with("Skills: Locks 1, Stealth 2.")
        );

        let id = give(&mut s, &wf, "build");
        let e = s.get(&ivy).unwrap().clone();
        assert!(
            validate(&e, &id, &pick(&["strong", "fast"]))
                .unwrap_err()
                .contains("over the budget")
        );
        assert!(validate(&e, &id, &pick(&["strong", "fast", "hunted"])).is_ok());
    }

    #[test]
    fn levels() {
        assert_eq!(level_for(&[100, 300], 0), 1);
        assert_eq!(level_for(&[100, 300], 100), 2);
        assert_eq!(level_for(&[100, 300], 1000), 3);
    }
}
