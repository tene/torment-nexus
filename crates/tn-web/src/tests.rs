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
