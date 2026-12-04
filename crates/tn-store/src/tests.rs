use serde_json::json;
use tn_core::*;
use tn_llm::{CallContext, CallRecord, CallSink, Usage};

use super::*;

fn create(id: &str, kind: EntityKind, container: Option<&str>) -> StateOp {
    StateOp::Create {
        id: id.into(),
        kind,
        name: id.into(),
        container: container.map(EntityId::from),
        props: Props::new(),
    }
}

fn setup_ops() -> Vec<StateOp> {
    vec![
        create("tavern", EntityKind::Location, None),
        create("cellar", EntityKind::Location, None),
        create("mara", EntityKind::Character, Some("tavern")),
        create("tobin", EntityKind::Character, Some("tavern")),
        create("amulet", EntityKind::Item, Some("cellar")),
        create("lamp", EntityKind::Item, Some("mara")),
    ]
}

async fn seeded() -> (Store, Branch) {
    let store = Store::open_in_memory().await.unwrap();
    let world = store.create_world("test").await.unwrap();
    let main = store.create_branch(world.id, "main").await.unwrap();
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime::EPOCH,
                EventKind::StateChange(setup_ops()),
                Visibility::System,
            )
            .source(Source::Import),
            vec![],
        )
        .await
        .unwrap();
    (store, main)
}

fn speech(speaker: &str, text: &str) -> EventDraft {
    EventDraft::new(
        WorldTime(1000),
        EventKind::Speech {
            speaker: speaker.into(),
            text: text.into(),
            volume: Volume::Normal,
            to: None,
        },
        Visibility::Perceivable,
    )
    .at("tavern")
    .by(speaker)
}

#[tokio::test]
async fn append_assigns_seq_and_folds_state() {
    let (store, main) = seeded().await;
    let ev = store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(5),
                EventKind::StateChange(vec![StateOp::MoveTo {
                    entity: "amulet".into(),
                    container: "mara".into(),
                }]),
                Visibility::Perceivable,
            ),
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(ev.seq, 2);
    let (head, state) = store.head_state(main.id).await.unwrap();
    assert_eq!(head, 2);
    assert_eq!(
        state.get(&"amulet".into()).unwrap().container,
        Some("mara".into())
    );
    // Folding from scratch agrees with the cached head.
    assert_eq!(store.state_at(main.id, 2).await.unwrap(), state);
    assert_eq!(
        store
            .state_at(main.id, 1)
            .await
            .unwrap()
            .get(&"amulet".into())
            .unwrap()
            .container,
        Some("cellar".into())
    );
}

#[tokio::test]
async fn invalid_state_change_is_not_written() {
    let (store, main) = seeded().await;
    let bad = EventDraft::new(
        WorldTime(5),
        EventKind::StateChange(vec![
            StateOp::MoveTo {
                entity: "amulet".into(),
                container: "mara".into(),
            },
            StateOp::MoveTo {
                entity: "ghost".into(),
                container: "tavern".into(),
            },
        ]),
        Visibility::System,
    );
    let err = store.append(main.id, bad, vec![]).await.unwrap_err();
    assert!(
        matches!(err, StoreError::InvalidState { index: 1, .. }),
        "{err}"
    );
    assert_eq!(store.head_seq(main.id).await.unwrap(), 1);
    let (_, state) = store.head_state(main.id).await.unwrap();
    assert_eq!(
        state.get(&"amulet".into()).unwrap().container,
        Some("cellar".into())
    );
}

#[tokio::test]
async fn forks_inherit_up_to_fork_point_only() {
    let (store, main) = seeded().await;
    store
        .append(main.id, speech("mara", "one"), vec![])
        .await
        .unwrap(); // 2
    store
        .append(main.id, speech("mara", "two"), vec![])
        .await
        .unwrap(); // 3

    let alt = store.fork(main.id, 2, "what if").await.unwrap();
    assert_eq!(store.head_seq(alt.id).await.unwrap(), 2);
    let e = store
        .append(alt.id, speech("tobin", "alt three"), vec![])
        .await
        .unwrap();
    assert_eq!(e.seq, 3);
    store
        .append(main.id, speech("mara", "four"), vec![])
        .await
        .unwrap(); // main 4

    let texts = |evs: Vec<Event>| {
        evs.into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Speech { text, .. } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        texts(store.events(main.id, &EventQuery::default()).await.unwrap()),
        ["one", "two", "four"]
    );
    assert_eq!(
        texts(store.events(alt.id, &EventQuery::default()).await.unwrap()),
        ["one", "alt three"]
    );

    // A grandchild forked at seq 1 of `alt` must not see main's seq 2, even though
    // `alt` itself inherits up to 2.
    let grand = store.fork(alt.id, 1, "earlier").await.unwrap();
    assert!(
        texts(
            store
                .events(grand.id, &EventQuery::default())
                .await
                .unwrap()
        )
        .is_empty()
    );
    assert!(store.fork(alt.id, 99, "too far").await.is_err());
}

#[tokio::test]
async fn state_diverges_across_branches_and_snapshots() {
    let (store, main) = seeded().await;
    store.snapshot(main.id).await.unwrap(); // snapshot at seq 1
    let alt = store.fork(main.id, 1, "alt").await.unwrap();
    let take = |who: &str| {
        EventDraft::new(
            WorldTime(9),
            EventKind::StateChange(vec![StateOp::MoveTo {
                entity: "amulet".into(),
                container: who.into(),
            }]),
            Visibility::Perceivable,
        )
    };
    store.append(main.id, take("mara"), vec![]).await.unwrap();
    store.append(alt.id, take("tobin"), vec![]).await.unwrap();
    store.snapshot(alt.id).await.unwrap();
    let holder = |s: WorldState| s.get(&"amulet".into()).unwrap().container.clone().unwrap();
    assert_eq!(
        holder(store.head_state(main.id).await.unwrap().1),
        "mara".into()
    );
    assert_eq!(
        holder(store.head_state(alt.id).await.unwrap().1),
        "tobin".into()
    );
    // Fresh folds from snapshots (not the cache) agree.
    assert_eq!(
        holder(store.state_at(alt.id, 2).await.unwrap()),
        "tobin".into()
    );
    assert_eq!(
        holder(store.state_at(main.id, 2).await.unwrap()),
        "mara".into()
    );
}

#[tokio::test]
async fn perspective_sees_only_own_perceptions_and_private_events() {
    let (store, main) = seeded().await;
    // Tobin thinks privately and lies aloud.
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(10),
                EventKind::Thought {
                    text: "TOBIN_SECRET_PLAN".into(),
                },
                Visibility::private("tobin"),
            )
            .by("tobin"),
            vec![],
        )
        .await
        .unwrap();
    store
        .append(
            main.id,
            speech("tobin", "I'm just a traveller."),
            vec![
                PerceptionDraft::full(
                    "mara",
                    Sense::Sound,
                    "Tobin says, \"I'm just a traveller.\"",
                ),
                PerceptionDraft::full(
                    "tobin",
                    Sense::Proprioception,
                    "You say, \"I'm just a traveller.\"",
                ),
            ],
        )
        .await
        .unwrap();
    // A hidden truth only the resolver sees.
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(11),
                EventKind::Outcome {
                    summary: "lie".into(),
                    public_text: "".into(),
                    hidden_truth: Some("REFEREE_ONLY".into()),
                    duration: None,
                },
                Visibility::Referee,
            ),
            vec![],
        )
        .await
        .unwrap();
    // A direct message to Mara.
    store
        .append(
            main.id,
            EventDraft::new(
                WorldTime(12),
                EventKind::Message {
                    channel: "letters".into(),
                    text: "Meet me at the shrine".into(),
                },
                Visibility::Targeted {
                    audience: vec!["mara".into()],
                },
            ),
            vec![],
        )
        .await
        .unwrap();

    let p = store
        .perspective(main.id, "mara".into(), None)
        .await
        .unwrap();
    let perceived: Vec<String> = p
        .perceptions(0)
        .await
        .unwrap()
        .into_iter()
        .map(|x| x.text)
        .collect();
    assert_eq!(perceived, ["Tobin says, \"I'm just a traveller.\""]);
    let private = p.private_events(0).await.unwrap();
    assert_eq!(private.len(), 1);
    assert!(matches!(private[0].kind, EventKind::Message { .. }));
    let everything = format!("{perceived:?}{private:?}");
    assert!(!everything.contains("TOBIN_SECRET_PLAN") && !everything.contains("REFEREE_ONLY"));
    assert_eq!(
        p.inventory()
            .await
            .unwrap()
            .iter()
            .map(|e| e.id.as_str())
            .collect::<Vec<_>>(),
        ["lamp"]
    );
    assert_eq!(p.own_entity().await.unwrap().unwrap().name, "mara");

    // Tobin sees his own thought.
    let t = store
        .perspective(main.id, "tobin".into(), None)
        .await
        .unwrap();
    assert!(
        matches!(&t.private_events(0).await.unwrap()[0].kind, EventKind::Thought { text } if text == "TOBIN_SECRET_PLAN")
    );

    // A perspective bounded before the speech sees nothing yet.
    let early = store
        .perspective(main.id, "mara".into(), Some(2))
        .await
        .unwrap();
    assert!(early.perceptions(0).await.unwrap().is_empty());
    assert_eq!(
        store
            .perceptions_of(
                store
                    .events(
                        main.id,
                        &EventQuery {
                            kind_tag: Some("speech".into()),
                            ..Default::default()
                        }
                    )
                    .await
                    .unwrap()[0]
                    .id
            )
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn call_log_round_trip_and_spend_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let rec = CallRecord {
        id: ulid::Ulid::new(),
        started_at_ms: 1,
        finished_at_ms: 2,
        context: CallContext::role("player").actor("mara"),
        profile: "strong".into(),
        backend: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        request: json!({"messages": []}),
        response: None,
        error: Some("boom".into()),
        usage: Usage {
            input_tokens: 5,
            ..Usage::default()
        },
        cost_usd: 0.25,
        attempts: 2,
    };
    {
        let store = Store::open(&path).await.unwrap();
        store.record_call(&rec).await.unwrap();
        let w = store.create_world("persist").await.unwrap();
        let b = store.create_branch(w.id, "main").await.unwrap();
        store
            .append(
                b.id,
                EventDraft::new(
                    WorldTime(0),
                    EventKind::StateChange(setup_ops()),
                    Visibility::System,
                ),
                vec![],
            )
            .await
            .unwrap();
    }
    let store = Store::open(&path).await.unwrap();
    assert_eq!(store.call(rec.id).await.unwrap().unwrap(), rec);
    let spend = store.load_spend().await.unwrap();
    assert_eq!(spend.len(), 1);
    assert_eq!(spend[0].context.actor.as_deref(), Some("mara"));
    let world = &store.worlds().await.unwrap()[0];
    let branch = &store.branches(world.id).await.unwrap()[0];
    assert_eq!(
        store.head_state(branch.id).await.unwrap().1.entities.len(),
        6
    );
}

#[tokio::test]
async fn deleting_a_world_removes_only_it() {
    let (store, main) = seeded().await;
    store
        .append(
            main.id,
            speech("mara", "Hello."),
            vec![PerceptionDraft::full(
                EntityId::from("tobin"),
                Sense::Sight,
                "Mara says hello.",
            )],
        )
        .await
        .unwrap();
    let side = store.fork(main.id, 2, "side").await.unwrap();
    store
        .append(side.id, speech("tobin", "Hi."), vec![])
        .await
        .unwrap();
    let draft = store.create_draft("a test").await.unwrap();
    store
        .mark_draft_imported(&draft.id, &main.world.to_string())
        .await
        .unwrap();
    let other = store.create_world("other").await.unwrap();
    let keep = store.create_branch(other.id, "main").await.unwrap();
    store
        .append(
            keep.id,
            EventDraft::new(
                WorldTime::EPOCH,
                EventKind::StateChange(setup_ops()),
                Visibility::System,
            ),
            vec![],
        )
        .await
        .unwrap();

    store.delete_world(main.world).await.unwrap();
    let names: Vec<String> = store
        .worlds()
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.name)
        .collect();
    assert_eq!(names, ["other"]);
    assert!(store.branch(main.id).await.is_err());
    assert!(store.branch(side.id).await.is_err());
    for table in ["events", "perceptions", "snapshots"] {
        let n: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM {table} WHERE branch IN (?, ?)"
        ))
        .bind(main.id.to_string())
        .bind(side.id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(n, 0, "{table}");
    }
    assert_eq!(store.draft(&draft.id).await.unwrap().unwrap().world, None);
    let (_, state) = store.head_state(keep.id).await.unwrap();
    assert!(state.get(&"mara".into()).is_some());
}
