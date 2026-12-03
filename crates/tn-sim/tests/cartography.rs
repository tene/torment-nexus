//! Keeping the map dense: a new place that links to an existing one tells the
//! people standing there, and the cartographer then finds two places close on
//! the map with only a long way round between them, links them, and tells
//! whoever is at either end.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EntityKind, ExitTarget, Intent, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::cartographer::Cartographer;
use tn_sim::engine::Growth;
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Vale"

[[location]]
id = "green"
name = "Village Green"
x = 0
y = 0
description = "A village green."

[[location]]
id = "orchard"
name = "The Orchard"
x = 150
y = 0
description = "Apple trees behind a high hedge."

[[exit]]
id = "north_track"
from = "green"
name = "a muddy track"
direction = "north"
hint = "a muddy track toward the hills"
travel_secs = 300

[[character]]
id = "ivy"
name = "Ivy Quill"
in = "green"
description = "A thin woman."

[[character]]
id = "bram"
name = "Bram Cole"
in = "orchard"
description = "A stooped old man."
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
async fn new_ways_are_noticed_and_the_cartographer_closes_gaps() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();

    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        match tools.as_slice() {
            ["plan_place"] => Ok(MockBackend::tool_call(
                "plan_place",
                json!({"name": "Hill Farm", "gist": "A farm on the hillside.",
                       "back_name": "the track down to the green", "back_direction": "south",
                       // A long way round to the orchard, so a gap remains.
                       "connect_to": [{"location": "orchard", "name": "a cart road", "direction": "southeast",
                                       "back_name": "a cart road up the hill", "back_direction": "northwest",
                                       "travel_secs": 900}]}),
            )),
            ["describe_place"] => Ok(MockBackend::tool_call(
                "describe_place",
                json!({"description": "A stone farmhouse."}),
            )),
            ["link_places"] => {
                let text = format!("{:?}", req.messages);
                assert!(
                    text.contains("Pair 1")
                        && text.contains("Village Green")
                        && text.contains("The Orchard"),
                    "{text}"
                );
                assert!(!text.contains("Pair 2"), "only one gap: {text}");
                Ok(MockBackend::tool_call(
                    "link_places",
                    json!({"links": [{"pair": 1, "a_name": "a gap in the hedge", "b_name": "a gap in the hedge",
                                      "notice_a": "You notice a gap in the hedge to the east.",
                                      "notice_b": "You notice a gap in the hedge to the west, onto the green.",
                                      "fact": "Bram cut the gap for the children."}]}),
                ))
            }
            other => panic!("unexpected request {other:?}"),
        }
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
        Arc::new(ScriptedMind::new([Intent::Move {
            exit: "north_track".into(),
        }])),
    );
    minds.insert(
        "bram".into(),
        Arc::new(ScriptedMind::new([Intent::Wait {
            duration: WorldDuration::minutes(30),
            until: Default::default(),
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
        builder: Worldbuilder::new(
            gw.clone(),
            String::new(),
            String::new(),
            CallContext::default(),
        ),
        mind_for: Box::new(|_| Arc::new(ScriptedMind::new([])) as Arc<dyn Mind>),
        cartographer: Some(
            Cartographer::new(gw, String::new(), String::new(), CallContext::default()).every(1),
        ),
    });
    e.run().await.unwrap();

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let gap = state
        .contents(&"green".into())
        .find(|x| x.kind == EntityKind::Exit && x.name == "a gap in the hedge")
        .expect("a way from the green to the orchard");
    assert_eq!(
        gap.target,
        Some(ExitTarget::Location {
            id: "orchard".into()
        })
    );
    assert_eq!(gap.prop_str("direction"), Some("east"));
    assert!(
        state
            .contents(&"orchard".into())
            .any(|x| x.kind == EntityKind::Exit && x.prop_str("direction") == Some("west"))
    );

    let bram: Vec<String> = store
        .perspective(branch.id, "bram".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        bram.iter().any(|t| t.starts_with("You notice a way you hadn't noticed before: a cart road up the hill (northwest), to Hill Farm")),
        "{bram:#?}"
    );
    assert!(
        bram.iter().any(|t| t
            .starts_with("You notice a gap in the hedge to the west, onto the green.")
            && t.contains("to Village Green")),
        "{bram:#?}"
    );
}
