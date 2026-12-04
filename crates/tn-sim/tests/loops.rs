//! A character stuck looking at the same thing while nothing happens is
//! reminded, told no once, and then made to wait for something to happen;
//! anything someone else does resets it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tn_core::{
    BranchId, EntityKind, EventDraft, EventKind, Intent, PerceptionDraft, Props, Sense, StateOp,
    Visibility, WaitUntil, WorldTime,
};
use tn_llm::mock::MockBackend;
use tn_llm::{CallContext, Gateway, LlmBackend, LlmConfig, MemorySink};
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

struct Rig {
    store: Store,
    branch: BranchId,
    mind: LlmMind,
    prompts: Arc<Mutex<Vec<String>>>,
    insist: Arc<AtomicBool>,
}

async fn rig() -> Rig {
    let store = Store::open_in_memory().await.unwrap();
    let w = store.create_world("t").await.unwrap();
    let b = store.create_branch(w.id, "main").await.unwrap();
    let mk = |id: &str, kind| StateOp::Create {
        id: id.into(),
        kind,
        name: id.into(),
        container: None,
        props: Props::new(),
    };
    store
        .append(
            b.id,
            EventDraft::new(
                WorldTime(0),
                EventKind::StateChange(vec![
                    mk("mara", EntityKind::Character),
                    mk("tobin", EntityKind::Character),
                ]),
                Visibility::System,
            ),
            vec![],
        )
        .await
        .unwrap();
    let prompts: Arc<Mutex<Vec<String>>> = Arc::default();
    let insist = Arc::new(AtomicBool::new(false));
    let (seen, stubborn) = (prompts.clone(), insist.clone());
    let mock = Arc::new(MockBackend::with_handler("mock", move |req| {
        let text = serde_json::to_string(&req.messages).unwrap();
        let refused = text.contains("Choose a different action");
        if !refused {
            seen.lock().unwrap().push(text);
        }
        Ok(if refused && !stubborn.load(Ordering::SeqCst) {
            MockBackend::tool_call("say", json!({"text": "Anyone here?"}))
        } else {
            // "null" is how some models say "look around".
            MockBackend::tool_call("look", json!({"at": "null"}))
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
    Rig {
        store,
        branch: b.id,
        mind,
        prompts,
        insist,
    }
}

impl Rig {
    /// Something `who` did that Mara perceives.
    async fn happens(&self, who: &str, text: &str) {
        self.store
            .append(
                self.branch,
                EventDraft::new(
                    WorldTime(1000),
                    EventKind::Outcome {
                        summary: text.into(),
                        public_text: text.into(),
                        hidden_truth: None,
                        duration: None,
                    },
                    Visibility::Perceivable,
                )
                .by(who),
                vec![PerceptionDraft::full("mara", Sense::Sight, text)],
            )
            .await
            .unwrap();
    }

    /// Mara takes a turn having seen everything up to now but what follows `last_seen`.
    async fn turn(&self, last_seen: u64) -> Intent {
        let p = self
            .store
            .perspective(self.branch, "mara".into(), None)
            .await
            .unwrap();
        self.mind
            .take_turn(TurnContext {
                perspective: &p,
                now: WorldTime(1000),
                last_seen,
                scene: String::new(),
            })
            .await
            .unwrap()
            .intent
    }

    async fn head(&self) -> u64 {
        self.store.head_seq(self.branch).await.unwrap()
    }

    fn last_prompt(&self) -> String {
        self.prompts.lock().unwrap().last().cloned().unwrap()
    }
}

#[tokio::test]
async fn repeated_looks_are_caught() {
    let r = rig().await;
    // First look: fine, and "null" means looking around.
    let seen = r.head().await;
    assert_eq!(r.turn(seen).await, Intent::Look { at: None });
    assert!(!r.last_prompt().contains("Looking again"));
    r.happens("mara", "You look around: an empty room.").await;

    // Only her own look since: reminded, refused once, and she speaks instead.
    let intent = r.turn(seen).await;
    assert!(
        r.last_prompt().contains("you have just looked around"),
        "{}",
        r.last_prompt()
    );
    assert!(matches!(intent, Intent::Say { .. }), "{intent:?}");

    // Someone else does something: looking again is fine.
    let seen = r.head().await;
    r.happens("mara", "You say: Anyone here?").await;
    r.happens("tobin", "Tobin walks in.").await;
    assert_eq!(r.turn(seen).await, Intent::Look { at: None });
    assert!(!r.last_prompt().contains("Looking again"));

    // Insisting on the same look with nothing new turns into waiting.
    r.insist.store(true, Ordering::SeqCst);
    let seen = r.head().await;
    r.happens("mara", "You look around: Tobin, an empty room.")
        .await;
    let intent = r.turn(seen).await;
    assert!(
        matches!(
            intent,
            Intent::Wait {
                until: WaitUntil::Disturbed,
                ..
            }
        ),
        "{intent:?}"
    );
    // Waiting ends the streak: the next look is allowed again.
    let seen = r.head().await;
    assert_eq!(r.turn(seen).await, Intent::Look { at: None });
}
