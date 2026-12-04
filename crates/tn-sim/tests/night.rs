//! Night falls on an outdoor yard: those there notice the light failing,
//! can't see each other in the dark (a voice is just a voice), and a wounded,
//! tired traveller eats and sleeps until a shout wakes them.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, Intent, Volume, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::body;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Waystation"
start_secs = 66600 # day 1, 18:30
weather = ["light rain"]

[[location]]
id = "yard"
name = "The Yard"
description = "A muddy yard behind a waystation."
outdoors = true

[[character]]
id = "ash"
name = "Ash"
in = "yard"
description = "A lean traveller."
knows = ["cole"]
props = { injury = 2, wounds = "a gash on the thigh", fatigue = 2 }

[[character]]
id = "cole"
name = "Cole"
in = "yard"
description = "A stablehand."
knows = ["ash"]
"#;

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

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

#[tokio::test]
async fn night_falls_and_a_sleeper_is_woken() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let text = format!("{:?}", req.messages);
        assert!(
            text.contains("Light: dark"),
            "the referee knows it's dark: {text}"
        );
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "ash", "result": "success",
                    "actor_text": "You eat your bread by feel and curl up in your cloak.",
                    "public_text": "Ash eats and lies down.", "duration_seconds": 600,
                    "state_changes": [
                        {"op": "set_prop", "entity": "ash", "key": "hunger", "value": 0},
                        {"op": "set_prop", "entity": "ash", "key": "asleep", "value": true}
                    ]}]
            }),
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
        "ash".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Wait {
                duration: WorldDuration::minutes(90),
                until: WaitUntil::Disturbed,
            },
            Intent::Look { at: None },
            Intent::Act {
                description: "eat my bread and sleep".into(),
            },
            Intent::Look { at: None },
        ])),
    );
    minds.insert(
        "cole".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Wait {
                duration: WorldDuration::hours(3),
                until: WaitUntil::Disturbed,
            },
            Intent::Say {
                text: "Ash! Horses!".into(),
                to: None,
                volume: Volume::Shout,
            },
            Intent::Wait {
                duration: WorldDuration::hours(3),
                until: WaitUntil::Disturbed,
            },
        ])),
    );
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    let mut e = Engine::new(
        store.clone(),
        branch.id,
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(10),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();

    let ash: Vec<String> = store
        .perspective(branch.id, "ash".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    let has = |s: &str| ash.iter().any(|t| t.contains(s));
    assert!(has("The light begins to fail."), "{ash:#?}");
    assert!(has("Night falls."), "{ash:#?}");
    let dark = ash
        .iter()
        .find(|t| t.contains("too dark to see"))
        .unwrap_or_else(|| panic!("{ash:#?}"));
    assert!(
        dark.contains("It is night.") && dark.contains("Weather: light rain."),
        "{dark}"
    );
    assert!(
        dark.contains("You can hear someone else here in the dark."),
        "{dark}"
    );
    assert!(!dark.contains("Cole"), "unseen in the dark: {dark}");
    assert!(has("An unseen voice shouts: \"Ash! Horses!\""), "{ash:#?}");
    assert!(has("You wake with a start."), "{ash:#?}");

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let a = state.get(&"ash".into()).unwrap();
    assert!(!body::is_asleep(a));
    assert_eq!(body::level(a, body::HUNGER), 0);
    assert_eq!(body::level(a, body::INJURY), 2, "a day to heal a level");
    assert!(
        body::feeling(a)
            .unwrap()
            .contains("wounded (a gash on the thigh)"),
        "{:?}",
        body::feeling(a)
    );
    // Cole slept through nothing and grew hungry with the hours.
    let c = state.get(&"cole".into()).unwrap();
    assert!(c.props.contains_key(body::BODY_CLOCK));
}
