//! Waiting characters wake when something happens: someone waiting for anything
//! wakes when a stranger climbs into the hold; someone waiting until disturbed
//! sleeps through it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tn_core::{EntityId, Intent, WaitUntil, WorldDuration, WorldTime};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Hold"

[[location]]
id = "deck"
name = "The Deck"
description = "An open deck."

[[location]]
id = "hold"
name = "The Hold"
description = "A dark cargo hold."

[[exit]]
id = "hatch"
from = "deck"
to = "hold"
name = "the hatch"
back = "the ladder up"

[[character]]
id = "ivy"
name = "Ivy Quill"
in = "deck"
description = "A thin woman."

[[character]]
id = "sam"
name = "Sam Pike"
in = "hold"
description = "A ragged boy."

[[character]]
id = "tom"
name = "Tom Reed"
in = "hold"
description = "A sleeping sailor."
"#;

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }
max_output_tokens = 1000

[roles]
resolver = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

fn wait(minutes: i64, until: WaitUntil) -> Intent {
    Intent::Wait {
        duration: WorldDuration::minutes(minutes),
        until,
    }
}

#[tokio::test]
async fn waiting_for_anything_wakes_on_an_arrival() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_| {
        panic!("everything here is on the fast path")
    }));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let ivy = Arc::new(ScriptedMind::new([
        Intent::Move {
            exit: "hatch".into(),
        },
        wait(120, WaitUntil::Disturbed),
    ]));
    let sam = Arc::new(ScriptedMind::new([
        wait(60, WaitUntil::Anything),
        wait(120, WaitUntil::Disturbed),
    ]));
    let tom = Arc::new(ScriptedMind::new([
        wait(60, WaitUntil::Disturbed),
        wait(120, WaitUntil::Disturbed),
    ]));
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert("ivy".into(), ivy);
    minds.insert("sam".into(), sam.clone());
    minds.insert("tom".into(), tom.clone());
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    let mut engine = Engine::new(
        store.clone(),
        branch.id,
        wf,
        minds,
        resolver,
        EngineConfig {
            until: Some(WorldTime(30 * 60_000)),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    engine.run().await.unwrap();

    let sam_turns = sam.seen.lock().unwrap().clone();
    assert_eq!(sam_turns.len(), 2, "{sam_turns:#?}");
    assert!(
        sam_turns[1]
            .iter()
            .any(|t| t.contains("arrives from The Deck")),
        "{sam_turns:#?}"
    );
    let tom_turns = tom.seen.lock().unwrap().clone();
    assert_eq!(tom_turns.len(), 1, "slept through it: {tom_turns:#?}");
}
