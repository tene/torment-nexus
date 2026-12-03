//! Factions (design §12.1): a faction takes turns on its own clock, reads what
//! its members perceived as reports, keeps a private plan, and acts offscreen:
//! lore at places and regions, word to its members, and a new person on the
//! road. Anything naming places or members that don't exist is dropped.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, Volume, WorldDuration};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::factions::Factions;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Vale"
faction_hours = 1

[[region]]
id = "vale"
name = "The Vale"
summary = "A farming valley."

[[location]]
id = "village"
name = "The Village"
description = "A cluster of cottages."
region = "vale"

[[location]]
id = "road"
name = "The North Road"
description = "A muddy road out of the valley."
region = "vale"

[[exit]]
id = "village_road"
from = "village"
to = "road"
name = "the north road"
back = "the way back to the village"

[[character]]
id = "tobin"
name = "Tobin Hale"
in = "village"
knows = ["mara"]
description = "A broad man."

[[character]]
id = "mara"
name = "Mara Venn"
in = "village"
knows = ["tobin"]
description = "A wiry woman."

[[faction]]
id = "guild"
name = "The Merchants' Guild"
description = "Traders who run the valley's markets."
goals = "Control the toll road."
resources = "Money, a few hired men."
plan = "Watch the road."
members = ["tobin"]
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
async fn a_faction_acts_offscreen_on_its_own_clock() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["faction_turn"]);
        let mut asked = seen.lock().unwrap();
        asked.push(format!("{:?}", req.messages));
        let n = asked.len();
        Ok(MockBackend::tool_call(
            "faction_turn",
            json!({
                "plan": format!("Plan {n}: raise the toll, then lean on the stranger."),
                "events": [
                    {"summary": "The Guild raised the road toll to two silver.", "where": "road"},
                    {"summary": "Guild criers spread word of bandits.", "where": "vale"},
                    {"summary": "Something happens nowhere.", "where": "atlantis"}
                ],
                "orders": [
                    {"member": "tobin", "text": "Keep an eye on the woman."},
                    {"member": "mara", "text": "Not a member."}
                ],
                "spawn": [{"name": "Pell", "description": "A thin courier in a Guild sash.",
                           "goals": "You carry the Guild's new toll notice.", "location": "road"}]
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
    let wait = |m| Intent::Wait {
        duration: WorldDuration::minutes(m),
        until: tn_core::WaitUntil::Disturbed,
    };
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert(
        "mara".into(),
        Arc::new(ScriptedMind::new([
            Intent::Say {
                text: "Lovely morning for a walk north.".into(),
                to: None,
                volume: Volume::Normal,
            },
            wait(50),
            wait(50),
        ])),
    );
    minds.insert(
        "tobin".into(),
        Arc::new(ScriptedMind::new([wait(50), wait(50), wait(50)])),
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
            max_beats: Some(6),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_factions(Factions::new(
        gw,
        String::new(),
        String::new(),
        CallContext::default(),
    ));
    e.run().await.unwrap();

    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "once at the start, once an hour later");
    assert!(asked[0].contains("Watch the road."), "{}", asked[0]);
    // The second turn hears what Tobin heard, and remembers what it did.
    assert!(
        asked[1].contains("Tobin Hale: Mara Venn says: \\\"Lovely morning"),
        "{}",
        asked[1]
    );
    assert!(asked[1].contains("raised the road toll"), "{}", asked[1]);
    assert!(
        !asked[1].contains("Tobin Hale: Word from"),
        "its own word isn't news"
    );
    assert!(asked[1].contains("Plan 1:"), "{}", asked[1]);

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let guild = state.get(&"guild".into()).unwrap();
    assert!(guild.prop_str("plan").unwrap().starts_with("Plan 2:"));
    let pell = state
        .entities
        .values()
        .find(|e| e.name == "Pell")
        .expect("Pell is on the road");
    assert_eq!(pell.container, Some("road".into()));

    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    let lore: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::LoreFact(l) => Some(l.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(lore.len(), 6, "two turns, two real places each");
    assert_eq!(lore[0].location, Some("road".into()));
    assert_eq!(lore[0].region, Some("vale".into()));
    assert_eq!(lore[1].location, None);
    assert_eq!(lore[1].region, Some("vale".into()));
    assert!(lore[0].tags.contains(&"offscreen".to_string()));

    let tobin = store
        .perspective(branch.id, "tobin".into(), None)
        .await
        .unwrap();
    let heard: Vec<String> = tobin
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        heard
            .iter()
            .any(|t| t == "Word from The Merchants' Guild: Keep an eye on the woman."),
        "{heard:?}"
    );
    let mara = store
        .perspective(branch.id, "mara".into(), None)
        .await
        .unwrap();
    assert!(
        !mara
            .perceptions(0)
            .await
            .unwrap()
            .iter()
            .any(|p| p.text.contains("Word from")),
        "only members get word"
    );
}
