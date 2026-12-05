//! Temporary conditions: the referee gets Mara drunk for an hour and puts
//! her under Wren's control until Wren leaves. She feels both, others see
//! her swaying, control ends the moment Wren walks out, and the drink wears
//! off on the clock.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, Intent, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind, conditions};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Bar"
needs = false

[[location]]
id = "bar"
name = "The Bar"
description = "Sticky floors."

[[location]]
id = "street"
name = "The Street"
description = "Rain."

[[exit]]
id = "door"
from = "bar"
to = "street"
name = "the door"
back = "the bar door"

[[character]]
id = "mara"
name = "Mara"
in = "bar"
description = "A courier."
knows = ["wren", "tobin"]

[[character]]
id = "wren"
name = "Wren"
in = "bar"
description = "A puppeteer."
knows = ["mara", "tobin"]

[[character]]
id = "tobin"
name = "Tobin"
in = "bar"
description = "The barman."
knows = ["mara", "wren"]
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
async fn conditions_are_felt_seen_and_wear_off() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_| {
        Ok(MockBackend::tool_call(
            "resolve",
            json!({"outcomes": [{"actor": "mara", "result": "success",
            "actor_text": "You down the spirit. Then a cold presence settles in your limbs.",
            "public_text": "Mara downs a spirit and goes oddly still.", "duration_seconds": 10,
            "conditions": [
                {"name": "drunk", "effect": "clumsy, loud, poor judgement",
                 "looks": "swaying, flushed", "lasts_seconds": 3600},
                {"name": "under Wren's control", "effect": "your body obeys Wren, not you",
                 "ends_when": [{"apart_from": "wren"}],
                 "ends_text": "The cold presence lifts; your limbs are your own again."}
            ]}]}),
        ))
    }));
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let wait = |m| Intent::Wait {
        duration: WorldDuration::minutes(m),
        until: WaitUntil::Disturbed,
    };
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "mara".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "drink the spirit Wren pours".into(),
            },
            Intent::Look { at: None },
            wait(120),
            wait(120),
            wait(120),
        ])),
    );
    minds.insert(
        "wren".into(),
        Arc::new(ScriptedMind::new(vec![
            wait(1),
            Intent::Move {
                exit: "door".into(),
            },
            wait(300),
        ])),
    );
    minds.insert(
        "tobin".into(),
        Arc::new(ScriptedMind::new(vec![
            wait(1),
            Intent::Look { at: None },
            wait(300),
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
            max_beats: Some(30),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    // Right after the drink: she feels it in her scene, Tobin sees it.
    for _ in 0..3 {
        e.step().await.unwrap();
    }
    let (_, mid) = store.head_state(branch.id).await.unwrap();
    let scene = tn_sim::describe::surroundings(&mid, &"mara".into());
    assert!(
        scene.contains("You are under: drunk (clumsy, loud, poor judgement); under Wren's control"),
        "{scene}"
    );
    let tobin_sees = tn_sim::describe::look_around(&mid, &"tobin".into());
    assert!(
        tobin_sees.contains("Mara [mara] (swaying, flushed)"),
        "{tobin_sees}"
    );
    e.run().await.unwrap();

    let seen = |who: &'static str| {
        let store = store.clone();
        async move {
            store
                .perspective(branch.id, who.into(), None)
                .await
                .unwrap()
                .perceptions(0)
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.text)
                .collect::<Vec<String>>()
        }
    };
    let mara = seen("mara").await;
    let has = |s: &str| mara.iter().any(|t| t.contains(s));
    assert!(has("your limbs are your own again"), "{mara:#?}");
    assert!(has("You are no longer drunk."), "{mara:#?}");
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert!(conditions::of(state.get(&"mara".into()).unwrap()).is_empty());
}
