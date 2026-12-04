//! The world matches what the story says happened: a referee that narrates a
//! clock dissolving without removing it is asked again, changes listed beside
//! the outcome instead of in it still count, and reshaping a room can rename
//! it and replace its spots.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{EntityId, Intent, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::engine::Growth;
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Bench"
needs = false

[[location]]
id = "grid"
name = "The Holodeck Grid"
description = "A black cube ruled in yellow lines."
spots = ["at the control arch", "the centre of the grid"]

[[item]]
id = "clock"
name = "a brass mantel clock"
description = "Ticking."
in = "grid"
props = { spot = "at the control arch" }

[[character]]
id = "ines"
name = "Ines"
in = "grid"
description = "An engineer."
props = { spot = "the centre of the grid" }
"#;

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }
max_output_tokens = 4000

[roles]
worldbuild = "m"
resolver = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

#[tokio::test]
async fn the_world_matches_the_story() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let asked_again: Arc<Mutex<bool>> = Arc::default();
    let again = asked_again.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        let text = format!("{:?}", req.messages);
        if tools == ["redescribe"] {
            assert!(
                text.contains(
                    "Its named spots until now: at the control arch; the centre of the grid"
                ),
                "{text}"
            );
            return Ok(MockBackend::tool_call(
                "redescribe",
                json!({"description": "A Victorian glasshouse lab.", "name": "The Glasshouse Lab",
                    "spots": ["at the control arch", "by the stove"]}),
            ));
        }
        if text.contains("1. Ines [ines] tries to: delete the clock") {
            let gone = |changes: serde_json::Value| {
                json!({"outcomes": [{"actor": "ines", "result": "success",
                    "actor_text": "The arch chimes. The brass clock dissolves into yellow light.",
                    "public_text": "", "duration_seconds": 3, "state_changes": changes}]})
            };
            return Ok(MockBackend::tool_call(
                "resolve",
                if text.contains("no state change removes it") {
                    *again.lock().unwrap() = true;
                    gone(json!([{"op": "destroy", "entity": "clock"}]))
                } else {
                    gone(json!([]))
                },
            ));
        }
        // The reshape: its changes listed beside the outcome.
        Ok(MockBackend::tool_call(
            "resolve",
            json!({"outcomes": [{"actor": "ines", "result": "success",
                    "actor_text": "The walls become glass and iron.", "public_text": "",
                    "duration_seconds": 5}],
                "state_changes": [{"op": "set_prop", "entity": "grid", "key": "light", "value": "dim"}],
                "redescribe": [{"entity": "grid", "change": "Now a glasshouse lab called the Glasshouse Lab, with a stove."}]}),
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
        "ines".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "delete the clock".into(),
            },
            Intent::Act {
                description: "reshape the room into a glasshouse lab".into(),
            },
            Intent::Wait {
                duration: WorldDuration::minutes(30),
                until: WaitUntil::Disturbed,
            },
        ])),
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
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(6),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_growth(Growth {
        builder: Worldbuilder::new(gw, String::new(), String::new(), CallContext::default()),
        mind_for: Box::new(|_| Arc::new(ScriptedMind::new([])) as Arc<dyn Mind>),
        cartographer: None,
    });
    e.run().await.unwrap();

    assert!(*asked_again.lock().unwrap(), "the referee was asked again");
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert!(state.get(&"clock".into()).is_none(), "the clock is gone");
    let grid = state.get(&"grid".into()).unwrap();
    assert_eq!(grid.name, "The Glasshouse Lab");
    assert_eq!(grid.prop_str("light"), Some("dim"), "stray changes count");
    assert_eq!(
        grid.props.get("spots"),
        Some(&json!(["at the control arch", "by the stove"]))
    );
    assert_eq!(
        state.get(&"ines".into()).unwrap().prop_str("spot"),
        None,
        "the centre of the grid is gone"
    );
}
