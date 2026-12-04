use axum::body::Body;
use axum::http::Request;
use tn_core::*;
use tower::ServiceExt;

use super::*;

async fn get_text(app: &Router, uri: &str) -> (StatusCode, String) {
    let resp = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn pages_render_and_character_view_is_private() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
    let (_, b) = tn_world::import(&store, &wf).await.unwrap();
    let t = wf.start_time();
    store
        .append(
            b.id,
            EventDraft::new(
                t,
                EventKind::Thought {
                    text: "TOBIN_SECRET <b>".into(),
                },
                Visibility::private("tobin"),
            )
            .by("tobin"),
            vec![],
        )
        .await
        .unwrap();
    let speech = store
        .append(
            b.id,
            EventDraft::new(
                t,
                EventKind::Speech {
                    speaker: "mara".into(),
                    text: "Morning, Wren.".into(),
                    volume: Volume::Normal,
                    to: None,
                },
                Visibility::Perceivable,
            )
            .by("mara")
            .at("square"),
            vec![PerceptionDraft::full(
                "wren",
                Sense::Sound,
                "Mara Venn says: \"Morning, Wren.\"",
            )],
        )
        .await
        .unwrap();

    let app = router(store);
    let (s, home) = get_text(&app, "/").await;
    assert_eq!(s, StatusCode::OK);
    assert!(home.contains("The Amulet") && home.contains(&format!("/b/{}", b.id)));

    let (_, story) = get_text(&app, &format!("/b/{}", b.id)).await;
    assert!(story.contains("Mara Venn says: &quot;Morning, Wren.&quot;"));
    assert!(
        !story.contains("TOBIN_SECRET"),
        "thoughts are behind the scenes"
    );

    let (_, all) = get_text(&app, &format!("/b/{}?all=1", b.id)).await;
    assert!(
        all.contains("TOBIN_SECRET &lt;b&gt;"),
        "escaped and shown behind the scenes"
    );

    let (_, wren) = get_text(&app, &format!("/b/{}?character=wren&all=1", b.id)).await;
    assert!(wren.contains("Mara Venn says"));
    assert!(!wren.contains("TOBIN_SECRET"));

    let (_, ev) = get_text(&app, &format!("/e/{}", speech.id)).await;
    assert!(ev.contains("Who perceived it") && ev.contains("character=wren"));

    let (s, _) = get_text(&app, "/e/nonsense").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn story_page_shows_prose_curtain_and_switching() {
    let store = Store::open_in_memory().await.unwrap();
    let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
    let (_, b) = tn_world::import(&store, &wf).await.unwrap();
    let t = wf.start_time();
    let ev = store
        .append(
            b.id,
            EventDraft::new(
                t,
                EventKind::Speech {
                    speaker: "mara".into(),
                    text: "Morning, Wren.".into(),
                    volume: Volume::Normal,
                    to: None,
                },
                Visibility::Perceivable,
            )
            .by("mara")
            .at("square"),
            vec![
                PerceptionDraft::full("wren", Sense::Sound, "Mara Venn says: \"Morning, Wren.\""),
                PerceptionDraft::full("mara", Sense::Proprioception, "You say: \"Morning, Wren.\""),
            ],
        )
        .await
        .unwrap();
    let app = router(store.clone());

    let (s, raw) = get_text(&app, &format!("/s/{}/wren", b.id)).await;
    assert_eq!(s, StatusCode::OK);
    assert!(raw.contains("Not narrated yet") && raw.contains("Mara Venn says"));
    assert!(raw.contains(&format!("/s/{}/mara?t={}#here", b.id, t.0)));

    let mut r = tn_store::Render::new(b.id, "wren".into(), "k", ev.seq, ev.seq);
    r.paragraphs = vec![tn_store::Paragraph {
        text: "Wren looked up as Mara spoke.".into(),
        events: vec![ev.id],
    }];
    store.put_render(&r).await.unwrap();
    let (_, prose) = get_text(&app, &format!("/s/{}/wren?t={}", b.id, t.0)).await;
    assert!(
        prose.contains("Wren looked up as Mara spoke.") && prose.contains("behind the curtain")
    );
    assert!(prose.contains(&format!("/e/{}", ev.id)) && prose.contains("id=here"));

    let (_, log) = get_text(&app, &format!("/b/{}", b.id)).await;
    assert!(log.contains(&format!("/s/{}/wren", b.id)));
}

mod worldgen {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::http::header;
    use tn_llm::mock::MockBackend;
    use tn_llm::{Gateway, LlmBackend, LlmConfig, MemorySink};

    use super::*;

    const CONFIG: &str = r#"
[backends.mock]
type = "openai_compatible"
base_url = "http://unused/v1"

[models.m]
backend = "mock"
model = "mock"
price_per_mtok = { input = 0.0, output = 0.0 }
max_output_tokens = 16000

[roles]
worldbuild = "m"

[budget]
daily_usd = 10.0
monthly_usd = 300.0
"#;

    const ISLAND: &str = r#"[world]
name = "Storm Island"

[[location]]
id = "rock"
name = "The Rock"
description = "A wet rock."

[[character]]
id = "keeper"
name = "The Keeper"
in = "rock"
description = "An old keeper."
"#;

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMapOut, String) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22)
            .await
            .unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }
    type HeaderMapOut = axum::http::HeaderMap;

    fn form(uri: &str, cookie: &str, body: &str) -> Request<Body> {
        Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie)
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    async fn signed_in(app: &Router) -> String {
        let (_, headers, _) = send(app, form("/login", "", "password=sesame")).await;
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    async fn wait_for(app: &Router, cookie: &str, uri: &str, text: &str) -> String {
        for _ in 0..200 {
            let (_, _, page) = send(
                app,
                Request::get(uri)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            if page.contains(text) {
                return page;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{uri} never showed {text:?}");
    }

    #[tokio::test]
    async fn runs_start_and_pause_from_the_log_page() {
        let store = Store::open_in_memory().await.unwrap();
        let (_, b) = tn_world::import(&store, &tn_world::WorldFile::parse(ISLAND).unwrap())
            .await
            .unwrap();
        // The keeper just waits, a minute at a time.
        let mock = Arc::new(MockBackend::with_handler("mock", |_| {
            Ok(MockBackend::tool_call(
                "wait",
                serde_json::json!({"minutes": 1}),
            ))
        }));
        let cfg: LlmConfig = toml::from_str(&CONFIG.replace("worldbuild", "player")).unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let app = app(App::new(store.clone(), Some(gw), Some("sesame".into())));
        let log = format!("/b/{}", b.id);

        // Signed out: no controls, and starting is refused.
        let (_, page) = get_text(&app, &log).await;
        assert!(!page.contains("class=runbox"));
        let (status, _, _) = send(&app, form(&format!("{log}/run"), "", "max_usd=1")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(store.head_seq(b.id).await.unwrap(), 1);

        let cookie = signed_in(&app).await;
        wait_for(&app, &cookie, &log, "Not running.").await;

        // A capped run stops at its beat limit.
        send(
            &app,
            form(&format!("{log}/run"), &cookie, "max_usd=1&max_beats=3"),
        )
        .await;
        wait_for(&app, &cookie, &log, "beat limit reached").await;
        assert!(store.head_seq(b.id).await.unwrap() > 1);

        // An open-ended run keeps going until paused.
        send(
            &app,
            form(&format!("{log}/run"), &cookie, "max_usd=1&max_beats="),
        )
        .await;
        wait_for(&app, &cookie, &log, "<b>Running</b>").await;
        send(&app, form(&format!("{log}/pause"), &cookie, "")).await;
        wait_for(&app, &cookie, &log, "Stopped: paused").await;
        // A bad cap is refused.
        let (status, _, _) = send(&app, form(&format!("{log}/run"), &cookie, "max_usd=lots")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Deleting the world: only signed in, and not while a run is going.
        let delete = format!("/w/{}/delete", b.world);
        let (_, index) = get_text(&app, "/").await;
        assert!(index.contains("Storm Island") && !index.contains(&delete));
        let (status, _, _) = send(&app, form(&delete, "", "")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(store.worlds().await.unwrap().len(), 1);
        send(
            &app,
            form(&format!("{log}/run"), &cookie, "max_usd=1&max_beats="),
        )
        .await;
        wait_for(&app, &cookie, &log, "<b>Running</b>").await;
        let (status, _, page) = send(&app, form(&delete, &cookie, "")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{page}");
        wait_for(&app, &cookie, &log, "Stopped: paused").await;
        wait_for(&app, &cookie, "/", &delete).await;
        let (status, _, _) = send(&app, form(&delete, &cookie, "")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(store.worlds().await.unwrap().is_empty());
        let (_, _, index) = send(
            &app,
            Request::get("/")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(!index.contains("Storm Island"), "{index}");
    }

    #[tokio::test]
    async fn read_only_without_a_password() {
        let store = Store::open_in_memory().await.unwrap();
        let app = router(store);
        let (status, body) = get_text(&app, "/new").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("TN_WEB_PASSWORD"));
    }

    #[tokio::test]
    async fn describe_generate_revise_edit_and_import() {
        let store = Store::open_in_memory().await.unwrap();
        let mock = Arc::new(MockBackend::new("mock"));
        mock.push_text(&format!("```toml\n{ISLAND}```"), 10, 10);
        let revised = ISLAND.replace("A wet rock.", "A wet rock with a gull on it.");
        mock.push_text(&format!("```toml\n{revised}```"), 10, 10);
        let cfg: LlmConfig = toml::from_str(CONFIG).unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock.clone());
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let app = app(App::new(store.clone(), Some(gw), Some("sesame".into())));

        // Signed out: sent to sign in. A wrong password is refused.
        let (status, headers, _) =
            send(&app, Request::get("/new").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(
            headers[header::LOCATION]
                .to_str()
                .unwrap()
                .starts_with("/login")
        );
        let (status, _, _) = send(&app, form("/login", "", "password=nope&next=%2Fnew")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (_, headers, _) = send(&app, form("/login", "", "password=sesame&next=%2Fnew")).await;
        let cookie = headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(headers[header::LOCATION], "/new");

        // Describe and generate.
        let (status, headers, _) = send(
            &app,
            form("/new", &cookie, "description=A+lighthouse+on+a+rock"),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let draft = headers[header::LOCATION].to_str().unwrap().to_owned();
        let (_, _, page) = send(
            &app,
            Request::get(&draft)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(page.contains("Loads: 1 locations, 1 characters"), "{page}");
        assert!(page.contains("Storm Island"));

        // Revise by instruction.
        let body = format!(
            "action=revise&description=x&toml={}&instructions={}",
            enc(ISLAND),
            enc("add a gull")
        );
        send(&app, form(&draft, &cookie, &body)).await;
        let last = serde_json::to_string(mock.requests.lock().unwrap().last().unwrap()).unwrap();
        assert!(last.contains("add a gull"));
        let id = draft.trim_start_matches("/draft/");
        assert!(
            store
                .draft(id)
                .await
                .unwrap()
                .unwrap()
                .toml
                .contains("gull")
        );

        // A hand edit that breaks it is saved with the problem, and can't be imported.
        let broken = ISLAND.replace("in = \"rock\"", "in = \"sea\"");
        let body = format!("action=import&description=x&toml={}", enc(&broken));
        let (status, headers, _) = send(&app, form(&draft, &cookie, &body)).await;
        assert_eq!(
            headers[header::LOCATION].to_str().unwrap(),
            draft,
            "{status}"
        );
        let d = store.draft(id).await.unwrap().unwrap();
        assert!(d.problem.unwrap().contains("sea"));
        assert!(store.worlds().await.unwrap().is_empty());

        // Fixed by hand, it imports and opens the new world's log.
        let body = format!("action=import&description=x&toml={}", enc(ISLAND));
        let (_, headers, _) = send(&app, form(&draft, &cookie, &body)).await;
        assert!(
            headers[header::LOCATION]
                .to_str()
                .unwrap()
                .starts_with("/b/")
        );
        let worlds = store.worlds().await.unwrap();
        assert_eq!(worlds.len(), 1);
        assert_eq!(worlds[0].name, "Storm Island");
        assert!(store.draft(id).await.unwrap().unwrap().world.is_some());
    }

    #[tokio::test]
    async fn inspect_walk_and_edit_the_world() {
        let store = Store::open_in_memory().await.unwrap();
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/amulet.toml")).unwrap();
        let (_, b) = tn_world::import(&store, &wf).await.unwrap();
        let app = app(App::new(store.clone(), None, Some("sesame".into())));
        let at = |e: &str| format!("/b/{}/at/{e}", b.id);

        // Anyone can look around, hidden things included.
        let (status, world) = get_text(&app, &format!("/b/{}/world", b.id)).await;
        assert_eq!(status, StatusCode::OK, "{world}");
        assert!(world.contains(&at("cellar")) && world.contains("Mara"));
        let (_, shrine) = get_text(&app, &at("shrine")).await;
        assert!(shrine.contains("iron key") && shrine.contains("hidden"));
        assert!(
            shrine.contains(&at("square")),
            "exits link to where they lead"
        );
        assert!(
            shrine.contains("What Sister Ada sees"),
            "what each person sees"
        );
        assert!(!shrine.contains("<h2>Edit</h2>"), "no editing signed out");
        let (_, cellar) = get_text(&app, &at("cellar")).await;
        assert!(cellar.contains(&at("amulet")), "contents of a locked chest");

        // Signed out, edits are refused.
        let edit = format!("/b/{}/edit", b.id);
        let (status, _, _) = send(&app, form(&edit, "", "op=delete&entity=lantern")).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(store.head_seq(b.id).await.unwrap(), 1);

        let cookie = signed_in(&app).await;
        let (_, _, shrine) = send(
            &app,
            Request::get(at("shrine"))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(shrine.contains("<h2>Edit</h2>"));

        // Create, move, change, set a prop, delete.
        let (status, headers, body) = send(
            &app,
            form(
                &edit,
                &cookie,
                "op=create&entity=shrine&container=shrine&name=a+brass+lantern&description=Dented.&hidden_flag=1",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        assert_eq!(headers[header::LOCATION], at("brass_lantern"));
        let ok = |r: (StatusCode, HeaderMapOut, String)| {
            assert_eq!(r.0, StatusCode::SEE_OTHER, "{}", r.2)
        };
        ok(send(
            &app,
            form(
                &edit,
                &cookie,
                "op=move&entity=brass_lantern&container=mara",
            ),
        )
        .await);
        ok(send(&app, form(&edit, &cookie, "op=describe&entity=brass_lantern&name=a+green+lantern&description=Dented+and+green.")).await);
        ok(send(
            &app,
            form(
                &edit,
                &cookie,
                "op=prop&entity=brass_lantern&key=lit&value=true",
            ),
        )
        .await);
        ok(send(&app, form(&edit, &cookie, "op=delete&entity=lantern")).await);
        // A change that doesn't fit is refused with a reason.
        let (status, _, body) = send(
            &app,
            form(&edit, &cookie, "op=move&entity=amulet&container=nowhere"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("doesn"), "{body}");

        let (_, state) = store.head_state(b.id).await.unwrap();
        let l = state.get(&EntityId::from("brass_lantern")).unwrap();
        assert_eq!(l.name, "a green lantern");
        assert_eq!(l.container, Some(EntityId::from("mara")));
        assert_eq!(l.props.get("lit"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(l.props.get("hidden"), Some(&serde_json::Value::Bool(true)));
        assert!(state.get(&EntityId::from("lantern")).is_none());
        // The edits are in the log, from a human.
        let events = store
            .events(b.id, &tn_store::EventQuery::default())
            .await
            .unwrap();
        assert_eq!(events.len(), 6);
        assert!(events[1..].iter().all(|e| e.source == Source::Human));
        let (_, mara) = get_text(&app, &at("mara")).await;
        assert!(mara.contains("a green lantern"));
    }

    #[tokio::test]
    async fn narrate_a_story_from_its_page() {
        let store = Store::open_in_memory().await.unwrap();
        let (_, b) = tn_world::import(&store, &tn_world::WorldFile::parse(ISLAND).unwrap())
            .await
            .unwrap();
        store
            .append(
                b.id,
                EventDraft::new(
                    WorldTime(60),
                    EventKind::Thought {
                        text: "Storm coming.".into(),
                    },
                    Visibility::private("keeper"),
                )
                .by("keeper"),
                vec![],
            )
            .await
            .unwrap();
        let mock = Arc::new(MockBackend::with_handler("mock", |_| {
            Ok(MockBackend::tool_call(
                "write_scene",
                serde_json::json!({"paragraphs": [{"text": "The keeper smelled the storm.", "items": [1]}]}),
            ))
        }));
        let cfg: LlmConfig = toml::from_str(&CONFIG.replace("worldbuild", "narrator")).unwrap();
        let mut backends: HashMap<String, Arc<dyn LlmBackend>> = HashMap::new();
        backends.insert("mock".into(), mock);
        let gw = Arc::new(
            Gateway::with_backends(&cfg, backends, Arc::new(MemorySink::default()))
                .await
                .unwrap(),
        );
        let app = app(App::new(store.clone(), Some(gw), Some("sesame".into())));
        let story = format!("/s/{}/keeper", b.id);
        let (_, page) = get_text(&app, &story).await;
        assert!(!page.contains("Narrate</button>"), "signed out");
        let cookie = signed_in(&app).await;
        let page = wait_for(&app, &cookie, &story, "Narrate</button>").await;
        assert!(page.contains("1 scene(s) not narrated"));
        let (status, _, body) = send(
            &app,
            form(
                &format!("{story}/narrate"),
                &cookie,
                "max_usd=0.5&max_scenes=2",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
        let page = wait_for(&app, &cookie, &story, "The keeper smelled the storm.").await;
        assert!(!page.contains("Narrate</button>"));
    }

    #[tokio::test]
    async fn the_map_draws_places_ways_and_unexplored_ways() {
        let store = Store::open_in_memory().await.unwrap();
        let wf = tn_world::WorldFile::parse(include_str!("../../../worlds/frontier.toml")).unwrap();
        let (_, b) = tn_world::import(&store, &wf).await.unwrap();
        let app = router(store);
        let (status, map) = get_text(&app, &format!("/b/{}/map", b.id)).await;
        assert_eq!(status, StatusCode::OK, "{map}");
        assert!(map.contains("<svg class=map"));
        assert!(map.contains(&format!("/b/{}/at/", b.id)));
        assert!(
            map.contains("stroke-dasharray"),
            "unexplored ways are dashed"
        );
    }

    #[tokio::test]
    async fn a_human_confirms_a_proposed_choice() {
        let store = Store::open_in_memory().await.unwrap();
        let wf = tn_world::WorldFile::parse(&format!(
            "{ISLAND}\n[[choice]]\nid = \"perk\"\nprompt = \"Choose a perk.\"\nchooser = \"agent_proposes\"\n\
             [[choice.option]]\nid = \"keen\"\nname = \"Keen Eyes\"\ndescription = \"You see ships first.\"\n\
             [[choice.option]]\nid = \"calm\"\nname = \"Calm\"\ndescription = \"Storms don't rattle you.\"\n"
        ))
        .unwrap();
        let (_, b) = tn_world::import(&store, &wf).await.unwrap();
        let (_, state) = store.head_state(b.id).await.unwrap();
        let keeper = tn_core::EntityId::from("keeper");
        let (ops, id) = tn_sim::choices::offer(
            &state,
            &keeper,
            &wf.choices[0],
            wf.choices[0].options.clone(),
            tn_world::Chooser::AgentProposes,
        )
        .unwrap();
        let mut state = state;
        state.apply_all(&ops).unwrap();
        let pick = tn_sim::choices::Pick {
            picks: vec!["calm".into()],
            reasoning: "Storms are my life.".into(),
            ..Default::default()
        };
        let mut ops = ops;
        ops.extend(tn_sim::choices::propose(&state, &keeper, &id, &pick).unwrap());
        store
            .append(
                b.id,
                tn_core::EventDraft::new(
                    wf.start_time(),
                    tn_core::EventKind::StateChange(ops),
                    tn_core::Visibility::System,
                ),
                vec![],
            )
            .await
            .unwrap();
        let app = app(App::new(store.clone(), None, Some("sesame".into())));
        let page = format!("/b/{}/choices", b.id);
        let (status, html) = get_text(&app, &page).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        assert!(
            html.contains("Choose a perk.") && html.contains("Proposed: calm"),
            "{html}"
        );
        assert!(html.contains("name='pick_calm' checked"), "{html}");
        assert!(html.contains("Confirm"));

        // Signed out: sent to sign in.
        let (status, _, _) = send(
            &app,
            form(&format!("/b/{}/choose", b.id), "", "character=keeper"),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let cookie = signed_in(&app).await;
        let (status, _, body) = send(
            &app,
            form(
                &format!("/b/{}/choose", b.id),
                &cookie,
                &format!("character=keeper&choice={id}&pick_calm=on&pick_keen=on"),
            ),
        )
        .await;
        assert!(body.contains("pick exactly 1"), "{status} {body}");
        let (status, _, _) = send(
            &app,
            form(
                &format!("/b/{}/choose", b.id),
                &cookie,
                &format!("character=keeper&choice={id}&pick_calm=on"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, state) = store.head_state(b.id).await.unwrap();
        let k = state.get(&keeper).unwrap();
        assert_eq!(k.props["perks"], serde_json::json!(["calm"]));
        assert_eq!(k.props["chosen"][0]["by"], serde_json::json!("human"));
        assert_eq!(
            k.props["chosen"][0]["reasoning"],
            serde_json::json!("Storms are my life.")
        );
        let (_, html) = get_text(&app, &page).await;
        assert!(
            html.contains("Perks: calm") && !html.contains("Confirm"),
            "{html}"
        );
    }

    #[tokio::test]
    async fn branching_forks_edits_and_levers() {
        let store = Store::open_in_memory().await.unwrap();
        let (_, b) = tn_world::import(&store, &tn_world::WorldFile::parse(ISLAND).unwrap())
            .await
            .unwrap();
        let t = WorldTime::EPOCH;
        let speech = store
            .append(
                b.id,
                EventDraft::new(
                    t,
                    EventKind::Speech {
                        speaker: "keeper".into(),
                        text: "Storm's coming.".into(),
                        volume: Volume::Normal,
                        to: None,
                    },
                    Visibility::Perceivable,
                )
                .by("keeper")
                .at("rock"),
                vec![PerceptionDraft::full(
                    "keeper",
                    Sense::Sound,
                    "You say: \"Storm's coming.\"",
                )],
            )
            .await
            .unwrap();
        let app = app(App::new(store.clone(), None, Some("sesame".into())));
        let location = |h: &HeaderMapOut| h[header::LOCATION].to_str().unwrap().to_owned();
        let branch_of = |loc: &str| -> BranchId {
            loc.trim_start_matches("/b/")
                .split('?')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };

        // Readers see the lineage, not the controls.
        let (_, page) = get_text(&app, &format!("/e/{}", speech.id)).await;
        assert!(!page.contains("Branch from here"));
        let (_, log) = get_text(&app, &format!("/b/{}", b.id)).await;
        assert!(log.contains("The original timeline") && !log.contains("Branch controls"));

        let cookie = signed_in(&app).await;
        let (_, _, page) = send(
            &app,
            Request::get(format!("/e/{}", speech.id))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(page.contains("Fork just before it") && page.contains("Edit what was said"));

        // Edit what the keeper said, on a new branch.
        let (_, h, _) = send(
            &app,
            form(
                &format!("/e/{}/edit", speech.id),
                &cookie,
                "text=Fair+weather+today.&label=Calm&note=kinder",
            ),
        )
        .await;
        let calm = branch_of(&location(&h));
        assert_eq!(store.branch(calm).await.unwrap().fork_seq, speech.seq - 1);
        let said = |branch: BranchId| {
            let store = store.clone();
            async move {
                store
                    .events(branch, &EventQuery::default())
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|e| match e.kind {
                        EventKind::Speech { text, .. } => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(said(calm).await, ["Fair weather today."]);
        assert_eq!(
            said(b.id).await,
            ["Storm's coming."],
            "the original is untouched"
        );
        let p = store
            .perspective(calm, "keeper".into(), None)
            .await
            .unwrap();
        let heard: Vec<String> = p
            .perceptions(0)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.text)
            .collect();
        assert_eq!(heard, ["You say: \"Fair weather today.\""]);
        let calm_events = store.events(calm, &EventQuery::default()).await.unwrap();
        assert!(calm_events.iter().any(|e| matches!(&e.kind,
            EventKind::Meta(MetaEvent::HumanEdit { replaced, note }) if *replaced == speech.id && note == "kinder")));

        // Inject thunder on a fresh branch: the keeper there perceives it.
        let (_, h, _) = send(
            &app,
            form(
                &format!("/b/{}/lever", b.id),
                &cookie,
                "op=inject&target=rock&text=Thunder+rolls.&fork=1",
            ),
        )
        .await;
        let thunder = branch_of(&location(&h));
        assert_ne!(thunder, b.id);
        let p = store
            .perspective(thunder, "keeper".into(), None)
            .await
            .unwrap();
        assert!(
            p.perceptions(0)
                .await
                .unwrap()
                .iter()
                .any(|p| p.text == "Thunder rolls.")
        );
        let p = store
            .perspective(b.id, "keeper".into(), None)
            .await
            .unwrap();
        assert!(
            !p.perceptions(0)
                .await
                .unwrap()
                .iter()
                .any(|p| p.text == "Thunder rolls.")
        );

        // A whisper and a goal, in place.
        for body in [
            "op=whisper&target=keeper&text=Look+east.",
            "op=goal&target=keeper&text=Light+the+lamp.",
        ] {
            let (_, h, page) = send(&app, form(&format!("/b/{}/lever", b.id), &cookie, body)).await;
            assert_eq!(location(&h), format!("/b/{}", b.id), "{page}");
        }
        let (_, state) = store.head_state(b.id).await.unwrap();
        assert!(
            state
                .get(&"keeper".into())
                .unwrap()
                .prop_str("goals")
                .unwrap()
                .ends_with("Light the lamp.")
        );

        // Rename and pause; fork at an event number.
        send(
            &app,
            form(
                &format!("/b/{}/settings", b.id),
                &cookie,
                "op=rename&label=Main+line",
            ),
        )
        .await;
        send(
            &app,
            form(&format!("/b/{}/settings", b.id), &cookie, "op=pause"),
        )
        .await;
        let main = store.branch(b.id).await.unwrap();
        assert_eq!(main.label, "Main line");
        assert!(main.paused);
        let (_, h, _) = send(
            &app,
            form(
                &format!("/b/{}/fork", b.id),
                &cookie,
                &format!("seq={}&label=Rewound", speech.seq - 1),
            ),
        )
        .await;
        let rewound = branch_of(&location(&h));
        assert!(said(rewound).await.is_empty());

        // The index shows the tree.
        let (_, index) = get_text(&app, "/").await;
        for label in ["Main line", "Calm", "Rewound", "Injected: Thunder rolls."] {
            assert!(index.contains(label), "{label}: {index}");
        }
        assert!(index.contains("paused") && index.contains("forked at #"));
        let (_, log) = get_text(&app, &format!("/b/{calm}")).await;
        assert!(log.contains("Forked from") && log.contains("Main line"));
    }

    #[tokio::test]
    async fn settings_edit_the_config_and_apply_it_live() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "qwen3:8b"}, {"id": "llama3.1"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"model": "qwen3:8b"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "qwen3:8b",
                "choices": [{"finish_reason": "stop", "message": {"role": "assistant",
                    "content": format!("```toml\n{ISLAND}```")}}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("torment.toml");
        std::fs::write(
            &file,
            "# My settings\ndatabase = \"x.db\"\n\n[backends.old]\ntype = \"openai_compatible\"\nbase_url = \"http://unused/v1\"\n\n\
             [models.small]\nbackend = \"old\"\nmodel = \"tiny\"\n\n[roles]\nworldbuild = \"small\"\n",
        )
        .unwrap();
        let store = Store::open_in_memory().await.unwrap();
        let app = app(App::new(store.clone(), None, Some("sesame".into()))
            .with_config_file(file.clone(), false));
        let cookie = signed_in(&app).await;
        let get = |uri: &str| {
            Request::get(uri)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap()
        };
        let (status, _, page) = send(&app, get("/settings")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains("name='role.worldbuild'") && page.contains("<b>small</b>"),
            "{page}"
        );

        // Add a backend, see what it offers, make a profile on it and use it.
        let local = format!("{}/v1", server.uri());
        let body = format!(
            "op=backend&name=local&kind=openai_compatible&base_url={}&api_key_env=&max_concurrency=2",
            enc(&local)
        );
        let (_, h, _) = send(&app, form("/settings", &cookie, &body)).await;
        assert!(
            h[header::LOCATION]
                .to_str()
                .unwrap()
                .starts_with("/settings?saved=")
        );
        let (_, _, listed) = send(&app, get("/settings/models?backend=local")).await;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&listed).unwrap()["models"],
            serde_json::json!(["llama3.1", "qwen3:8b"])
        );
        send(
            &app,
            form(
                "/settings",
                &cookie,
                "op=profile&name=qwen&backend=local&model=qwen3%3A8b&input=&output=&cache_read=&max_output_tokens=4000&effort=",
            ),
        )
        .await;
        send(
            &app,
            form(
                "/settings",
                &cookie,
                "op=roles&role.worldbuild=qwen&role.player=",
            ),
        )
        .await;
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# My settings"), "comments kept: {text}");
        assert!(text.contains("worldbuild = \"qwen\""), "{text}");

        // A change that wouldn't load is refused and the file stays as it was.
        let (_, _, page) = send(&app, form("/settings", &cookie, "op=profile&delete=qwen")).await;
        assert!(
            page.contains("Not saved") && page.contains("unknown model profile qwen"),
            "{page}"
        );
        let (_, _, page) = send(&app, form("/settings", &cookie, "op=raw&text=%5Broles")).await;
        assert!(page.contains("Not saved"), "{page}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);

        // Without a restart, the new world page offers the models, and
        // generation uses the one picked.
        let (_, _, page) = send(&app, get("/new")).await;
        assert!(
            page.contains("Default (qwen: qwen3:8b)") && page.contains("tiny on old"),
            "{page}"
        );
        let (_, h, _) = send(
            &app,
            form("/new", &cookie, "description=An+island&profile=qwen"),
        )
        .await;
        let draft = h[header::LOCATION]
            .to_str()
            .unwrap()
            .trim_start_matches("/draft/")
            .to_owned();
        let d = store.draft(&draft).await.unwrap().unwrap();
        assert!(
            d.toml.contains("Storm Island") && d.problem.is_none(),
            "{:?}",
            d.problem
        );
    }
}
