//! The director (design §12.2): at the world's intensity it looks at the
//! whole world every so often and pulls the human's levers (an event at a
//! place, a whisper, a new character, a quest, a goal), each recorded as a
//! Meta event from the director. Its notes carry over to its next look.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, MetaEvent, Source, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::director::Director;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Vale"
director = "heavy"

[[location]]
id = "village"
name = "The Village"
description = "A cluster of cottages."

[[character]]
id = "tobin"
name = "Tobin Hale"
in = "village"
knows = ["mara"]
description = "A broad man."
goals = "Keep the peace."

[[character]]
id = "mara"
name = "Mara Venn"
in = "village"
knows = ["tobin"]
description = "A wiry woman."
goals = "Get through the valley."

[[watcher]]
id = "found_it"
description = "Found the lost ledger"
judge = "Did they find the lost ledger?"
who = "any"
xp = 10

[[quest]]
id = "ledger"
title = "The lost ledger"
description = "Someone has stolen the toll ledger."
objectives = ["found_it"]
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
async fn the_director_pulls_levers_on_its_schedule() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["direct"]);
        let mut asked = seen.lock().unwrap();
        asked.push(format!("{:?}", req.messages));
        Ok(MockBackend::tool_call(
            "direct",
            if asked.len() == 1 {
                json!({"notes": "Too quiet. Bring in trouble.", "actions": [
                    {"kind": "inject", "location": "village", "text": "Thunder rolls down the valley; the first fat drops of rain fall."},
                    {"kind": "whisper", "to": "mara", "text": "You remember: the ledger was in your pack once."},
                    {"kind": "create_character", "name": "Sela Crane", "description": "A soaked woman in a toll-keeper's coat.",
                     "goals": "You want the ledger back and you think Mara has it.", "location": "village"},
                    {"kind": "inject", "location": "village", "text": "Over the limit, never happens."}
                ]})
            } else {
                json!({"notes": "Sela is here; now give Tobin a reason.", "actions": [
                    {"kind": "offer_quest", "to": "tobin", "quest": "ledger"},
                    {"kind": "add_goal", "to": "mara", "goal": "You'd rather nobody learns about the ledger."},
                    {"kind": "inject", "location": "atlantis", "text": "Nowhere."}
                ]})
            },
        ))
    }));
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let wait = || Intent::Wait {
        duration: WorldDuration::minutes(40),
        until: tn_core::WaitUntil::Disturbed,
    };
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "mara".into(),
        Arc::new(ScriptedMind::new((0..6).map(|_| wait()))),
    );
    minds.insert(
        "tobin".into(),
        Arc::new(ScriptedMind::new((0..6).map(|_| wait()))),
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
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(7),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_director(Director::new(
        gw,
        String::new(),
        String::new(),
        CallContext::default(),
    ));
    e.run().await.unwrap();

    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "an hour in, and an hour after that");
    assert!(
        asked[0].contains("Mara Venn [mara], at The Village"),
        "{}",
        asked[0]
    );
    assert!(asked[0].contains("ledger: The lost ledger"), "{}", asked[0]);
    assert!(
        asked[1].contains("Too quiet. Bring in trouble."),
        "{}",
        asked[1]
    );
    assert!(asked[1].contains("Sela Crane"), "{}", asked[1]);

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let sela = state
        .entities
        .values()
        .find(|e| e.name == "Sela Crane")
        .unwrap();
    assert_eq!(sela.container, Some("village".into()));
    let tobin = state.get(&"tobin".into()).unwrap();
    assert!(tobin.props["quests"].get("ledger").is_some());
    let mara = state.get(&"mara".into()).unwrap();
    assert!(
        mara.prop_str("goals")
            .unwrap()
            .ends_with("You'd rather nobody learns about the ledger.")
    );

    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    let notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match (&e.source, &e.kind) {
            (Source::Director { .. }, EventKind::Meta(MetaEvent::Inject { note })) => {
                Some(note.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 5, "{notes:?}");
    assert!(notes[0].starts_with("Director at The Village: Thunder"));
    let whispers: Vec<&str> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Meta(MetaEvent::Whisper { text, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(whispers.contains(&"You remember: the ledger was in your pack once."));
    assert!(
        whispers
            .iter()
            .any(|w| w.starts_with("New quest: The lost ledger."))
    );

    // Everyone in the village saw the storm.
    let tobin = store
        .perspective(branch.id, "tobin".into(), None)
        .await
        .unwrap();
    let saw: Vec<String> = tobin
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        saw.iter().any(|t| t.starts_with("Thunder rolls")),
        "{saw:?}"
    );
}
