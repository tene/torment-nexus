//! Development choices: XP from a watcher reaches a new level, the level-up
//! choice is offered with a generated option among the fixed ones, the
//! character makes it with the choose tool's intent, and it lands on their
//! sheet. With `chooser = "agent_proposes"` the pick waits for a human.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, MetaEvent};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::choices;
use tn_sim::watchers::Judge;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

fn world(chooser: &str) -> String {
    format!(
        r#"
[world]
name = "Yard"
levels = [100]
level_up = "perk"
chooser = "{chooser}"

[[location]]
id = "yard"
name = "The Yard"
description = "A training yard."

[[character]]
id = "ivy"
name = "Ivy Quill"
in = "yard"
description = "A thin woman."
sheet = "A thief."

[[watcher]]
id = "trained"
description = "Trained in the yard"
when = [{{ entity = "ivy", at = "yard" }}]
xp = 100

[[choice]]
id = "perk"
prompt = "You have reached a new level. Choose one perk."
generate = 1
about = "a thief's perk"

[[choice.option]]
id = "fire"
name = "Fire Affinity"
description = "Fire bends to you."
"#
    )
}

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }

[roles]
resolver = "m"
worldbuild = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

async fn run(chooser: &str, pick: &str) -> (Store, tn_core::BranchId) {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world(chooser)).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["propose_options"], "only options are generated");
        let text = format!("{:?}", req.messages);
        assert!(
            text.contains("a thief's perk") && text.contains("Fire Affinity"),
            "{text}"
        );
        Ok(MockBackend::tool_call(
            "propose_options",
            json!({"options": [{"id": "Lock Sense", "name": "Lock Sense", "description": "You feel how locks work.",
                                "sheet": "Lock Sense: you can feel the wards of a lock with your fingertips.", "extra": 1}]}),
        ))
    }));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "ivy".into(),
        Arc::new(ScriptedMind::new([Intent::Choose {
            choice: "perk_1".into(),
            picks: vec![pick.into()],
            points: BTreeMap::new(),
            reasoning: "I've always had a feel for locks.".into(),
        }])),
    );
    let resolver = Resolver::new(
        gw.clone(),
        String::new(),
        String::new(),
        CallContext::default(),
    );
    let mut e = Engine::new(
        store.clone(),
        branch.id,
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(3),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_judge(Judge::new(gw, CallContext::default()));
    e.run().await.unwrap();
    (store, branch.id)
}

#[tokio::test]
async fn levelling_up_offers_a_choice_the_character_makes() {
    let (store, branch) = run("agent", "lock-sense").await;
    let (_, state) = store.head_state(branch).await.unwrap();
    let ivy = state.get(&"ivy".into()).unwrap();
    assert_eq!(ivy.props["level"], json!(2));
    assert_eq!(ivy.props["perks"], json!(["lock-sense"]));
    assert!(choices::pending(ivy).is_empty());
    assert!(
        ivy.prop_str("sheet")
            .unwrap()
            .ends_with("\n\nLock Sense: you can feel the wards of a lock with your fingertips.")
    );
    assert_eq!(
        ivy.props["chosen"][0]["reasoning"],
        json!("I've always had a feel for locks.")
    );
    let told: Vec<String> = store
        .events(branch, &EventQuery::default())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Meta(MetaEvent::Whisper { text, .. }) => Some(text),
            _ => None,
        })
        .collect();
    assert!(told.iter().any(|t| t == "You reached level 2."), "{told:?}");
    assert!(
        told.iter()
            .any(|t| t.starts_with("You have a choice to make [perk_1]")),
        "{told:?}"
    );
}

#[tokio::test]
async fn a_proposed_choice_waits_for_a_human() {
    let (store, branch) = run("agent_proposes", "fire").await;
    let (_, state) = store.head_state(branch).await.unwrap();
    let ivy = state.get(&"ivy".into()).unwrap();
    let waiting = choices::pending(ivy);
    let p = waiting["perk_1"].proposal.as_ref().expect("proposed");
    assert_eq!(p.picks, ["fire"]);
    assert!(!ivy.props.contains_key("perks"), "not applied yet");
}
