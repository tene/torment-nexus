//! Hidden and invisible characters, end to end: an invisible speaker is an
//! unseen voice, an invisible walker is footsteps, a hidden stowaway stays out of
//! sight until a watcher reveals them, and the referee is told who is hidden.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tn_core::{EntityId, Intent, Volume, WorldDuration};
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
knows = ["bram"]
description = "A thin woman."

[[character]]
id = "bram"
name = "Bram Hale"
in = "deck"
knows = ["ivy"]
description = "A broad sailor."

[[character]]
id = "sam"
name = "Sam Pike"
in = "hold"
description = "A ragged boy."
props = { hidden = true }

[[item]]
id = "ring"
name = "a plain silver ring"
description = "Cold to the touch."
in = "ivy"
props = { makes_invisible = true }

[[watcher]]
id = "found"
description = "Someone climbs into the hold and finds the stowaway."
when = [{ entity = "ivy", at = "hold" }]
effect = "set_prop"
set = { entity = "sam", key = "hidden", value = false }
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

#[tokio::test]
async fn invisible_and_hidden_characters() {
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
    let ivy = ScriptedMind::new([
        Intent::Equip {
            item: "ring".into(),
            slot: "finger".into(),
        },
        Intent::Say {
            text: "Boo.".into(),
            to: None,
            volume: Volume::Normal,
        },
        Intent::Move {
            exit: "hatch".into(),
        },
        Intent::Look { at: None },
        Intent::Look { at: None },
    ]);
    let bram = ScriptedMind::new([Intent::Wait {
        duration: WorldDuration::secs(5),
        until: tn_core::WaitUntil::Disturbed,
    }]);
    let mut minds: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    minds.insert("ivy".into(), Arc::new(ivy));
    minds.insert("bram".into(), Arc::new(bram));
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    let mut engine = Engine::new(
        store.clone(),
        branch.id,
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(12),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    engine.run().await.unwrap();

    let seen = |who: &str| {
        let store = store.clone();
        let who = who.to_owned();
        async move {
            store
                .perspective(branch.id, who.as_str().into(), None)
                .await
                .unwrap()
                .perceptions(0)
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.text)
                .collect::<Vec<_>>()
        }
    };
    let bram = seen("bram").await;
    assert!(
        bram.iter().any(|t| t == "An unseen voice says: \"Boo.\""),
        "{bram:#?}"
    );
    assert!(
        bram.iter()
            .any(|t| t == "You hear footsteps heading toward the hatch."),
        "{bram:#?}"
    );
    assert!(
        !bram.iter().any(|t| t.contains("Ivy Quill leaves")),
        "{bram:#?}"
    );
    let ivy = seen("ivy").await;
    // Ivy arrives to a hold that looks empty, then the watcher reveals Sam.
    let arrived = ivy.iter().find(|t| t.starts_with("You arrive.")).unwrap();
    assert!(!arrived.contains("ragged boy"), "{arrived}");
    assert!(
        ivy.iter().any(|t| t == "You notice a ragged boy here."),
        "{ivy:#?}"
    );
    let last_look = ivy
        .iter()
        .rev()
        .find(|t| t.contains("The Hold [hold]"))
        .unwrap();
    assert!(last_look.contains("ragged boy"), "{last_look}");
    let sam = seen("sam").await;
    assert!(
        sam.iter()
            .any(|t| t == "You hear footsteps arriving from The Deck, but see nobody."),
        "{sam:#?}"
    );
}
