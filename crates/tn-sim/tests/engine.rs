//! The engine end to end with a mock model: a short scenario runs to its watcher,
//! and no character's prompt ever contains another character's private text.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tn_core::{EventKind, MetaEvent};
use tn_llm::mock::MockBackend;
use tn_llm::{
    CallContext, CompletionRequest, ContentBlock, Gateway, LlmBackend, LlmConfig, MemorySink, Role,
};
use tn_sim::{Engine, EngineConfig, Resolver, StopReason, llm_minds};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Vault"
rules = "Ordinary people."
tone = "Plain."

[[location]]
id = "hall"
name = "Hall"
description = "A bare hall."

[[location]]
id = "vault"
name = "Vault"
description = "A stone vault."

[[exit]]
id = "door"
from = "hall"
to = "vault"
name = "the vault door"
back = "the hall door"

[[character]]
id = "alice"
name = "Alice Reed"
in = "hall"
knows = ["bob"]
description = "A tall woman."
sheet = "Nimble."
goals = "SECRET_GOAL_ALICE: put the gem in the vault."

[[character]]
id = "bob"
name = "Bob Stone"
in = "hall"
description = "A short man."
sheet = "Strong."
goals = "SECRET_GOAL_BOB: keep watch."

[[character]]
id = "nell"
name = "Nell"
in = "hall"
mind = "npc"
description = "A porter."
sheet = "Helpful."
goals = "SECRET_GOAL_NELL: sweep."

[[item]]
id = "gem"
name = "a red gem"
description = "Glittering."
in = "hall"

[[channel]]
id = "notes"
name = "the porter's notes"
members = ["alice", "nell"]

[[watcher]]
id = "gem_in_vault"
description = "The gem reaches the vault."
when = [{ entity = "gem", at = "vault" }]
"#;

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 1.0, output = 1.0 }
max_output_tokens = 1000

[roles]
player = "m"
location = "m"
resolver = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

fn system_text(req: &CompletionRequest) -> String {
    req.system
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn whole_text(req: &CompletionRequest) -> String {
    let mut out = system_text(req);
    for m in &req.messages {
        for c in &m.content {
            out.push('\n');
            out.push_str(&match c {
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::ToolUse { input, .. } => input.to_string(),
                ContentBlock::ToolResult { content, .. } => content.clone(),
                ContentBlock::Opaque { value, .. } => value.to_string(),
            });
        }
    }
    out
}

/// Which character a mind's request is for, from "You are an AI playing Name [id]".
fn actor_of(system: &str) -> Option<String> {
    let rest = system.split("You are an AI playing ").nth(1)?;
    let a = rest.find('[')? + 1;
    let b = rest.find(']')?;
    Some(rest[a..b].to_owned())
}

fn script(actor: &str, turn: usize) -> (&'static str, Value) {
    match (actor, turn) {
        ("alice", 1) => ("act", json!({"description": "juggle three apples"})),
        ("alice", 2) => ("take", json!({"item": "gem"})),
        ("alice", 3) => ("move", json!({"exit": "the vault door"})),
        ("bob", 1) => ("say", json!({"text": "Morning, Alice."})),
        ("nell", 1) => ("say", json!({"text": "Mind the floor."})),
        ("nell", 2) => (
            "message",
            json!({"channel": "notes", "text": "Floor is wet."}),
        ),
        _ => ("wait", json!({"minutes": 1})),
    }
}

fn handler(
    turns: Arc<Mutex<HashMap<String, usize>>>,
) -> impl Fn(&CompletionRequest) -> Result<tn_llm::CompletionResponse, tn_llm::LlmError> {
    move |req| {
        let system = system_text(req);
        if system.contains("You are the referee") {
            let user = whole_text(req);
            let attempts = user.split("Attempts:\n").nth(1).unwrap_or("");
            let outcomes: Vec<Value> = attempts
                .lines()
                .filter_map(|l| {
                    let a = l.find('[')? + 1;
                    let b = l.find(']')?;
                    Some(l[a..b].to_owned())
                })
                .map(|id| {
                    json!({"actor": id, "result": "success", "actor_text": "You juggle.",
                           "public_text": format!("{id} juggles."), "hidden_truth": "HIDDEN_TRUTH_TOKEN",
                           "duration_seconds": 20, "state_changes": []})
                })
                .collect();
            return Ok(MockBackend::tool_call(
                "resolve",
                json!({"outcomes": outcomes, "facts": ["The hall is old."]}),
            ));
        }
        let actor = actor_of(&system).expect("mind request names its character");
        let continuing = req.messages.last().is_some_and(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .any(|c| matches!(c, ContentBlock::ToolResult { .. }))
        });
        let has_think = req.tools.iter().any(|t| t.name == "think");
        let mut turns = turns.lock().unwrap();
        if !continuing {
            *turns.entry(actor.clone()).or_default() += 1;
        }
        let turn = turns[&actor];
        if has_think && !continuing {
            return Ok(MockBackend::tool_call(
                "think",
                json!({"thought": format!("THOUGHT_{}_{turn}", actor.to_uppercase())}),
            ));
        }
        let (name, input) = script(&actor, turn);
        Ok(MockBackend::tool_call(name, input))
    }
}

#[tokio::test]
async fn scenario_runs_to_its_watcher_and_keeps_minds_private() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (world, branch) = tn_world::import(&store, &wf).await.unwrap();

    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", handler(Arc::default())));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock.clone());
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );

    let ctx = CallContext::default()
        .world(world.id.to_string())
        .branch(branch.id.to_string())
        .run("test");
    let minds = llm_minds(&wf, &gw, &ctx);
    assert_eq!(minds.len(), 3);
    let resolver = Resolver::new(
        gw.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx,
    );
    let config = EngineConfig {
        max_beats: Some(50),
        ..EngineConfig::default()
    };
    let mut engine = Engine::new(
        store.clone(),
        branch.id,
        wf.clone(),
        minds,
        resolver,
        config,
    )
    .await
    .unwrap();
    let stop = engine.run().await.unwrap();
    assert_eq!(
        stop,
        StopReason::ScenarioEnd("The gem reaches the vault.".into())
    );

    // The log has thoughts, intents, a ruling with hidden truth, lore, and the end.
    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    let has = |f: &dyn Fn(&EventKind) -> bool| events.iter().any(|e| f(&e.kind));
    assert!(has(
        &|k| matches!(k, EventKind::Thought { text } if text == "THOUGHT_ALICE_1")
    ));
    assert!(has(
        &|k| matches!(k, EventKind::Outcome { hidden_truth: Some(h), .. } if h == "HIDDEN_TRUTH_TOKEN")
    ));
    assert!(has(&|k| matches!(k, EventKind::LoreFact(_))));
    assert!(has(&|k| matches!(
        k,
        EventKind::Meta(MetaEvent::ScenarioEnd { .. })
    )));

    // Bob and Nell saw Alice juggle; Alice heard Bob.
    let alice = store
        .perspective(branch.id, "alice".into(), None)
        .await
        .unwrap();
    let heard: Vec<String> = alice
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        heard
            .iter()
            .any(|t| t == "Bob Stone says: \"Morning, Alice.\""),
        "{heard:#?}"
    );
    // Alice knows Bob, but Nell is a stranger to her: she hears "a porter".
    assert!(
        heard
            .iter()
            .any(|t| t == "A porter says: \"Mind the floor.\""),
        "{heard:#?}"
    );
    // Posts are signed, not seen: Nell's note reaches Alice under Nell's name, and
    // that is the only place her name appears.
    assert!(
        heard
            .iter()
            .any(|t| t == "[the porter's notes] Nell: \"Floor is wet.\""),
        "{heard:#?}"
    );
    assert!(
        heard
            .iter()
            .filter(|t| t.contains("Nell"))
            .all(|t| t.starts_with("[the porter's notes]")),
        "{heard:#?}"
    );

    // The privacy guarantee: no mind's prompt contains another character's goals,
    // thoughts, or any hidden truth.
    let requests = mock.requests.lock().unwrap().clone();
    let mut per_actor: BTreeMap<String, usize> = BTreeMap::new();
    for req in &requests {
        let Some(actor) = actor_of(&system_text(req)) else {
            continue;
        };
        *per_actor.entry(actor.clone()).or_default() += 1;
        let text = whole_text(req);
        assert!(!text.contains("HIDDEN_TRUTH"), "{actor} saw a hidden truth");
        for other in ["alice", "bob", "nell"].iter().filter(|o| **o != actor) {
            let up = other.to_uppercase();
            assert!(
                !text.contains(&format!("SECRET_GOAL_{up}")),
                "{actor} saw {other}'s goals"
            );
            assert!(
                !text.contains(&format!("THOUGHT_{up}_")),
                "{actor} saw {other}'s thoughts"
            );
        }
    }
    assert_eq!(per_actor.len(), 3, "{per_actor:?}");
    // Alice's own thoughts do come back to her.
    assert!(
        requests
            .iter()
            .any(|r| actor_of(&system_text(r)).as_deref() == Some("alice")
                && whole_text(r).contains("(You thought: THOUGHT_ALICE_1)"))
    );
}

#[tokio::test]
async fn spend_cap_pauses_the_run() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (world, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", handler(Arc::default())));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    // Enough for a handful of calls at worst case, not a whole scenario.
    gw.add_cap(tn_llm::Cap {
        scope: "run:capped".into(),
        period: tn_llm::Period::Total,
        usd: 0.003,
    })
    .unwrap();

    let ctx = CallContext::default()
        .world(world.id.to_string())
        .run("capped");
    let minds = llm_minds(&wf, &gw, &ctx);
    let resolver = Resolver::new(gw.clone(), String::new(), String::new(), ctx);
    let mut engine = Engine::new(
        store.clone(),
        branch.id,
        wf,
        minds,
        resolver,
        EngineConfig::default(),
    )
    .await
    .unwrap();
    let stop = engine.run().await.unwrap();
    assert!(matches!(stop, StopReason::Budget(_)), "{stop:?}");
    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::Meta(MetaEvent::BudgetPause { .. })
    ));
}
