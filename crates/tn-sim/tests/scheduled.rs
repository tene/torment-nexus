//! The referee sets something to happen later; when the time comes, whoever is
//! there perceives it, and someone waiting for anything wakes for it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, WaitUntil, WorldDuration, WorldTime};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Belfry"

[[location]]
id = "yard"
name = "The Yard"
description = "A church yard."

[[character]]
id = "ash"
name = "Ash"
in = "yard"
description = "A lean stranger."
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
async fn later_consequences_happen_on_time() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_| {
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "ash", "result": "success",
                    "actor_text": "You pull the bell rope; it sets the clockwork going.",
                    "public_text": "Ash pulls a rope.", "duration_seconds": 5}],
                "later": [{"after_seconds": 600, "text": "The church bell rings out over the yard."}]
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
            Intent::Act {
                description: "pull the bell rope".into(),
            },
            Intent::Wait {
                duration: WorldDuration::minutes(60),
                until: WaitUntil::Anything,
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
            max_beats: Some(4),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();

    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    let rang = events
        .iter()
        .find(|ev| matches!(&ev.kind, EventKind::Outcome { summary, .. } if summary.contains("bell rings")))
        .expect("the bell rang");
    let pulled = events
        .iter()
        .find(|ev| matches!(&ev.kind, EventKind::Outcome { summary, .. } if summary.contains("pull the bell rope")))
        .unwrap();
    assert_eq!(
        rang.world_time,
        WorldTime(pulled.world_time.millis() + 600_000),
        "ten minutes after the ruling"
    );
    let p = store
        .perspective(branch.id, "ash".into(), None)
        .await
        .unwrap();
    let heard: Vec<String> = p
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        heard.iter().any(|t| t.contains("bell rings out")),
        "{heard:?}"
    );
    // Nothing is left scheduled.
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert!(tn_sim::engine::scheduled(state.get(&"yard".into()).unwrap()).is_empty());
    // Ash, waiting for anything, woke for it: their next turn is right after.
    let next_intent = events
        .iter()
        .filter(|ev| ev.actor.as_ref().map(|a| a.as_str()) == Some("ash"))
        .filter(|ev| matches!(ev.kind, EventKind::Intent(_)))
        .map(|ev| ev.world_time)
        .collect::<Vec<_>>();
    assert!(
        next_intent
            .iter()
            .any(|t| *t >= rang.world_time && t.millis() <= rang.world_time.millis() + 60_000),
        "woke within a minute: {next_intent:?} vs {:?}",
        rang.world_time
    );
}
