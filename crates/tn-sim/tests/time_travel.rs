//! Time travel (design §4.4): a traveller who dies goes back to the start,
//! the world forks there, and the places explored in the abandoned timeline
//! are kept; a traveller with save points makes one, goes back to it on
//! purpose, and goes back to it on dying; once their returns run out, death
//! is final.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{
    EntityId, EventDraft, EventKind, ExitTarget, Intent, LoreFact, MetaEvent, Props, Source,
    StateOp, Visibility, WorldTime,
};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind, StopReason, timetravel};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

fn world(time_travel: &str) -> String {
    format!(
        r#"
[world]
name = "Wall"

[world.time_travel]
{time_travel}

[[location]]
id = "gate"
name = "The Gate"
description = "A gate in a high wall."

[[exit]]
id = "road"
from = "gate"
name = "the north road"
hint = "a road into the hills"

[[character]]
id = "ash"
name = "Ash"
in = "gate"
description = "A lean stranger."

[[item]]
id = "urn"
name = "a clay urn"
description = "Old and fragile."
in = "gate"
"#
    )
}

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

async fn engine(
    store: &Store,
    branch: tn_core::BranchId,
    wf: WorldFile,
    script: Vec<Intent>,
    beats: u64,
) -> Engine {
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let text = format!("{:?}", req.messages);
        let (public, changes) = if text.contains("leap from the wall") {
            (
                "Ash falls and lies still.",
                json!([{"op": "set_prop", "entity": "ash", "key": "dead", "value": true}]),
            )
        } else if text.contains("smash the urn") {
            (
                "Ash breaks something.",
                json!([{"op": "set_prop", "entity": "urn", "key": "broken", "value": true}]),
            )
        } else {
            panic!("unexpected ruling: {text}")
        };
        Ok(MockBackend::tool_call(
            "resolve",
            json!({"outcomes": [{"actor": "ash", "result": "success", "actor_text": public,
                "public_text": public, "duration_seconds": 5, "state_changes": changes}]}),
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
    minds.insert("ash".into(), Arc::new(ScriptedMind::new(script)));
    let resolver = Resolver::new(gw, String::new(), String::new(), CallContext::default());
    Engine::new(
        store.clone(),
        branch,
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(beats),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap()
}

fn act(what: &str) -> Intent {
    Intent::Act {
        description: what.into(),
    }
}

#[tokio::test]
async fn dying_goes_back_to_the_start_and_keeps_explored_places() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world("on_death = \"start\"")).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    // The worldbuilder made the place up the road in this timeline.
    let t = WorldTime::EPOCH;
    store
        .append(
            branch.id,
            EventDraft::new(
                t,
                EventKind::StateChange(vec![
                    StateOp::Create {
                        id: "mill".into(),
                        kind: tn_core::EntityKind::Location,
                        name: "The Mill".into(),
                        container: None,
                        props: Props::new(),
                    },
                    StateOp::Link {
                        exit: "road".into(),
                        from: "gate".into(),
                        to: ExitTarget::Location { id: "mill".into() },
                    },
                ]),
                Visibility::System,
            )
            .source(Source::Worldbuilder { call: None }),
            vec![],
        )
        .await
        .unwrap();
    store
        .append(
            branch.id,
            EventDraft::new(
                t,
                EventKind::LoreFact(LoreFact {
                    text: "The mill grinds at night.".into(),
                    subjects: vec![],
                    location: Some("mill".into()),
                    region: None,
                    tags: vec!["worldbuilder".into()],
                }),
                Visibility::Referee,
            )
            .source(Source::Worldbuilder { call: None }),
            vec![],
        )
        .await
        .unwrap();

    let mut e = engine(
        &store,
        branch.id,
        wf,
        vec![act("smash the urn"), act("leap from the wall")],
        4,
    )
    .await;
    assert_eq!(e.run().await.unwrap(), StopReason::MaxBeats);
    let now_on = e.branch();
    assert_ne!(now_on, branch.id, "the run moved to a new branch");

    let old = store.branch(branch.id).await.unwrap();
    assert!(old.paused, "the abandoned timeline is paused");
    let (_, old_state) = store.head_state(branch.id).await.unwrap();
    assert!(timetravel::is_dead(old_state.get(&"ash".into()).unwrap()));
    let old_events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    assert!(old_events.iter().any(|ev| matches!(&ev.kind,
        EventKind::Meta(MetaEvent::Comment { text }) if text.contains(&now_on.to_string()))));

    let b = store.branch(now_on).await.unwrap();
    assert_eq!(b.parent, Some(branch.id));
    let (_, state) = store.head_state(now_on).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert!(!timetravel::is_dead(ash));
    assert_eq!(timetravel::returns(ash), 1);
    assert_eq!(state.location_of(&"ash".into()), Some(&"gate".into()));
    // Everything ash did is undone...
    assert!(
        !state
            .get(&"urn".into())
            .unwrap()
            .props
            .contains_key("broken")
    );
    // ...but the mill up the road is still there.
    assert!(state.get(&"mill".into()).is_some());
    assert_eq!(
        state.get(&"road".into()).unwrap().target,
        Some(ExitTarget::Location { id: "mill".into() })
    );
    let events = store.events(now_on, &EventQuery::default()).await.unwrap();
    assert!(events.iter().any(|ev| matches!(&ev.kind,
        EventKind::LoreFact(f) if f.text == "The mill grinds at night.")));
    // Ash remembers dying; nobody else perceived it.
    let p = store.perspective(now_on, "ash".into(), None).await.unwrap();
    let seen: Vec<String> = p
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    let back = seen
        .iter()
        .find(|t| t.starts_with("You died"))
        .expect("told of it");
    assert!(back.contains("Ash falls and lies still."), "{back}");
}

#[tokio::test]
async fn save_points_return_on_purpose_and_on_death_until_returns_run_out() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world(
        "on_death = \"last_save\"\nsaves = 2\nmax_returns = 2",
    ))
    .unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let script = vec![
        Intent::SavePoint {
            label: "at the gate".into(),
        },
        act("smash the urn"),
        Intent::Return {
            save: "save-1".into(),
        },
        act("smash the urn"),
        act("leap from the wall"),
        act("leap from the wall"),
    ];
    let mut e = engine(&store, branch.id, wf, script, 12).await;
    let stop = e.run().await.unwrap();
    assert_eq!(stop, StopReason::NoActors, "dead for good");
    let last = e.branch();
    let (_, state) = store.head_state(last).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert!(timetravel::is_dead(ash), "the third death is final");
    assert_eq!(timetravel::returns(ash), 2);
    let saves = timetravel::saves(ash);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0].label, "at the gate");
    // The urn smashed after the first return was undone by the second.
    assert!(
        !state
            .get(&"urn".into())
            .unwrap()
            .props
            .contains_key("broken")
    );

    // Three branches: the first, the return on purpose, the return on death.
    let world = store.branch(branch.id).await.unwrap().world;
    let all = store.branches(world).await.unwrap();
    assert_eq!(all.len(), 3, "{all:?}");
    let on_purpose = all
        .iter()
        .find(|b| b.label == "Ash returns to at the gate")
        .unwrap();
    let on_death = all
        .iter()
        .find(|b| b.label == "Ash wakes at at the gate after dying")
        .unwrap();
    assert_eq!(on_purpose.parent, Some(branch.id));
    // Both forks are at the save point, so the urn smashed before each was undone.
    for b in [on_purpose, on_death] {
        assert_eq!(b.fork_seq, saves[0].seq);
        let s = store.state_at(b.id, b.fork_seq).await.unwrap();
        assert!(!s.get(&"urn".into()).unwrap().props.contains_key("broken"));
    }
    assert_eq!(on_death.id, last);
}
