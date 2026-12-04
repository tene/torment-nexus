//! Where people stand in a room: arriving by the door, moving to the bar,
//! crossing to take a mug and to hand it over, and catching a whisper only
//! when close enough.

use std::collections::BTreeMap;
use std::sync::Arc;

use tn_core::{EntityId, Intent, Volume, WaitUntil, WorldDuration};
use tn_llm::{CallContext, Gateway, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind};
use tn_store::Store;
use tn_world::WorldFile;

const WORLD: &str = r#"
[world]
name = "Inn"
needs = false

[[location]]
id = "street"
name = "The Street"
description = "A wet street."

[[location]]
id = "inn"
name = "The Inn"
description = "A low taproom."
spots = ["at the bar", "by the hearth", "in the corner booth"]

[[exit]]
id = "door"
from = "street"
to = "inn"
name = "the inn door"
back = "the street door"
props = {}

[[item]]
id = "mug"
name = "a pewter mug"
description = "Dented."
in = "inn"
props = { spot = "by the hearth" }

[[character]]
id = "mara"
name = "Mara"
in = "street"
description = "A courier."
knows = ["hal", "ivy", "wren"]

[[character]]
id = "hal"
name = "Hal"
in = "inn"
description = "The innkeeper."
props = { spot = "at the bar" }
knows = ["mara", "ivy", "wren"]

[[character]]
id = "wren"
name = "Wren"
in = "inn"
description = "A fence."
props = { spot = "in the corner booth" }
knows = ["mara", "ivy", "hal"]

[[character]]
id = "ivy"
name = "Ivy"
in = "inn"
description = "A cutpurse."
props = { spot = "in the corner booth" }
knows = ["mara", "hal", "wren"]
"#;

#[tokio::test]
async fn standing_close_matters() {
    let store = Store::open_in_memory().await.unwrap();
    let mut wf = WorldFile::parse(WORLD).unwrap();
    // The way back into the street opens by the door.
    wf.exits[0]
        .props
        .insert("spot".into(), "by the door".into());
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    // The street door (inn side) is where Mara will come in.
    let (_, state) = store.head_state(branch.id).await.unwrap();
    let back = state
        .contents(&"inn".into())
        .find(|e| e.name == "the street door")
        .unwrap()
        .id
        .clone();
    store
        .append(
            branch.id,
            tn_core::EventDraft::new(
                wf.start_time(),
                tn_core::EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                    entity: back,
                    key: "spot".into(),
                    value: serde_json::json!("by the door"),
                }]),
                tn_core::Visibility::System,
            ),
            vec![],
        )
        .await
        .unwrap();

    let cfg: LlmConfig = toml::from_str(
        r#"
[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#,
    )
    .unwrap();
    let gw = Arc::new(
        Gateway::with_backends(&cfg, Default::default(), Arc::new(MemorySink::default()))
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
            Intent::Move {
                exit: "door".into(),
            },
            Intent::Look { at: None },
            Intent::Approach {
                to: "the bar".into(),
            },
            Intent::Take {
                item: "a pewter mug".into(),
            },
            Intent::Give {
                item: "a pewter mug".into(),
                to: "Wren".into(),
            },
            wait(30),
        ])),
    );
    minds.insert(
        "wren".into(),
        Arc::new(ScriptedMind::new(vec![
            wait(1),
            Intent::Say {
                text: "The vault opens at midnight.".into(),
                to: Some("ivy".into()),
                volume: Volume::Whisper,
            },
            wait(30),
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
            max_beats: Some(12),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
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
    let arrived = mara
        .iter()
        .find(|t| t.starts_with("You arrive."))
        .unwrap_or_else(|| panic!("{mara:#?}"));
    assert!(arrived.contains("You are by the door."), "{arrived}");
    assert!(arrived.contains("Hal [hal] (at the bar)"), "{arrived}");
    assert!(
        arrived.contains("a pewter mug [mug] (by the hearth)"),
        "{arrived}"
    );
    assert!(
        mara.iter()
            .any(|t| t == "You move, and are now at the bar."),
        "{mara:#?}"
    );
    assert!(
        mara.iter()
            .any(|t| t.contains("You cross the room (by the hearth) and take a pewter mug.")),
        "{mara:#?}"
    );

    // Ivy is whispered to; Hal at the bar only sees it; nobody else close by.
    let hal = seen("hal").await;
    assert!(
        hal.iter().any(|t| t == "Wren whispers something to Ivy."),
        "{hal:#?}"
    );
    assert!(!hal.iter().any(|t| t.contains("midnight")), "{hal:#?}");

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let spot = |id: &str| {
        state
            .get(&id.into())
            .and_then(|e| e.prop_str("spot"))
            .map(str::to_owned)
    };
    // Handing Wren the mug took Mara over to the booth.
    assert_eq!(
        state.get(&"mug".into()).unwrap().container,
        Some("wren".into())
    );
    assert_eq!(spot("mara").as_deref(), Some("in the corner booth"));
    assert_eq!(spot("mug"), None, "carried things are nowhere in the room");
}
