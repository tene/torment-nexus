//! Exploring a growing world: walking an unexplored track builds the place at
//! its end (merging another track that leads there too), the traveller arrives
//! and sees it, the people made with it get minds and act, and the
//! worldbuilder's facts are kept, and related facts from elsewhere are found. A place that can't be built turns them back.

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
    // Facts from elsewhere: the one about the hills is found by relevance.
    for text in [
        "Shepherds on the hills fear the old barrow.",
        "The southern port charges a heavy salt tax.",
    ] {
        store
            .append(
                branch.id,
                tn_core::EventDraft::new(
                    wf.start_time(),
                    EventKind::LoreFact(tn_core::LoreFact {
                        text: text.into(),
                        subjects: vec![],
                        location: None,
                        region: None,
                        tags: vec![],
                    }),
                    tn_core::Visibility::Referee,
                ),
                vec![],
            )
            .await
            .unwrap();
    }
    let mut e = engine(&store, &wf, branch.id, go_north(), |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        if tools == ["plan_place"] {
            let text = format!("{:?}", req.messages);
            assert!(text.contains("[mill_path]"), "the plan sees the other track");
            assert!(text.contains("old barrow"), "related lore: {text}");
            assert!(!text.contains("salt tax"), "unrelated lore: {text}");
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

#[tokio::test]
async fn enough_new_facts_rewrite_the_region_summary() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    for i in 0..7 {
        store
            .append(
                branch.id,
                tn_core::EventDraft::new(
                    wf.start_time(),
                    EventKind::LoreFact(tn_core::LoreFact {
                        text: format!("Vale fact {i}."),
                        subjects: vec![],
                        location: None,
                        region: Some("vale".into()),
                        tags: vec![],
                    }),
                    tn_core::Visibility::Referee,
                ),
                vec![],
            )
            .await
            .unwrap();
    }
    // The new place adds the eighth fact, which triggers the fold.
    let mut e = engine(&store, &wf, branch.id, go_north(), |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        match tools.as_slice() {
            ["plan_place"] => Ok(MockBackend::tool_call(
                "plan_place",
                json!({"name": "Hill Farm", "gist": "A farm.", "region": "vale"}),
            )),
            ["describe_place"] => Ok(MockBackend::tool_call(
                "describe_place",
                json!({"description": "A farm.", "facts": ["Hill Farm grows barley."]}),
            )),
            ["update_summary"] => {
                let text = format!("{:?}", req.messages);
                assert!(
                    text.contains("Vale fact 0") && text.contains("Hill Farm grows barley"),
                    "{text}"
                );
                assert!(text.contains("A green farming valley"), "{text}");
                Ok(MockBackend::tool_call(
                    "update_summary",
                    json!({"summary": "A green valley of farms, with barley on the hills."}),
                ))
            }
            other => panic!("unexpected request {other:?}"),
        }
    })
    .await;
    e.run().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    let vale = state.get(&"vale".into()).unwrap();
    assert_eq!(
        vale.prop_str("summary"),
        Some("A green valley of farms, with barley on the hills.")
    );
    assert!(
        vale.props
            .get("folded_seq")
            .and_then(|v| v.as_u64())
            .is_some()
    );
}

#[tokio::test]
async fn the_place_is_built_while_the_traveller_is_on_the_way() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let plans = Arc::new(AtomicUsize::new(0));
    let counted = plans.clone();
    let mut e = engine(&store, &wf, branch.id, go_north(), move |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        match tools.as_slice() {
            ["plan_place"] => {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(MockBackend::tool_call(
                    "plan_place",
                    json!({"name": "Hill Farm", "gist": "A farm."}),
                ))
            }
            ["describe_place"] => Ok(MockBackend::tool_call(
                "describe_place",
                json!({"description": "A farm."}),
            )),
            other => panic!("unexpected request {other:?}"),
        }
    })
    .await;
    // Ivy sets off; the build starts straight away.
    e.step().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.get(&"ivy".into()).unwrap().container,
        Some(EntityId::from("north_track")),
        "still on the way"
    );
    for _ in 0..50 {
        if plans.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(plans.load(Ordering::SeqCst), 1);
    e.run().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.location_of(&"ivy".into()),
        Some(&EntityId::from("hill_farm"))
    );
    assert_eq!(
        plans.load(Ordering::SeqCst),
        1,
        "built once, not again on arrival"
    );
}
