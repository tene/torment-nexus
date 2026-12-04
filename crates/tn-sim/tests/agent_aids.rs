//! What helps a character and the person running the world: the scene and a
//! map in every prompt, a plan that stays put, the places a character has
//! been, and the health report.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{
    BranchId, EntityKind, EventDraft, EventKind, Intent, PerceptionDraft, Props, Sense, StateOp,
    Visibility, WorldTime,
};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, CallRecord, CallSink, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::{LlmMind, Mind, MindConfig, TurnContext};
use tn_store::Store;

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }

[roles]
player = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

async fn world() -> (Store, BranchId) {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.create_world("t").await.unwrap();
    let b = store.create_branch(w.id, "main").await.unwrap();
    let mk = |id: &str, kind, container: Option<&str>| StateOp::Create {
        id: id.into(),
        kind,
        name: id.into(),
        container: container.map(Into::into),
        props: Props::new(),
    };
    store
        .append(
            b.id,
            EventDraft::new(
                WorldTime(0),
                EventKind::StateChange(vec![
                    mk("square", EntityKind::Location, None),
                    mk("tavern", EntityKind::Location, None),
                    mk("mara", EntityKind::Character, Some("tavern")),
                    mk("tobin", EntityKind::Character, Some("tavern")),
                ]),
                Visibility::System,
            ),
            vec![],
        )
        .await
        .unwrap();
    (store, b.id)
}

#[tokio::test]
async fn the_scene_and_a_plan_stay_in_front_of_a_character() {
    let (store, branch) = world().await;
    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = prompts.clone();
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let text = serde_json::to_string(&req.messages).unwrap();
        Ok(if text.contains("Plan saved") {
            MockBackend::tool_call("wait", json!({"minutes": 1}))
        } else {
            seen.lock().unwrap().push(text);
            MockBackend::tool_call("plan", json!({"plan": "Find the key, then the cellar."}))
        })
    }));
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock);
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let mind = LlmMind::new(
        gw,
        CallContext::default().actor("mara"),
        MindConfig::player("", ""),
    );
    let turn = |scene: &'static str| {
        let (store, mind) = (&store, &mind);
        async move {
            let p = store
                .perspective(branch, "mara".into(), None)
                .await
                .unwrap();
            let out = mind
                .take_turn(TurnContext {
                    perspective: &p,
                    now: WorldTime(1000),
                    last_seen: 0,
                    scene: scene.into(),
                })
                .await
                .unwrap();
            for (kind, _) in out.records.clone() {
                store
                    .append(
                        branch,
                        EventDraft::new(WorldTime(1000), kind, Visibility::private("mara")),
                        vec![],
                    )
                    .await
                    .unwrap();
            }
            out.intent
        }
    };
    let intent = turn("The Tavern [tavern]\nPeople here:\n- tobin").await;
    assert!(
        matches!(intent, Intent::Wait { .. }),
        "planning doesn't take the turn"
    );
    let first = prompts.lock().unwrap()[0].clone();
    assert!(
        first.contains("Where you are now:\\nThe Tavern [tavern]"),
        "{first}"
    );
    assert!(first.contains("You have no plan written down"), "{first}");

    turn("The Tavern [tavern]").await;
    let second = prompts.lock().unwrap()[1].clone();
    assert!(
        second.contains("Your plan (change it with the plan tool when it no longer fits):\\nFind the key, then the cellar."),
        "{second}"
    );
}

#[tokio::test]
async fn places_been_and_the_health_report() {
    let (store, branch) = world().await;
    let at = |seq_time: i64, loc: &str, kind: EventKind| {
        EventDraft::new(WorldTime(seq_time), kind, Visibility::Perceivable)
            .by("mara")
            .at(loc)
    };
    let look = || EventKind::Intent(Intent::Look { at: None });
    let outcome = |summary: &str| EventKind::Outcome {
        summary: summary.into(),
        public_text: String::new(),
        hidden_truth: None,
        duration: None,
    };
    for (t, loc, kind) in [
        (1, "square", outcome("mara failed: The door is locked.")),
        (2, "tavern", look()),
        (3, "tavern", outcome("mara looks around")),
        (4, "tavern", look()),
        (5, "tavern", look()),
    ] {
        store
            .append(branch, at(t * 60_000, loc, kind), vec![])
            .await
            .unwrap();
    }
    // Something Tobin did, much later.
    store
        .append(
            branch,
            EventDraft::new(
                WorldTime(5 * 3_600_000),
                outcome("Tobin yawns"),
                Visibility::Perceivable,
            )
            .by("tobin")
            .at("tavern"),
            vec![PerceptionDraft::full("mara", Sense::Sight, "Tobin yawns.")],
        )
        .await
        .unwrap();
    let p = store
        .perspective(branch, "mara".into(), None)
        .await
        .unwrap();
    let been: Vec<String> = p
        .places_been()
        .await
        .unwrap()
        .iter()
        .map(|e| e.to_string())
        .collect();
    assert_eq!(been, ["square", "tavern"]);

    store
        .record_call(&CallRecord {
            id: ulid::Ulid::new(),
            started_at_ms: 0,
            finished_at_ms: 1,
            context: CallContext::role("resolver").branch(branch.to_string()),
            profile: "m".into(),
            backend: "mock".into(),
            model: "mock".into(),
            request: json!({}),
            response: None,
            error: Some("boom".into()),
            usage: Default::default(),
            cost_usd: 0.0,
            attempts: 1,
        })
        .await
        .unwrap();

    let h = tn_sim::health::report(&store, branch).await.unwrap();
    let text = h.render();
    assert!(
        text.contains("mara [mara] has looked around 3 times in a row"),
        "{text}"
    );
    assert!(text.contains("1 of 1 resolver calls failed"), "{text}");
    assert!(
        text.contains("mara [mara] hasn't acted for 4h 55m"),
        "{text}"
    );
    assert!(text.contains("tobin [tobin] has never acted"), "{text}");
    let mara = h.characters.iter().find(|c| c.id == "mara").unwrap();
    assert_eq!(
        (mara.streak, mara.recent_failures, mara.recent_outcomes),
        (3, 1, 2)
    );
    assert!(serde_json::to_string(&h).unwrap().contains("\"flags\""));
}
