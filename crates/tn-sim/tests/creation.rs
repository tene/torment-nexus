//! Character creation from catalogs (design §11.3): a character with a build
//! waits outside the world while their author makes each section in order,
//! sharing one pool of points that drawbacks add to; the picks' grants land
//! (rules for the referee, a quest, an item); then they enter the story, where
//! the worldbuilder places them or at the first place.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde_json::json;
use tn_core::{EntityId, EventKind};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::choices::{self, Pick};
use tn_sim::engine::Growth;
use tn_sim::worldbuild::Worldbuilder;
use tn_sim::{Engine, EngineConfig, Mind, Resolver, ScriptedMind, StopReason, creation};
use tn_store::{EventQuery, Store};
use tn_world::WorldFile;

fn world(chooser: &str) -> String {
    format!(
        r#"
[world]
name = "Port"
chooser = "{chooser}"

[[location]]
id = "dock"
name = "The Dock"
description = "Wet planks and gulls."

[[location]]
id = "bar"
name = "The Salt Bar"
description = "A low bar where smugglers drink."

[[item]]
id = "badge"
name = "a tin badge"
description = "A watchman's badge."
in = "dock"

[[character]]
id = "bo"
name = "Bo"
in = "dock"
description = "A dockhand."

[[character]]
id = "ash"
name = "Ash"
description = "A lean stranger."
sheet = "A runaway with something to prove."
build = {{ points = 3, sections = ["drawbacks", "powers", "mission"] }}

[[quest]]
id = "find-mole"
title = "Find the mole"
description = "Someone in the watch sells secrets."
objectives = ["caught"]

[[watcher]]
id = "caught"
description = "Caught the mole"
judge = "Has someone caught the mole in the watch?"
who = "any"
xp = 50

[[choice]]
id = "drawbacks"
prompt = "Take any drawbacks."
budget = 0
from = "drawback"

[[choice]]
id = "powers"
prompt = "Choose your powers."
budget = 0
from = "power"

[[choice]]
id = "mission"
prompt = "Choose a mission."
from = "mission"

[[entry]]
id = "wanted"
name = "Wanted"
category = "drawback"
cost = -2
description = "The watch has your face."

[[entry]]
id = "flight"
name = "Flight"
category = "power"
cost = 4
description = "You can fly."
rules = "Flies at running speed, an hour a day at most."

[[entry]]
id = "brute"
name = "Brute"
category = "power"
cost = 3
description = "Very strong."

[[entry]]
id = "tinker"
name = "Tinker"
category = "power"
cost = 1
requires = ["level>=3"]
description = "Builds impossible things."

[[entry]]
id = "mole-hunt"
name = "Mole hunt"
category = "mission"
cost = 0
description = "Find the mole in the watch."
quest = "find-mole"
give = "badge"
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
worldbuild = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

fn pick(ids: &[&str]) -> Pick {
    Pick {
        picks: ids.iter().map(|s| s.to_string()).collect(),
        reasoning: "It fits.".into(),
        by: "agent".into(),
        ..Default::default()
    }
}

async fn engine(
    store: &Store,
    branch: tn_core::BranchId,
    wf: WorldFile,
    builds: Vec<Pick>,
    place: bool,
) -> Engine {
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |req| {
        let tools: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["insert_character"], "only placement uses a model");
        let text = format!("{:?}", req.messages);
        assert!(
            text.contains("Flight") && text.contains("The Salt Bar [bar]"),
            "{text}"
        );
        Ok(MockBackend::tool_call(
            "insert_character",
            json!({"location": "bar", "arrival": "A lean stranger drops out of the sky onto the bar's roof.",
                   "situation": "Hiding from the watch under the name Wren."}),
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
    if wf.character(&"bo".into()).is_some() {
        minds.insert("bo".into(), Arc::new(ScriptedMind::new([])));
    }
    minds.insert(
        "ash".into(),
        Arc::new(ScriptedMind::new([]).with_builds(builds)),
    );
    let resolver = Resolver::new(
        gw.clone(),
        String::new(),
        String::new(),
        CallContext::default(),
    );
    let e = Engine::new(
        store.clone(),
        branch,
        wf,
        minds,
        resolver,
        EngineConfig {
            max_beats: Some(2),
            ..EngineConfig::default()
        },
    )
    .await
    .unwrap();
    if place {
        e.with_growth(Growth {
            builder: Worldbuilder::new(gw, String::new(), String::new(), CallContext::default()),
            mind_for: Box::new(|_| Arc::new(ScriptedMind::new([])) as Arc<dyn Mind>),
            cartographer: None,
        })
    } else {
        e
    }
}

#[test]
fn sections_offer_what_the_character_could_take() {
    let wf = WorldFile::parse(&world("agent")).unwrap();
    let mut state = tn_core::WorldState::new();
    state.apply_all(&wf.to_ops()).unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert!(ash.container.is_none(), "waits outside the world");
    let b = creation::build_of(ash).unwrap();
    assert_eq!((b.points, b.left, b.next), (3, 3, 0));
    let p = creation::section(&wf, ash, "powers", &b).unwrap();
    let ids: Vec<&str> = p.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["flight", "brute"], "tinker needs level 3");
    assert_eq!(p.rule, choices::Rule::Budget { budget: 3 });
    assert!(p.build);
}

#[tokio::test]
async fn an_author_builds_a_character_who_then_enters_the_story() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world("agent")).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let builds = vec![
        pick(&["wanted"]),
        // Over the pool of 5: refused, and tried again.
        pick(&["flight", "brute"]),
        pick(&["flight"]),
        pick(&["mole-hunt"]),
    ];
    let mut e = engine(&store, branch.id, wf, builds, true).await;
    e.run().await.unwrap();

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert_eq!(ash.container, Some("bar".into()));
    assert!(!creation::building(ash));
    assert_eq!(ash.props["perks"], json!(["wanted", "flight", "mole-hunt"]));
    assert_eq!(
        ash.props["rules"],
        json!(["Flight: Flies at running speed, an hour a day at most."])
    );
    assert_eq!(
        ash.props["quests"]["find-mole"]["title"],
        json!("Find the mole")
    );
    assert_eq!(
        state.get(&"badge".into()).unwrap().container,
        Some("ash".into())
    );
    let sheet = ash.prop_str("sheet").unwrap();
    assert!(sheet.contains("Flight: You can fly."), "{sheet}");
    assert!(
        sheet.ends_with("Starting situation: Hiding from the watch under the name Wren."),
        "{sheet}"
    );
    assert_eq!(ash.props["chosen"].as_array().unwrap().len(), 3);

    let events = store
        .events(branch.id, &EventQuery::default())
        .await
        .unwrap();
    assert!(events.iter().any(|ev| matches!(&ev.kind,
        EventKind::Outcome { summary, .. } if summary == "Ash enters the story: A lean stranger drops out of the sky onto the bar's roof.")));
}

#[tokio::test]
async fn without_a_worldbuilder_they_start_at_the_first_place() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world("agent")).unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let builds = vec![pick(&[]), pick(&["brute"]), pick(&["mole-hunt"])];
    let mut e = engine(&store, branch.id, wf, builds, false).await;
    e.run().await.unwrap();
    let (_, state) = store.head_state(branch.id).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert_eq!(ash.container, Some("dock".into()));
    // Bo, at the dock, saw the newcomer arrive (a stranger, by looks).
    let bo = store
        .perspective(branch.id, "bo".into(), None)
        .await
        .unwrap();
    let seen: Vec<String> = bo
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert!(
        seen.iter().any(|t| t == "A lean stranger arrives."),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_human_builds_in_the_ui_while_the_run_waits() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = WorldFile::parse(&world("human").replace(
        "[[character]]\nid = \"bo\"\nname = \"Bo\"\nin = \"dock\"\ndescription = \"A dockhand.\"\n",
        "",
    ))
    .unwrap();
    let (_, branch) = tn_world::import(&store, &wf).await.unwrap();
    let mut e = engine(&store, branch.id, wf.clone(), vec![], false).await;
    assert_eq!(e.run().await.unwrap(), StopReason::AwaitingChoices);

    let (_, state) = store.head_state(branch.id).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    let waiting = choices::pending(ash);
    let p = &waiting["drawbacks_1"];
    assert!(p.build);
    // The human takes the drawback, as the web page would.
    let (ops, _) =
        choices::apply(&state, &"ash".into(), "drawbacks_1", &pick(&["wanted"])).unwrap();
    store
        .append(
            branch.id,
            tn_core::EventDraft::new(
                e.now(),
                EventKind::StateChange(ops),
                tn_core::Visibility::System,
            )
            .source(tn_core::Source::Human),
            vec![],
        )
        .await
        .unwrap();
    let mut e = engine(&store, branch.id, wf, vec![], false).await;
    assert_eq!(e.run().await.unwrap(), StopReason::AwaitingChoices);
    let (_, state) = store.head_state(branch.id).await.unwrap();
    let ash = state.get(&"ash".into()).unwrap();
    assert_eq!(creation::build_of(ash).unwrap().left, 5);
    let waiting = choices::pending(ash);
    assert_eq!(
        waiting["powers_2"].rule,
        choices::Rule::Budget { budget: 5 },
        "{waiting:?}"
    );
}
