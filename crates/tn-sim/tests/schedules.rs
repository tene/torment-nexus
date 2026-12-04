//! The world changing by itself: a ship docking at a set time so the airlock
//! opens onto the station instead of vacuum, a daily nudge, something that
//! happens once conditions hold, a referee ruling that locks a door later,
//! and characters keeping track of how they feel about each other.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::BranchId;
use tn_core::{EntityId, ExitTarget, Intent, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, LlmMind, Mind, MindConfig, Resolver, ScriptedMind, relations};
use tn_store::Store;
use tn_world::WorldFile;

const SHIP: &str = r#"
[world]
name = "Ship"
needs = false
start_secs = 25200 # day 1, 07:00

[[location]]
id = "corridor"
name = "The Corridor"
description = "A narrow corridor."

[[location]]
id = "airlock"
name = "The Airlock"
description = "A cramped airlock. Opening the outer door before docking means vacuum."

[[location]]
id = "space"
name = "Open Space"
description = "Vacuum."

[[location]]
id = "station"
name = "The Station Concourse"
description = "A bright concourse."

[[exit]]
id = "inner"
from = "corridor"
to = "airlock"
name = "the airlock hatch"
back = "the corridor hatch"

[[exit]]
id = "outer"
from = "airlock"
to = "space"
name = "the outer door"

[[item]]
id = "badge"
name = "a crew badge"
description = "Laminated."
in = "kai"

[[character]]
id = "kai"
name = "Kai"
in = "airlock"
description = "A deckhand."

[[schedule]]
id = "shift"
daily = "07:30"
tell = [{ who = "kai", text = "Your shift starts now." }]

[[schedule]]
id = "docking"
description = "The ship docks with the station."
at = "day 1, 08:10"
link = [{ exit = "outer", to = "station" }]
set = [{ entity = "airlock", key = "docked", value = true }]
announce = [{ at = "airlock", text = "The docking clamps engage with a clang." }]

[[schedule]]
id = "welcome"
when = [{ entity = "badge", at = "station" }]
announce = [{ at = "station", text = "A chime: welcome aboard." }]
"#;

fn gateway(cfg: &str, handler: Option<Arc<MockBackend>>) -> impl Future<Output = Arc<Gateway>> {
    let cfg: LlmConfig = toml::from_str(cfg).unwrap();
    async move {
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        if let Some(m) = handler {
            backends.insert("mock".into(), m);
        }
        Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        )
    }
}

const BUDGET: &str = r#"
[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

const MOCK: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }

[roles]
resolver = "m"
player = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

async fn seen(store: &Store, branch: BranchId, who: &str) -> Vec<String> {
    store
        .perspective(branch, who.into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect()
}

fn wait(minutes: i64) -> Intent {
    Intent::Wait {
        duration: WorldDuration::minutes(minutes),
        until: WaitUntil::Disturbed,
    }
}

#[tokio::test]
async fn the_ship_docks_on_schedule() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(SHIP).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let gw = gateway(BUDGET, None).await;
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "kai".into(),
        Arc::new(ScriptedMind::new(vec![
            wait(120), // woken by the shift nudge at 07:30
            wait(120), // woken by the clamps at 08:10
            Intent::Move {
                exit: "outer".into(),
            },
            wait(120),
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

    let kai = seen(&store, branch.id, "kai").await;
    let has = |s: &str| kai.iter().any(|t| t.contains(s));
    assert!(has("Your shift starts now."), "{kai:#?}");
    assert!(has("The docking clamps engage with a clang."), "{kai:#?}");
    assert!(has("A chime: welcome aboard."), "{kai:#?}");
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.location_of(&"kai".into()),
        Some(&EntityId::from("station")),
        "{kai:#?}"
    );
    let outer = state.get(&"outer".into()).unwrap();
    assert!(matches!(&outer.target, Some(ExitTarget::Location { id }) if id.as_str() == "station"));
    assert_eq!(
        state.get(&"airlock".into()).unwrap().props.get("docked"),
        Some(&json!(true))
    );
    // The shift nudge came once, the welcome once.
    assert_eq!(
        kai.iter().filter(|t| t.contains("welcome aboard")).count(),
        1
    );
}

const CELL: &str = r#"
[world]
name = "Cell"
needs = false

[[location]]
id = "cell"
name = "The Cell"
description = "Stone walls."

[[location]]
id = "hall"
name = "The Hall"
description = "A hall."

[[exit]]
id = "door"
from = "cell"
to = "hall"
name = "the cell door"

[[character]]
id = "nell"
name = "Nell"
in = "cell"
description = "A prisoner."
"#;

#[tokio::test]
async fn a_ruling_can_change_the_world_later() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(CELL).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_| {
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "nell", "result": "success",
                    "actor_text": "You pull the lever. Somewhere, gears begin to turn.",
                    "public_text": "Nell pulls a lever.", "duration_seconds": 5}],
                "later": [{"after_seconds": 600, "location": "cell",
                    "text": "The cell door grinds shut and its bolt slides home.",
                    "state_changes": [{"op": "set_prop", "entity": "the cell door", "key": "locked", "value": true}]}]
            }),
        ))
    }));
    let gw = gateway(MOCK, Some(mock)).await;
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "nell".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "pull the lever".into(),
            },
            wait(30),
            wait(30),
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
            max_beats: Some(5),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();
    let nell = seen(&store, branch.id, "nell").await;
    assert!(nell.iter().any(|t| t.contains("grinds shut")), "{nell:#?}");
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.get(&"door".into()).unwrap().props.get("locked"),
        Some(&json!(true))
    );
}

const TAVERN: &str = r#"
[world]
name = "Tavern"
needs = false

[[location]]
id = "tavern"
name = "The Tavern"
description = "Smoky."

[[character]]
id = "mara"
name = "Mara"
in = "tavern"
description = "A courier."
knows = ["tobin"]

[[character]]
id = "tobin"
name = "Tobin"
in = "tavern"
description = "The innkeeper."
knows = ["mara"]
"#;

#[tokio::test]
async fn a_character_keeps_track_of_how_they_feel() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(TAVERN).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let later: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen_prompts = later.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let text = serde_json::to_string(&req.messages).unwrap();
        Ok(if text.contains("Noted.") {
            MockBackend::tool_call("wait", json!({"minutes": 30}))
        } else if text.contains("How you feel about people") {
            seen_prompts.lock().unwrap().push(text);
            MockBackend::tool_call("wait", json!({"minutes": 30}))
        } else {
            MockBackend::tool_call(
                "regard",
                json!({"who": "Tobin", "score": -2, "why": "he watered my ale"}),
            )
        })
    }));
    let gw = gateway(MOCK, Some(mock)).await;
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "mara".into(),
        Arc::new(LlmMind::new(
            gw.clone(),
            CallContext::default().actor("mara"),
            MindConfig::player("", ""),
        )),
    );
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    let mut e = Engine::new(
        store.clone(),
        branch.id,
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(3),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        relations::score(&state, &"mara".into(), &"tobin".into()),
        Some(-2)
    );
    let prompts = later.lock().unwrap();
    assert!(
        prompts.first().is_some_and(
            |p| p.contains("Tobin [tobin]: -2 hostile: he watered my ale")
                && p.contains("You decided you feel -2 hostile about Tobin")
        ),
        "{prompts:#?}"
    );
}
