//! Watchers that reward: reaching a place offers a quest, a judge decides
//! that sparing the bandit was mercy, the reward and the quest's completion
//! land on the character's sheet, they're told out of character, and the quest
//! giver is notified.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind, Intent, MetaEvent};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::watchers::Judge;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Road"

[[location]]
id = "road"
name = "The Road"
description = "A muddy road."

[[location]]
id = "inn"
name = "The Inn"
description = "A roadside inn."

[[exit]]
id = "inn_door"
from = "road"
to = "inn"
name = "the inn door"
travel_secs = 10
back = "the door to the road"

[[character]]
id = "ivy"
name = "Ivy Quill"
in = "road"
description = "A thin woman."
sheet = "A sellsword."

[[character]]
id = "bram"
name = "Bram Cole"
in = "inn"
description = "The innkeeper."
mind = "npc"

[[item]]
id = "token"
name = "a brass token"
description = "Stamped with a sword."
in = "inn"

[[watcher]]
id = "met_bram"
description = "Reached the inn"
when = [{ entity = "ivy", at = "inn" }]
offer = "road_warden"

[[watcher]]
id = "mercy"
description = "Spared a beaten enemy"
who = "any"
judge = "Did they spare an enemy they had beaten?"
xp = 50
achievement = true
notify = ["bram"]
message = "Word reaches you that Ivy spared the bandit."

# No who: whoever holds the token earns it.
[[watcher]]
id = "token_holder"
description = "Holds the warden's token"
when = [{ entity = "token", within = "ivy" }]
xp = 5

[[quest]]
id = "road_warden"
title = "Road Warden"
description = "Keep the road safe, without needless blood."
objectives = ["mercy"]
xp = 100
sheet = "Road Warden: travellers on this road trust you."
give = "token"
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
judge = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

#[tokio::test]
async fn deeds_earn_rewards_and_finish_quests() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(WORLD).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        let text = format!("{:?}", req.messages);
        if tools.contains(&"resolve") {
            return Ok(MockBackend::tool_call(
                "resolve",
                json!({"outcomes": [{"actor": "ivy", "result": "success",
                    "actor_text": "You lower your sword and let the bandit run.",
                    "public_text": "Ivy Quill lets the beaten bandit go.", "duration_seconds": 10}]}),
            ));
        }
        if tools == ["verdicts"] {
            assert!(
                text.contains("lets the beaten bandit go") || text.contains("let the bandit run"),
                "{text}"
            );
            assert!(text.contains("[mercy]"), "{text}");
            return Ok(MockBackend::tool_call(
                "verdicts",
                json!({"fired": [{"watcher": "mercy", "character": "ivy", "why": "She let the bandit go."},
                                  {"watcher": "mercy", "character": "bram", "why": "Not a candidate."}]}),
            ));
        }
        panic!("unexpected request {tools:?}")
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
        "ivy".into(),
        Arc::new(ScriptedMind::new([
            Intent::Move {
                exit: "inn_door".into(),
            },
            Intent::Act {
                description: "spare the beaten bandit".into(),
            },
        ])),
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
        wf.clone(),
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(6),
            judge_every: 3,
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
    .with_judge(Judge::new(gw, CallContext::default()));
    e.run().await.unwrap();

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let ivy = state.get(&"ivy".into()).unwrap();
    assert_eq!(ivy.props["xp"], json!(155), "the token's holder earned too");
    assert_eq!(ivy.props["achievements"], json!(["Spared a beaten enemy"]));
    assert_eq!(ivy.props["quests"]["road_warden"]["complete"], json!(true));
    assert!(
        ivy.prop_str("sheet")
            .unwrap()
            .contains("Road Warden: travellers")
    );
    assert_eq!(
        state.get(&"token".into()).unwrap().container,
        Some(EntityId::from("ivy"))
    );

    let whispers = |who: &'static str| {
        let store = store.clone();
        async move {
            store
                .events(branch.id, &EventQuery::default())
                .await
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::Meta(MetaEvent::Whisper { to, text }) if to.as_str() == who => {
                        Some(text)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        }
    };
    let told = whispers("ivy").await;
    assert!(
        told.iter().any(|t| t.starts_with("New quest: Road Warden")),
        "{told:?}"
    );
    assert!(
        told.iter().any(|t| t.contains("an achievement; 50 XP")),
        "{told:?}"
    );
    assert!(
        told.iter()
            .any(|t| t.starts_with("Quest complete: Road Warden")),
        "{told:?}"
    );
    assert_eq!(
        whispers("bram").await,
        ["Word reaches you that Ivy spared the bandit."]
    );
}
