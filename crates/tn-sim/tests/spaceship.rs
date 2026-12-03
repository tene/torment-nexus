//! The spaceship scenario (worlds/spaceship.toml), scripted end to end on the
//! fast path: Sol crawls into the duct and finds the stowaway, while the
//! captain hands Vesna the command key and she takes the bridge, which earns
//! her quest objective and ends the scenario.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, MetaEvent};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind, StopReason};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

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

fn go(exits: &[&str]) -> Vec<Intent> {
    exits
        .iter()
        .map(|e| Intent::Move { exit: (*e).into() })
        .collect()
}

#[tokio::test]
async fn the_stowaway_is_found_and_the_bridge_is_taken() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(include_str!("../../../worlds/spaceship.toml")).unwrap();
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
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "sol".into(),
        Arc::new(ScriptedMind::new(
            go(&["spine_galley_back", "spine_ring", "ring_hold", "duct_hold"])
                .into_iter()
                .chain([Intent::Look { at: None }]),
        )),
    );
    minds.insert(
        "vesna".into(),
        Arc::new(ScriptedMind::new(
            go(&["spine_quarters"])
                .into_iter()
                // For the key, then a while longer with the captain.
                .chain([
                    Intent::Wait {
                        duration: tn_core::WorldDuration::secs(30),
                        until: tn_core::WaitUntil::Disturbed,
                    },
                    Intent::Wait {
                        duration: tn_core::WorldDuration::minutes(3),
                        until: tn_core::WaitUntil::Disturbed,
                    },
                ])
                .chain(go(&["spine_quarters_back", "spine_bridge"])),
        )),
    );
    minds.insert(
        "ortiz".into(),
        Arc::new(ScriptedMind::new([
            // Until Vesna comes in.
            Intent::Wait {
                duration: tn_core::WorldDuration::minutes(5),
                until: tn_core::WaitUntil::Anything,
            },
            Intent::Give {
                item: "command_key".into(),
                to: "vesna".into(),
            },
        ])),
    );
    minds.insert("imani".into(), Arc::new(ScriptedMind::new([])));
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    let mut engine = Engine::new(
        store.clone(),
        branch.id,
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(40),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    let stop = engine.run().await.unwrap();
    assert!(
        matches!(&stop, StopReason::ScenarioEnd(why) if why.contains("Vesna holds the bridge")),
        "{stop:?}"
    );

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let vesna = state.get(&"vesna".into()).unwrap();
    assert_eq!(vesna.props["quests"]["mutiny"]["complete"], json!(true));
    assert_eq!(vesna.props["xp"], json!(150), "objective and quest");
    let pip = state.get(&"pip".into()).unwrap();
    assert_eq!(pip.props["revealed_to"], json!(["sol"]));

    // Sol, in the duct, sees a stranger; the others were told about the bridge.
    let sol = store
        .perspective(branch.id, "sol".into(), None)
        .await
        .unwrap();
    let seen: Vec<String> = sol
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        seen.iter().any(|t| t.contains("a thin teenager")),
        "{seen:?}"
    );
    let told: Vec<(EntityId, String)> = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Meta(MetaEvent::Whisper { to, text }) => Some((to, text)),
            _ => None,
        })
        .collect();
    assert!(
        told.iter()
            .any(|(to, t)| to.as_str() == "imani" && t.contains("bridge has been locked")),
        "{told:?}"
    );
}
