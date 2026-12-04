//! Characters change the world and the change lasts: the referee opens a way
//! through a wall into the next room (whoever is there notices it), leaves
//! rubble behind, and has the worldbuilder rewrite the room's description and
//! the smith's looks; the smith then walks through the hole.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, ExitTarget, Intent, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::engine::Growth;
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Smithy"

[[location]]
id = "forge"
name = "The Forge"
description = "A cramped forge with a brick wall to the east."

[[location]]
id = "store"
name = "The Storeroom"
description = "A dusty storeroom full of iron bars."

[[character]]
id = "brann"
name = "Brann"
in = "forge"
description = "A broad smith with a sledgehammer."

[[character]]
id = "pip"
name = "Pip"
in = "store"
description = "A small apprentice."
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
async fn smashing_through_a_wall_changes_the_world_for_everyone() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        let text = format!("{:?}", req.messages);
        if tools == ["redescribe"] {
            assert!(
                text.contains("smash through the east wall"),
                "recent events: {text}"
            );
            if text.contains("[forge]") {
                assert!(text.contains("brick wall to the east"), "{text}");
                return Ok(MockBackend::tool_call(
                    "redescribe",
                    json!({"description": "A cramped forge; a ragged hole gapes in the east wall, brick dust over everything."}),
                ));
            }
            assert!(text.contains("[brann]"), "{text}");
            return Ok(MockBackend::tool_call(
                "redescribe",
                json!({"description": "A broad smith grey with brick dust.", "looks": "a dust-covered smith"}),
            ));
        }
        assert!(tools.contains(&"resolve"), "{tools:?}");
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "brann", "result": "success",
                    "actor_text": "You smash through the wall.",
                    "public_text": "Brann swings his hammer through the wall.",
                    "duration_seconds": 30,
                    "state_changes": [
                        {"op": "open_way", "id": "hole", "name": "a ragged hole in the wall", "to": "The Storeroom",
                         "back_name": "a ragged hole into the forge", "direction": "east"},
                        {"op": "set_prop", "entity": "hole", "key": "description", "value": "Jagged brick."},
                        {"op": "create", "name": "a heap of broken brick", "container": "forge",
                         "props": {"description": "Rubble.", "fixed": true}}
                    ]}],
                "redescribe": [
                    {"change": "A hole now opens through the east wall.", "events": 3},
                    {"entity": "Brann", "change": "Covered in brick dust."}
                ]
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
        "brann".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "smash through the east wall with my hammer".into(),
            },
            Intent::Move {
                exit: "a ragged hole in the wall".into(),
            },
        ])),
    );
    minds.insert(
        "pip".into(),
        Arc::new(ScriptedMind::new(vec![Intent::Wait {
            duration: WorldDuration::minutes(60),
            until: WaitUntil::Anything,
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

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let hole = state
        .get(&"hole".into())
        .expect("the hole keeps the asked id");
    assert_eq!(hole.container, Some("forge".into()));
    assert_eq!(hole.prop_str("description"), Some("Jagged brick."));
    assert_eq!(
        hole.target,
        Some(ExitTarget::Location { id: "store".into() })
    );
    let back = state
        .contents(&"store".into())
        .find(|x| x.name == "a ragged hole into the forge")
        .expect("a way back");
    assert_eq!(back.prop_str("direction"), Some("west"));
    let rubble = state.get(&"heap_of_broken_brick".into()).unwrap();
    assert_eq!(rubble.props.get("fixed"), Some(&json!(true)));
    assert!(
        state
            .get(&"forge".into())
            .unwrap()
            .prop_str("description")
            .unwrap()
            .contains("ragged hole gapes")
    );
    let brann = state.get(&"brann".into()).unwrap();
    assert_eq!(brann.prop_str("looks"), Some("a dust-covered smith"));
    assert_eq!(state.location_of(&"brann".into()), Some(&"store".into()));

    let pip: Vec<String> = store
        .perspective(branch.id, "pip".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        pip.iter()
            .any(|t| t.contains("A new way has opened here")
                && t.contains("ragged hole into the forge")),
        "{pip:#?}"
    );
    // Pip sees the smith arrive by his new looks.
    assert!(
        pip.iter().any(|t| t.contains("dust-covered smith")),
        "{pip:#?}"
    );
}
