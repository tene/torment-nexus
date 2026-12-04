use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use tn_core::*;
use tn_llm::mock::MockBackend;
use tn_llm::{
    CallContext, CompletionRequest, ContentBlock, Gateway, LlmBackend, LlmConfig, MemorySink,
};
use tn_store::Store;

use super::*;

const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"
[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }
[roles]
narrator = "m"
[budget]
daily_usd = 1.0
monthly_usd = 1.0
"#;

fn request_text(r: &CompletionRequest) -> String {
    let mut s: String = r.system.iter().map(|b| b.text.clone()).collect();
    for m in &r.messages {
        for c in &m.content {
            if let ContentBlock::Text { text } = c {
                s.push_str(text);
            }
        }
    }
    s
}

async fn gateway() -> (Arc<Gateway>, Arc<MockBackend>) {
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_req| {
        Ok(MockBackend::tool_call(
            "write_scene",
            json!({"paragraphs": [
                {"text": "Mara stood in the square.", "items": [1]},
                {"text": "She heard Wren.", "items": "[2, 3]"}
            ]}),
        ))
    }));
    let mut b: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    b.insert("mock".into(), mock.clone());
    (
        Arc::new(
            Gateway::with_backends(&cfg, b, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        ),
        mock,
    )
}

async fn say(store: &Store, b: BranchId, t: i64, text: &str) {
    store
        .append(
            b,
            EventDraft::new(
                WorldTime(t),
                EventKind::Speech {
                    speaker: "wren".into(),
                    text: text.into(),
                    volume: Volume::Normal,
                    to: None,
                },
                Visibility::Perceivable,
            )
            .by("wren")
            .at("square"),
            vec![PerceptionDraft::full(
                "mara",
                Sense::Sound,
                format!("Wren says: \"{text}\""),
            )],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn renders_scenes_privately_caches_and_reuses_across_forks() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
    let (_, main) = tn_world::import(&store, &wf).await.unwrap();
    let t0 = wf.start_time().0;
    // Mara is placed and looks around; Wren has a private thought; Wren speaks.
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(t0),
                EventKind::Outcome {
                    summary: "look".into(),
                    public_text: String::new(),
                    hidden_truth: Some("HIDDEN".into()),
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .by("mara")
            .at("square"),
            vec![PerceptionDraft::full(
                "mara",
                Sense::Sight,
                "The square is quiet.",
            )],
        )
        .await
        .unwrap();
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(t0),
                EventKind::Thought {
                    text: "WREN_SECRET".into(),
                },
                Visibility::private("wren"),
            )
            .by("wren"),
            vec![],
        )
        .await
        .unwrap();
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(t0 + 1000),
                EventKind::Thought {
                    text: "I should find the key.".into(),
                },
                Visibility::private("mara"),
            )
            .by("mara"),
            vec![],
        )
        .await
        .unwrap();
    say(&store, main.id, t0 + 2000, "Morning!").await;
    let fork_at = store.head_seq(main.id).await.unwrap();

    let (gw, mock) = gateway().await;
    let n = Narrator::new(gw, CallContext::default());
    let style = Style::default();
    let mara: EntityId = "mara".into();

    let s = story(&store, Some(&n), main.id, &mara, &style, "Gentle.", 10)
        .await
        .unwrap();
    assert_eq!(s.len(), 1);
    let r = s[0].render.as_ref().unwrap();
    assert_eq!(r.paragraphs.len(), 2);
    assert_eq!(r.paragraphs[0].events, vec![s[0].scene.items[0].event]);
    assert_eq!(
        r.paragraphs[1].events.len(),
        2,
        "item numbers sent as a string are accepted"
    );
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let text = request_text(&reqs[0]);
        assert!(
            text.contains("The square is quiet.")
                && text.contains("I should find the key.")
                && text.contains("Gentle.")
        );
        assert!(
            !text.contains("WREN_SECRET") && !text.contains("HIDDEN"),
            "narrator sees only Mara's perspective"
        );
        assert!(
            text.contains("Who's who")
                && text.contains("Mara Venn (the viewpoint character): A wiry woman"),
            "{text}"
        );
        assert!(
            !text.contains("Tobin Hale"),
            "only people in the scene: {text}"
        );
    }

    // Cached: no new call.
    story(&store, Some(&n), main.id, &mara, &style, "Gentle.", 10)
        .await
        .unwrap();
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
    // A different style is a different render.
    let first = Style {
        person: Person::First,
        ..Style::default()
    };
    assert_ne!(style_key(&first, "Gentle."), style_key(&style, "Gentle."));

    // A fork shares the render before the fork point; new events start a new scene
    // after a long gap and only that scene is rendered.
    let child = store.fork(main.id, fork_at, "what if").await.unwrap();
    say(&store, child.id, t0 + 3_600_000, "An hour later.").await;
    let s = story(&store, Some(&n), child.id, &mara, &style, "Gentle.", 10)
        .await
        .unwrap();
    assert_eq!(s.len(), 2);
    assert!(s.iter().all(|x| x.render.is_some()));
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
    let prev = request_text(&mock.requests.lock().unwrap()[1]);
    assert!(
        prev.contains("She heard Wren."),
        "continuity from the previous scene's prose"
    );

    // Without a narrator nothing is rendered.
    let unrendered = story(&store, None, child.id, &mara, &first, "Gentle.", 10)
        .await
        .unwrap();
    assert!(unrendered.iter().all(|x| x.render.is_none()));
}

fn scene_of(n: usize) -> Scene {
    Scene {
        index: 0,
        location: None,
        items: (1..=n as u64)
            .map(|seq| Item {
                seq,
                time: WorldTime(0),
                event: EventId::new(),
                kind: ItemKind::Thought(format!("t{seq}")),
            })
            .collect(),
    }
}

#[test]
fn tolerates_split_and_unlinked_paragraphs() {
    let scene = scene_of(6);
    let ev = |i: usize| scene.items[i - 1].event;
    let resp = MockBackend::tool_call(
        "write_scene",
        json!({"paragraphs": [
            {"text": "One.", "items": [1, 2]},
            {"text": "Two, missing its items."},
            {"text": "Three, split from its items."},
            {"items": [5]},
            {"text": "Four, with none.", "items": []}
        ]}),
    );
    let (ps, fell_back) = narrator::paragraphs_from(&resp, &scene);
    assert!(!fell_back);
    let got: Vec<(&str, Vec<EventId>)> = ps
        .iter()
        .map(|p| (p.text.as_str(), p.events.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("One.", vec![ev(1), ev(2)]),
            ("Two, missing its items.", vec![ev(3), ev(4)]),
            ("Three, split from its items.", vec![ev(5)]),
            ("Four, with none.", vec![ev(6)]),
        ]
    );
}

#[tokio::test]
async fn empty_prose_is_not_cached() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
    let (_, main) = tn_world::import(&store, &wf).await.unwrap();
    say(&store, main.id, wf.start_time().0, "Hello.").await;
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mock = Arc::new(MockBackend::with_handler("mock", |_| {
        Ok(MockBackend::tool_call(
            "write_scene",
            json!({"paragraphs": []}),
        ))
    }));
    let mut b: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    b.insert("mock".into(), mock.clone());
    let gw = Arc::new(
        Gateway::with_backends(&cfg, b, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    let n = Narrator::new(gw, CallContext::default());
    let s = story(
        &store,
        Some(&n),
        main.id,
        &"mara".into(),
        &Style::default(),
        "",
        5,
    )
    .await
    .unwrap();
    assert!(s[0].render.is_none());
    assert_eq!(mock.requests.lock().unwrap().len(), 2, "one retry");
}
