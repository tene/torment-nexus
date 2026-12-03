//! Exploring a growing world: walking an unexplored track builds the place at
//! its end (merging another track that leads there too), the traveller arrives
//! and sees it, the people made with it get minds and act, and the
//! worldbuilder's facts are kept. A place that can't be built turns them back.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind, ExitTarget, Intent};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::engine::Growth;
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Vale"

[[region]]
id = "vale"
name = "The Vale"
summary = "A green farming valley ringed by hills."

[[location]]
id = "green"
name = "Village Green"
region = "vale"
description = "A village green."

[[location]]
id = "mill"
name = "The Mill"
region = "vale"
description = "A creaking watermill."

[[exit]]
id = "lane"
from = "green"
to = "mill"
name = "the mill lane"
direction = "east"
travel_secs = 100
back = "the lane to the green"
back_direction = "west"

[[exit]]
id = "north_track"
from = "green"
name = "a muddy track"
direction = "north"
hint = "a muddy track toward the hills"
travel_secs = 300

[[exit]]
id = "mill_path"
from = "mill"
name = "a path along the stream"
direction = "northwest"
hint = "a path following the stream up toward the hills"
travel_secs = 300

[[character]]
id = "ivy"
name = "Ivy Quill"
in = "green"
description = "A thin woman."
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

async fn engine(
    store: &Store,
    wf: &WorldFile,
    branch: tn_core::BranchId,
    script: Vec<Intent>,
    handler: impl Fn(&tn_llm::CompletionRequest) -> Result<tn_llm::CompletionResponse, tn_llm::LlmError>
    + Send
    + Sync
    + 'static,
) -> Engine {
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", handler));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert("ivy".into(), Arc::new(ScriptedMind::new(script)));
    let resolver = Resolver::new(
        gw.clone(),
        String::new(),
        String::new(),
        CallContext::default(),
    );
    Engine::new(
        store.clone(),
        branch,
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(8),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_growth(Growth {
        builder: Worldbuilder::new(gw, String::new(), String::new(), CallContext::default()),
        mind_for: Box::new(|_| {
            Arc::new(ScriptedMind::new([Intent::Say {
                text: "Who goes there?".into(),
                to: None,
                volume: Default::default(),
            }])) as Arc<dyn Mind>
        }),
        cartographer: None,
    })
}

fn go_north() -> Vec<Intent> {
    vec![
        Intent::Move {
            exit: "north_track".into(),
        },
        Intent::Look { at: None },
    ]
}

#[tokio::test]
async fn walking_into_the_unknown_builds_a_place() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mut e = engine(&store, &wf, branch.id, go_north(), |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        if tools == ["plan_place"] {
            let text = format!("{:?}", req.messages);
            assert!(text.contains("[mill_path]"), "the plan sees the other track");
            return Ok(MockBackend::tool_call(
                "plan_place",
                json!({"name": "Hill Farm", "gist": "Where the track and the stream path meet.",
                       "region": "vale", "back_name": "the track down to the green", "back_direction": "south",
                       "same_as_stubs": ["mill_path"],
                       "new_stubs": [{"name": "a sheep path", "direction": "north", "hint": "up onto the moor"}]}),
            ));
        }
        if tools == ["describe_place"] {
            // A fresh conversation that is handed the plan: replaying the plan
            // reply (and its thinking) under a new tool list is rejected by the API.
            assert_eq!(req.messages.len(), 1, "{:?}", req.messages);
            assert!(format!("{:?}", req.messages).contains("Hill Farm"));
            return Ok(MockBackend::tool_call(
                "describe_place",
                json!({"description": "A stone farmhouse with a muddy yard.",
                       "items": [{"name": "a milk churn", "description": "Dented."}],
                       "people": [{"name": "Old Wenna", "looks": "a weathered farmer", "description": "A weathered farmer.",
                                   "sheet": "Tough.", "goals": "You want rain."}],
                       "facts": ["Wenna has farmed here forty years."]}),
            ));
        }
        panic!("unexpected request {tools:?}")
    })
    .await;
    e.run().await.unwrap();

    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.location_of(&"ivy".into()),
        Some(&EntityId::from("hill_farm"))
    );
    assert_eq!(
        state.get(&"mill_path".into()).unwrap().target,
        Some(ExitTarget::Location {
            id: "hill_farm".into()
        })
    );
    assert!(state.get(&"old_wenna".into()).is_some());
    let ivy: Vec<String> = store
        .perspective(branch.id, "ivy".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    let arrival = ivy.iter().find(|t| t.starts_with("You arrive.")).unwrap();
    assert!(
        arrival.contains("Hill Farm [hill_farm]") && arrival.contains("muddy yard"),
        "{arrival}"
    );
    assert!(
        arrival.contains("a sheep path (north), unexplored"),
        "{arrival}"
    );
    assert!(arrival.contains("weathered farmer"), "{arrival}");
    // Wenna got a mind and spoke.
    assert!(
        ivy.iter().any(|t| t.contains("says: \"Who goes there?\"")),
        "{ivy:#?}"
    );
    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind,
        EventKind::LoreFact(f) if f.text.contains("forty years") && f.location == Some("hill_farm".into()))));
}

#[tokio::test]
async fn a_place_that_cannot_be_built_turns_the_traveller_back() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mut e = engine(&store, &wf, branch.id, go_north(), |_| {
        Ok(MockBackend::tool_call("plan_place", json!({"name": ""})))
    })
    .await;
    e.run().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.location_of(&"ivy".into()),
        Some(&EntityId::from("green"))
    );
    assert!(matches!(
        state.get(&"north_track".into()).unwrap().target,
        Some(ExitTarget::Stub { .. })
    ));
}
