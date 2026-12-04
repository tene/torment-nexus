//! A spy hides behind a curtain and watches the next room: the referee sets
//! them watching, they hear and see what happens beyond (and wake for it),
//! and stepping through ends the watching.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, Intent, Volume, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Manor"

[[location]]
id = "parlour"
name = "The Parlour"
description = "A dim parlour. A heavy curtain hangs across the arch to the study."

[[location]]
id = "study"
name = "The Study"
description = "A study with a ticking clock."

[[exit]]
id = "curtain"
from = "parlour"
to = "study"
name = "the curtained arch"
back = "the curtained arch to the parlour"
through = "open"

[[character]]
id = "vex"
name = "Vex"
in = "parlour"
description = "A wiry thief."

[[character]]
id = "lord"
name = "Lord Ashby"
in = "study"
description = "A stout lord."
knows = ["vex"]

[[character]]
id = "lady"
name = "Lady Ashby"
in = "study"
description = "A sharp-eyed lady."
mind = "none"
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
async fn a_spy_behind_the_curtain_hears_the_next_room() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let text = format!("{:?}", req.messages);
        assert!(text.contains("peek"), "{text}");
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "vex", "result": "success",
                    "actor_text": "You slip behind the curtain and put an eye to the gap.",
                    "public_text": "", "duration_seconds": 10, "stays_hidden": true,
                    "state_changes": [
                        {"op": "set_prop", "entity": "vex", "key": "hidden", "value": true},
                        {"op": "set_prop", "entity": "vex", "key": "revealed_to", "value": []},
                        {"op": "set_prop", "entity": "vex", "key": "watching", "value": "curtain"}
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
        "vex".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "hide behind the curtain and peek into the study".into(),
            },
            Intent::Wait {
                duration: WorldDuration::minutes(60),
                until: WaitUntil::Anything,
            },
            Intent::Look {
                at: Some("the curtained arch".into()),
            },
            Intent::Move {
                exit: "curtain".into(),
            },
        ])),
    );
    minds.insert(
        "lord".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Wait {
                duration: WorldDuration::minutes(2),
                until: WaitUntil::Disturbed,
            },
            Intent::Say {
                text: "The jewels are in the clock.".into(),
                to: Some("lady".into()),
                volume: Volume::Normal,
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
            max_beats: Some(8),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();

    let vex: Vec<String> = store
        .perspective(branch.id, "vex".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    let heard = vex
        .iter()
        .find(|t| t.contains("jewels are in the clock"))
        .unwrap_or_else(|| panic!("{vex:#?}"));
    // Vex doesn't know the lord's name: they hear him by his looks.
    assert!(
        heard.starts_with("From beyond the curtained arch, a stout lord says to a sharp-eyed lady"),
        "{heard}"
    );
    assert!(
        vex.iter()
            .any(|t| t.contains("Beyond it you can see The Study") && t.contains("stout lord")),
        "{vex:#?}"
    );
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(state.location_of(&"vex".into()), Some(&"study".into()));
    let v = state.get(&"vex".into()).unwrap();
    assert!(
        !v.props.contains_key("watching"),
        "leaving ends it: {:?}",
        v.props
    );
}
