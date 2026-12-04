//! Memory consolidation and recall with a mock model: long histories fold into a
//! private summary, older moments are recalled by relevance, and nothing from
//! another character's private record leaks in.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{
    BranchId, EntityKind, EventDraft, EventKind, PerceptionDraft, Props, Sense, StateOp,
    Visibility, WorldTime,
};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, CompletionRequest, Gateway, LlmBackend, LlmConfig, MemorySink};
use tn_sim::memory::{self, Entry};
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
max_output_tokens = 1000

[roles]
player = "m"
summarize = "m"
embedding = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

fn all_text(req: &CompletionRequest) -> String {
    serde_json::to_string(req).unwrap()
}

struct Rig {
    store: Store,
    branch: BranchId,
    gw: Arc<Gateway>,
    mock: Arc<MockBackend>,
    prompts: Arc<Mutex<Vec<String>>>,
    reflections: Arc<Mutex<Vec<String>>>,
}

async fn rig() -> Rig {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.create_world("t").await.unwrap();
    let b = store.create_branch(w.id, "main").await.unwrap();
    let mk = |id: &str| StateOp::Create {
        id: id.into(),
        kind: EntityKind::Character,
        name: id.into(),
        container: None,
        props: Props::new(),
    };
    store
        .append(
            b.id,
            EventDraft::new(
                WorldTime(0),
                EventKind::StateChange(vec![mk("mara"), mk("tobin")]),
                Visibility::System,
            ),
            vec![],
        )
        .await
        .unwrap();

    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let reflections: Arc<Mutex<Vec<String>>> = Arc::default();
    let (p2, r2) = (prompts.clone(), reflections.clone());
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let text = all_text(req);
        if req.tools.iter().any(|t| t.name == "remember") {
            r2.lock().unwrap().push(text);
            return Ok(MockBackend::tool_call(
                "remember",
                json!({"summary": "SUMMARY_ONE: you watched the square.",
                       "memories": ["Tobin said the key is under the blue mat."]}),
            ));
        }
        p2.lock().unwrap().push(text);
        Ok(MockBackend::tool_call("wait", json!({"minutes": 1})))
    }));
    let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
    let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
    backends.insert("mock".into(), mock.clone());
    let gw = Arc::new(
        Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
            .await
            .unwrap(),
    );
    Rig {
        store,
        branch: b.id,
        gw,
        mock,
        prompts,
        reflections,
    }
}

impl Rig {
    async fn perceive(&self, t: i64, text: &str) {
        self.store
            .append(
                self.branch,
                EventDraft::new(
                    WorldTime(t * 1000),
                    EventKind::Thought {
                        text: "unused".into(),
                    },
                    Visibility::System,
                ),
                vec![PerceptionDraft::full("mara", Sense::Sight, text)],
            )
            .await
            .unwrap();
    }

    async fn private(&self, who: &str, t: i64, kind: EventKind) {
        self.store
            .append(
                self.branch,
                EventDraft::new(WorldTime(t * 1000), kind, Visibility::private(who)),
                vec![],
            )
            .await
            .unwrap();
    }

    fn mind(&self, embed: bool) -> LlmMind {
        let mut config = MindConfig::player("Ordinary.", "Plain.");
        config.summarize_after = 10;
        config.keep_recent = 4;
        config.recall = 2;
        config.embed_profile = embed.then(|| "m".to_owned());
        LlmMind::new(
            self.gw.clone(),
            CallContext::default().actor("mara"),
            config,
        )
    }

    async fn turn(&self, mind: &LlmMind, t: i64) -> tn_sim::TurnOutput {
        let p = self
            .store
            .perspective(self.branch, "mara".into(), None)
            .await
            .unwrap();
        let out = mind
            .take_turn(TurnContext {
                perspective: &p,
                now: WorldTime(t * 1000),
                last_seen: 0,
                scene: String::new(),
            })
            .await
            .unwrap();
        // Write the records the way the engine does: private to the character.
        for (kind, _) in out.records.clone() {
            self.private("mara", t, kind).await;
        }
        out
    }
}

async fn long_history(r: &Rig) {
    r.perceive(
        1,
        "Tobin whispers that the vault key is under the blue mat.",
    )
    .await;
    r.private(
        "tobin",
        2,
        EventKind::Thought {
            text: "TOBIN_SECRET: I lied about the mat.".into(),
        },
    )
    .await;
    for i in 0..14 {
        r.perceive(10 + i, &format!("Pigeons circle the square, round {i}."))
            .await;
    }
}

#[tokio::test]
async fn long_histories_fold_into_a_private_summary() {
    let r = rig().await;
    long_history(&r).await;
    let mind = r.mind(false);

    let first = r.turn(&mind, 30).await;
    let memories: Vec<_> = first
        .records
        .iter()
        .filter_map(|(k, _)| match k {
            EventKind::Memory { text, summary, .. } => Some((text.clone(), *summary)),
            _ => None,
        })
        .collect();
    assert_eq!(
        memories,
        vec![
            ("SUMMARY_ONE: you watched the square.".to_owned(), true),
            (
                "Tobin said the key is under the blue mat.".to_owned(),
                false
            ),
        ]
    );
    // 15 perceptions: 11 folded in, 4 kept verbatim.
    let reflection = r.reflections.lock().unwrap()[0].clone();
    assert!(reflection.contains("blue mat"));
    assert!(reflection.contains("round 9"));
    assert!(!reflection.contains("round 10"));
    let prompt = r.prompts.lock().unwrap().last().unwrap().clone();
    assert!(prompt.contains("SUMMARY_ONE"));
    assert!(prompt.contains("round 13"));
    assert!(!prompt.contains("round 5"));

    // The next turn reads the stored summary instead of reflecting again.
    r.perceive(40, "A cart rolls by.").await;
    r.turn(&mind, 41).await;
    assert_eq!(r.reflections.lock().unwrap().len(), 1);
    let prompt = r.prompts.lock().unwrap().last().unwrap().clone();
    assert!(prompt.contains("SUMMARY_ONE"));
    assert!(prompt.contains("A cart rolls by."));

    // Nothing private to someone else reached any prompt.
    for text in r
        .prompts
        .lock()
        .unwrap()
        .iter()
        .chain(r.reflections.lock().unwrap().iter())
    {
        assert!(!text.contains("TOBIN_SECRET"));
    }

    // Another character's perspective never sees mara's memories.
    let p = r
        .store
        .perspective(r.branch, "tobin".into(), None)
        .await
        .unwrap();
    let (entries, mem) = memory::load(&p).await.unwrap();
    assert!(mem.summary.is_none() && mem.durable.is_empty());
    assert!(entries.iter().all(|e| !e.text.contains("SUMMARY_ONE")));
}

#[tokio::test]
async fn older_moments_come_back_when_relevant() {
    let r = rig().await;
    long_history(&r).await;
    let mind = r.mind(true);
    r.turn(&mind, 30).await;
    // The recall query is the last few moments, so make them all about the vault.
    for (t, line) in [
        (40, "You reach the vault door."),
        (41, "The vault door is locked."),
        (42, "There is no mat by the vault door, blue or otherwise."),
    ] {
        r.perceive(t, line).await;
    }
    r.turn(&mind, 43).await;
    let prompt = r.prompts.lock().unwrap().last().unwrap().clone();
    assert!(prompt.contains("come to mind"));
    assert!(prompt.contains("vault key is under the blue mat"));

    // Embeddings are cached: asking again only embeds the new query.
    let before = r.mock.embedded.lock().unwrap().len();
    let p = r
        .store
        .perspective(r.branch, "mara".into(), None)
        .await
        .unwrap();
    let (entries, _) = memory::load(&p).await.unwrap();
    let candidates: Vec<Entry> = entries
        .into_iter()
        .filter(|e| e.text.contains("blue mat"))
        .take(1)
        .collect();
    let hits = memory::recall(
        &r.gw,
        Some("m"),
        &p,
        "where is the vault key?",
        &candidates,
        1,
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    let fresh: Vec<String> = r.mock.embedded.lock().unwrap()[before..].to_vec();
    assert_eq!(fresh.len(), 1, "only the new query is embedded: {fresh:?}");
}

#[tokio::test]
async fn recall_falls_back_to_shared_words() {
    let r = rig().await;
    let p = r
        .store
        .perspective(r.branch, "mara".into(), None)
        .await
        .unwrap();
    let candidates = vec![
        Entry {
            seq: 1,
            text: "Pigeons everywhere.".into(),
        },
        Entry {
            seq: 2,
            text: "The vault key is under the mat.".into(),
        },
    ];
    let hits = memory::recall(&r.gw, None, &p, "Where is that vault key?", &candidates, 3)
        .await
        .unwrap();
    assert_eq!(hits, vec![candidates[1].clone()]);
    assert!(r.mock.embedded.lock().unwrap().is_empty());
}
