//! Calling someone into being: a holodeck user asks the computer for a
//! fencing master, who appears as a real character, speaks for himself,
//! obeys her, and fades when the program's time runs out. The world's limit
//! on summons holds.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EntityKind, Intent, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Growth, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Holodeck"
needs = false
summons = 1

[[location]]
id = "holodeck"
name = "Holodeck Two"
description = "A black room ruled in yellow lines."

[[character]]
id = "ada"
name = "Ada"
in = "holodeck"
description = "An ensign in a blue uniform."
sheet = "You have holodeck access."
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
async fn a_hologram_is_summoned_and_fades() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let text = format!("{:?}", req.system);
        assert!(text.contains("at most 1 summoned at once"), "{text}");
        let master = |name: &str| {
            json!({"name": name, "description": "A lean man in a fencing jacket, foil in hand.",
                "sheet": "You are a hologram, a master of the foil.", "goals": "You want to teach.",
                "serves": "ada", "lasts_seconds": 1200, "bound_to_place": true})
        };
        Ok(MockBackend::tool_call(
            "resolve",
            json!({
                "outcomes": [{"actor": "ada", "result": "success",
                    "actor_text": "The computer chirps, and a fencing master shimmers into being.",
                    "public_text": "A fencing master shimmers into being.", "duration_seconds": 5}],
                // One too many: the world allows one at a time.
                "summon": [master("Maestro Ricci"), master("Maestro Bruni")]
            }),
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
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "ada".into(),
        Arc::new(ScriptedMind::new(vec![
            Intent::Act {
                description: "Computer, give me a fencing master.".into(),
            },
            Intent::Wait {
                duration: WorldDuration::hours(1),
                until: WaitUntil::Anything,
            },
            Intent::Wait {
                duration: WorldDuration::hours(1),
                until: WaitUntil::Anything,
            },
        ])),
    );
    let resolver = Resolver::new(
        gw.clone(),
        String::new(),
        String::new(),
        CallContext::default(),
    )
    .with_mechanics(&wf);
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
    .unwrap()
    .with_growth(Growth {
        builder: Worldbuilder::new(gw, String::new(), String::new(), CallContext::default()),
        mind_for: Box::new(|e| {
            assert!(
                e.prop_str("sheet")
                    .is_some_and(|s| s.contains("You serve Ada [ada]")
                        && s.contains("You cannot exist outside Holodeck Two")),
                "{:?}",
                e.props
            );
            Arc::new(ScriptedMind::new([Intent::Say {
                text: "En garde!".into(),
                to: None,
                volume: Default::default(),
            }])) as Arc<dyn Mind>
        }),
        cartographer: None,
    });

    // Mid-run: the master is real, knows Ada, and serves her.
    for _ in 0..3 {
        e.step().await.unwrap();
    }
    let (_, state) = store.head_state(branch.id).await.unwrap();
    let summoned: Vec<_> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && e.id.as_str() != "ada")
        .collect();
    assert_eq!(summoned.len(), 1, "the limit holds: {summoned:?}");
    let m = summoned[0];
    assert_eq!(m.name, "Maestro Ricci");
    assert_eq!(m.prop_str("serves"), Some("ada"));
    assert!(tn_sim::recognize::knows(&state, &"ada".into(), &m.id));

    e.run().await.unwrap();
    let ada: Vec<String> = store
        .perspective(branch.id, "ada".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        ada.iter()
            .any(|t| t.contains("Maestro Ricci says: \"En garde!\"")),
        "{ada:#?}"
    );
    assert!(
        ada.iter().any(|t| t == "Maestro Ricci fades away."),
        "{ada:#?}"
    );
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Character)
            .count(),
        1,
        "only Ada is left"
    );
}
