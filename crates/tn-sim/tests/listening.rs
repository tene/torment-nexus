//! Speaking to the world: a holodeck that obeys spoken commands, plain
//! conversation that never bothers the referee, and words addressed to the
//! world itself somewhere nothing is known to listen.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{EntityId, Intent, Volume, WaitUntil, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Starship"
needs = false

[[location]]
id = "holodeck"
name = "Holodeck Two"
description = "A black room ruled in yellow lines."
props = { listens = "the holodeck computer, which runs programs on spoken command" }

[[location]]
id = "corridor"
name = "The Corridor"
description = "A curved corridor."

[[exit]]
id = "door"
from = "corridor"
to = "holodeck"
name = "the holodeck doors"
back = "the corridor doors"

[[character]]
id = "ada"
name = "Ada"
in = "holodeck"
description = "An engineer."
knows = ["bo", "cy"]

[[character]]
id = "cy"
name = "Cy"
in = "holodeck"
description = "A lieutenant."
knows = ["ada"]

[[character]]
id = "bo"
name = "Bo"
in = "corridor"
description = "A cadet."
knows = ["ada"]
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

fn say(text: &str, to: Option<&str>) -> Intent {
    Intent::Say {
        text: text.into(),
        to: to.map(Into::into),
        volume: Volume::Normal,
    }
}

#[tokio::test]
async fn the_world_hears_spoken_commands() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = asked.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let text = format!("{:?}", req.messages);
        seen.lock().unwrap().push(text.clone());
        Ok(MockBackend::tool_call(
            "resolve",
            if text.contains("Ada [ada]") {
                json!({"outcomes": [{"actor": "ada", "result": "success",
                    "actor_text": "The computer chirps. A fencing salle shimmers into being around you.",
                    "public_text": "A fencing salle shimmers into being.", "duration_seconds": 3,
                    "state_changes": [{"op": "set_prop", "entity": "holodeck", "key": "program", "value": "fencing salle"}]}]})
            } else {
                // Nothing answers Bo.
                json!({"outcomes": [{"actor": "bo", "result": "failure",
                    "actor_text": "", "public_text": "", "duration_seconds": 1}]})
            },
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
    let wait = Intent::Wait {
        duration: WorldDuration::minutes(30),
        until: WaitUntil::Disturbed,
    };
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "ada".into(),
        Arc::new(ScriptedMind::new(vec![
            // Talk to someone here is just talk, even on the holodeck.
            say("Ready to spar, Cy?", Some("cy")),
            say("Computer, run the fencing salle program.", None),
            wait.clone(),
        ])),
    );
    minds.insert("cy".into(), Arc::new(ScriptedMind::new(vec![wait.clone()])));
    minds.insert(
        "bo".into(),
        Arc::new(ScriptedMind::new(vec![
            wait.clone(),
            // Plain talk nobody but people hear.
            say("Anyone about?", None),
            say("Is anyone listening?", Some("world")),
            wait,
        ])),
    );
    let resolver =
        Resolver::new(gw, String::new(), String::new(), CallContext::default()).with_mechanics(&wf);
    let mut e = Engine::new(
        store.clone(),
        branch.id,
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(40),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    e.run().await.unwrap();

    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:#?}");
    assert!(
        asked[0].contains("heard by Holodeck Two [holodeck] (the holodeck computer"),
        "{}",
        asked[0]
    );
    assert!(
        asked[1].contains("say to world: \\\"Is anyone listening?\\\""),
        "{}",
        asked[1]
    );
    assert!(asked[1].contains("the world itself"), "{}", asked[1]);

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
        ada.iter().any(|t| t.contains("fencing salle shimmers")),
        "{ada:#?}"
    );
    let (_, state) = store.head_state(branch.id).await.unwrap();
    assert_eq!(
        state.get(&"holodeck".into()).unwrap().props.get("program"),
        Some(&json!("fencing salle"))
    );
    let bo: Vec<String> = store
        .perspective(branch.id, "bo".into(), None)
        .await
        .unwrap()
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        !bo.iter().any(|t| t.contains("nothing comes of it")),
        "silence when nothing answers: {bo:#?}"
    );
    // Unanswered words leave nothing in the log beyond the speech.
    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    let outcomes: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            tn_core::EventKind::Outcome { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !outcomes.iter().any(|o| o.contains("heard by")),
        "{outcomes:#?}"
    );
    assert!(
        outcomes.iter().any(
            |o| o.starts_with("What listens answers Ada [ada] (success): The computer chirps.")
        ),
        "{outcomes:#?}"
    );
}
