//! A read-only web browser for the akashic record (design §13).
//!
//! Server-rendered HTML with no build step. The log page follows new events
//! live through server-sent events; the stream polls the store, so it works
//! while `tn run` writes from another process.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures::Stream;
use serde::Deserialize;
use tn_core::{
    BranchId, EntityId, EntityKind, Event, EventId, EventKind, Intent, MetaEvent, Visibility,
    Volume, WorldState,
};
use tn_store::{EventQuery, Store};

mod branches;
mod inspect;
mod progress;
mod runs;
mod settings;
mod worlds;

pub use worlds::App;

/// A read-only router: the log browser and story reader.
pub fn router(store: Store) -> Router {
    app(App::read_only(store))
}

/// The full router. Changes (world generation and import) need the password,
/// and generation needs a gateway.
pub fn app(app: App) -> Router {
    read_routes()
        .merge(worlds::routes())
        .merge(runs::routes())
        .merge(inspect::routes())
        .merge(branches::routes())
        .merge(progress::routes())
        .merge(settings::routes())
        .with_state(app)
}

fn read_routes() -> Router<App> {
    Router::new()
        .route("/", get(index))
        .route("/b/{branch}", get(branch_log))
        .route("/b/{branch}/stream", get(stream))
        .route("/e/{event}", get(event_detail))
        .route("/call/{id}", get(call_detail))
        .route("/s/{branch}/{character}", get(story_page))
        .route(
            "/s/{branch}/{character}/narrate",
            axum::routing::post(narrate),
        )
}

struct WebError(String);

impl<E: std::fmt::Display> From<E> for WebError {
    fn from(e: E) -> Self {
        WebError(e.to_string())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            page("Error", &format!("<p>{}</p>", esc(&self.0))),
        )
            .into_response()
    }
}

type WebResult<T> = Result<T, WebError>;

pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = r#"
:root { --bg:#fbfaf7; --fg:#1f1d1a; --muted:#6b665e; --line:#e4e0d8; --accent:#7a4b1d; --hidden:#8a2c2c; --private:#2c4f8a; --chip:#f0ece4; }
@media (prefers-color-scheme: dark) { :root { --bg:#17161a; --fg:#e8e4dc; --muted:#9a948a; --line:#2e2c31; --accent:#e0a868; --hidden:#e58b8b; --private:#8bb2e5; --chip:#24222a; } }
* { box-sizing: border-box; }
body { margin:0; background:var(--bg); color:var(--fg); font:15px/1.5 ui-serif, Georgia, serif; }
header { padding:12px 16px; border-bottom:1px solid var(--line); display:flex; gap:16px; align-items:baseline; flex-wrap:wrap; }
header a { color:var(--accent); text-decoration:none; font-weight:600; }
main { padding:16px; max-width:1100px; margin:0 auto; }
a { color:var(--accent); }
h1 { font-size:1.3em; margin:0 0 12px; }
h2 { font-size:1.1em; margin:20px 0 8px; }
form.filters { display:flex; gap:8px; flex-wrap:wrap; align-items:center; margin-bottom:12px; font:14px system-ui, sans-serif; }
select, button { font:inherit; padding:4px 8px; background:var(--chip); color:var(--fg); border:1px solid var(--line); border-radius:6px; }
.log { width:100%; border-collapse:collapse; }
.log td { padding:6px 8px; border-bottom:1px solid var(--line); vertical-align:top; }
.log td.t, .log td.s, .log td.k { font:12px ui-monospace, monospace; color:var(--muted); white-space:nowrap; }
.log td.a { white-space:nowrap; font-weight:600; }
.log td.x { white-space:pre-wrap; overflow-wrap:anywhere; }
.hidden { color:var(--hidden); }
.private td.x { color:var(--private); font-style:italic; }
.meta td.x { font-weight:600; }
.muted { color:var(--muted); }
pre { background:var(--chip); padding:10px; border-radius:6px; overflow:auto; white-space:pre-wrap; overflow-wrap:anywhere; font-size:12px; }
.live { font:12px system-ui, sans-serif; color:var(--muted); }
.prose { font-size:17px; line-height:1.65; margin:0 0 4px; max-width:40em; }
.curtain { margin:0 0 14px; font:13px system-ui, sans-serif; }
.curtain summary { color:var(--muted); cursor:pointer; }
.scene { margin-bottom:28px; }
#here { scroll-margin-top:12px; }
.switch { font:13px system-ui, sans-serif; }
textarea, input[type=password], input[type=text] { width:100%; font:13px/1.45 ui-monospace, monospace; background:var(--chip); color:var(--fg); border:1px solid var(--line); border-radius:6px; padding:8px; }
textarea.prose-in { font:15px/1.5 ui-serif, Georgia, serif; }
.actions { display:flex; gap:8px; flex-wrap:wrap; margin:10px 0 18px; font:14px system-ui, sans-serif; }
.actions button.primary { background:var(--accent); color:var(--bg); border-color:var(--accent); }
.problem { border-left:3px solid var(--hidden); padding:6px 10px; color:var(--hidden); white-space:pre-wrap; font:13px ui-monospace, monospace; }
.ok { color:var(--muted); font:13px system-ui, sans-serif; }
label { display:block; font:600 14px system-ui, sans-serif; margin:14px 0 4px; }
.runbox { display:flex; gap:12px; align-items:center; flex-wrap:wrap; padding:8px 12px; margin:0 0 12px; border:1px solid var(--line); border-radius:8px; background:var(--chip); font:14px system-ui, sans-serif; }
.runbox form { margin:0; display:flex; gap:6px; align-items:center; }
.branchbox { padding:8px 12px; margin:0 0 12px; border:1px solid var(--line); border-radius:8px; font:14px system-ui, sans-serif; }
.branchbox details { margin-top:6px; }
.branchbox summary { cursor:pointer; color:var(--accent); }
.branchbox form { margin:8px 0; }
.row { display:flex; gap:6px; align-items:center; flex-wrap:wrap; }
.row input[type=text] { flex:1; min-width:10em; width:auto; }
.row input.n { flex:0 0 7em; min-width:0; width:7em; }
.row input.n.w { flex-basis:14em; width:14em; }
form.setting { border-top:1px solid var(--line); padding-top:8px; margin:8px 0; }
label.inline { display:inline; font-weight:normal; margin:0; }
.worldhead { display:flex; gap:12px; align-items:baseline; justify-content:space-between; }
.worldhead form { margin:0; }
button.danger { color:var(--hidden); font-size:13px; }
.tree ul { margin:4px 0; padding-left:20px; }
#working { display:none; font:14px system-ui, sans-serif; color:var(--muted); }
@media (max-width: 640px) { .log td.t, .log td.k { display:none; } }
"#;

fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8><meta name=viewport content='width=device-width, initial-scale=1'>\
         <title>{} · Torment Nexus</title><style>{STYLE}</style></head><body>\
         <header><a href='/'>Torment Nexus</a><a href='/new'>New world</a><a href='/drafts'>Drafts</a><a href='/settings'>Settings</a></header><main>{body}</main></body></html>",
        esc(title)
    ))
}

async fn index(State(app): State<App>, headers: HeaderMap) -> WebResult<Html<String>> {
    let store = &app.store;
    let signed_in = app.signed_in(&headers);
    let mut body = String::from("<h1>Worlds</h1>");
    let worlds = store.worlds().await?;
    if worlds.is_empty() {
        body.push_str("<p class=muted>No worlds yet. <a href='/new'>Generate one</a>, or import one with <code>tn import worlds/amulet.toml</code>.</p>");
    }
    for w in worlds {
        let delete = if signed_in {
            worlds::delete_button(&w)
        } else {
            String::new()
        };
        body.push_str(&format!(
            "<div class=worldhead><h2>{}</h2>{delete}</div><div class=tree>{}</div>",
            esc(&w.name),
            branches::tree(store, w.id).await?
        ));
    }
    Ok(page("Worlds", &body))
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Filter {
    character: Option<String>,
    location: Option<String>,
    kind: Option<String>,
    /// Show private, referee and system events too.
    all: Option<String>,
    after: Option<u64>,
}

impl Filter {
    fn none_if_empty(v: &Option<String>) -> Option<String> {
        v.as_ref()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    fn character(&self) -> Option<String> {
        Self::none_if_empty(&self.character)
    }
    fn location(&self) -> Option<String> {
        Self::none_if_empty(&self.location)
    }
    fn kind(&self) -> Option<String> {
        Self::none_if_empty(&self.kind)
    }
    fn all(&self) -> bool {
        Self::none_if_empty(&self.all).is_some()
    }
    fn query_string(&self) -> String {
        let mut parts = Vec::new();
        for (k, v) in [
            ("character", self.character()),
            ("location", self.location()),
            ("kind", self.kind()),
        ] {
            if let Some(v) = v {
                parts.push(format!("{k}={}", url_enc(&v)));
            }
        }
        if self.all() {
            parts.push("all=1".into());
        }
        parts.join("&")
    }
}

fn url_enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

struct Names(HashMap<EntityId, String>);

impl Names {
    fn from_state(state: &WorldState) -> Self {
        Self(
            state
                .entities
                .iter()
                .map(|(id, e)| (id.clone(), e.name.clone()))
                .collect(),
        )
    }
    fn of(&self, id: &EntityId) -> String {
        self.0.get(id).cloned().unwrap_or_else(|| id.to_string())
    }
}

fn volume_verb(v: Volume) -> &'static str {
    match v {
        Volume::Whisper => "whispers",
        Volume::Normal => "says",
        Volume::Shout => "shouts",
    }
}

/// The text of an event for a reader, who may see everything.
fn event_text(ev: &Event, n: &Names) -> String {
    match &ev.kind {
        EventKind::Speech {
            speaker,
            text,
            volume,
            to,
        } => {
            let to = to
                .as_ref()
                .map(|t| format!(" to {}", n.of(t)))
                .unwrap_or_default();
            esc(&format!(
                "{} {}{to}: \"{text}\"",
                n.of(speaker),
                volume_verb(*volume)
            ))
        }
        EventKind::Message { channel, text } => esc(&format!(
            "{} sends to {}: \"{text}\"",
            ev.actor.as_ref().map(|a| n.of(a)).unwrap_or_default(),
            n.of(channel)
        )),
        EventKind::Outcome {
            summary,
            public_text,
            hidden_truth,
            ..
        } => {
            let mut s = esc(summary);
            if !public_text.trim().is_empty() && public_text.trim() != summary.trim() {
                s.push_str(&format!(
                    "\n<span class=muted>Seen: {}</span>",
                    esc(public_text)
                ));
            }
            if let Some(h) = hidden_truth {
                s.push_str(&format!("\n<span class=hidden>Hidden: {}</span>", esc(h)));
            }
            s
        }
        EventKind::Thought { text } => esc(&format!("thinks: {text}")),
        EventKind::Note { title, body } => esc(&format!("notes \"{title}\": {body}")),
        EventKind::Memory {
            text,
            summary: true,
            ..
        } => esc(&format!("sums up their memories: {text}")),
        EventKind::Memory { text, .. } => esc(&format!("remembers: {text}")),
        EventKind::Intent(i) => esc(&format!("intends: {}", intent_text(i))),
        EventKind::LoreFact(f) => esc(&format!("Lore: {}", f.text)),
        EventKind::DiceRoll { expr, reason, .. } => esc(&format!("Roll: {reason}: {expr}")),
        EventKind::Ruling {
            question, answer, ..
        } => esc(&format!("Ruling: {question} {answer}")),
        EventKind::StateChange(ops) => {
            let lines: Vec<String> = ops
                .iter()
                .map(|o| serde_json::to_string(o).unwrap_or_default())
                .collect();
            if lines.len() > 6 {
                esc(&format!("{} state changes", lines.len()))
            } else {
                esc(&lines.join("\n"))
            }
        }
        EventKind::Meta(m) => esc(&match m {
            MetaEvent::ScenarioEnd { reason } => format!("Scenario ends: {reason}"),
            MetaEvent::BudgetPause { reason, .. } => format!("Paused for budget: {reason}"),
            MetaEvent::Whisper { to, text } => {
                format!("Whisper from outside to {}: {text}", n.of(to))
            }
            other => serde_json::to_string(other).unwrap_or_default(),
        }),
    }
}

fn intent_text(i: &Intent) -> String {
    match i {
        Intent::Say { text, volume, .. } => format!("{} \"{text}\"", volume_verb(*volume)),
        Intent::Act { description } => description.clone(),
        Intent::Wait { duration, until } => format!(
            "wait {}s{}",
            duration.0 / 1000,
            if *until == tn_core::WaitUntil::Disturbed {
                " unless disturbed"
            } else {
                ""
            }
        ),
        other => serde_json::to_value(other)
            .ok()
            .map(|v| v.to_string())
            .unwrap_or_default(),
    }
}

fn row_class(ev: &Event) -> &'static str {
    match (&ev.kind, &ev.visibility) {
        (EventKind::Meta(_), _) => "meta",
        (_, Visibility::Private { .. } | Visibility::Targeted { .. }) => "private",
        (_, Visibility::Referee) => "referee",
        _ => "",
    }
}

fn event_row(ev: &Event, n: &Names) -> String {
    format!(
        "<tr class='{}'><td class=t>{}</td><td class=s><a href='/e/{}'>#{}</a></td><td class=a>{}</td><td class=k>{}</td><td class=x>{}</td></tr>",
        row_class(ev),
        ev.world_time,
        ev.id,
        ev.seq,
        esc(&ev.actor.as_ref().map(|a| n.of(a)).unwrap_or_default()),
        ev.kind.tag(),
        event_text(ev, n)
    )
}

/// Whether an event shows in the default ("what happened") view.
fn is_story(ev: &Event) -> bool {
    match &ev.kind {
        EventKind::Speech { .. } | EventKind::Message { .. } => true,
        EventKind::Outcome { summary, .. } => !summary.ends_with("takes in their surroundings"),
        EventKind::Meta(
            MetaEvent::ScenarioEnd { .. }
            | MetaEvent::BudgetPause { .. }
            | MetaEvent::Whisper { .. }
            | MetaEvent::BranchCreated { .. }
            | MetaEvent::HumanEdit { .. },
        ) => true,
        EventKind::Meta(MetaEvent::Comment { text }) => text.starts_with("Time travel"),
        _ => false,
    }
}

/// Rows after `after`, and the seq they reach.
async fn rows(
    store: &Store,
    branch: BranchId,
    f: &Filter,
    after: u64,
) -> WebResult<(Vec<String>, u64)> {
    let (head, state) = store.head_state(branch).await?;
    let names = Names::from_state(&state);
    let mut out = Vec::new();
    if let Some(c) = f.character() {
        // Exactly what this character's mind could know.
        let p = store
            .perspective(branch, EntityId::from(c.as_str()), None)
            .await?;
        let mut items: Vec<(u64, u8, String)> = Vec::new();
        for x in p.perceptions(after).await? {
            items.push((
                x.seq,
                1,
                format!(
                    "<tr><td class=t>{}</td><td class=s><a href='/e/{}'>#{}</a></td><td class=a></td><td class=k>{:?}</td><td class=x>{}</td></tr>",
                    x.world_time,
                    x.event,
                    x.seq,
                    x.channel,
                    esc(&x.text)
                ),
            ));
        }
        for e in p.private_events(after).await? {
            if matches!(e.kind, EventKind::Intent(_)) && !f.all() {
                continue;
            }
            items.push((e.seq, 0, event_row(&e, &names)));
        }
        items.sort_by_key(|(s, o, _)| (*s, *o));
        out.extend(items.into_iter().map(|(_, _, h)| h));
    } else {
        let q = EventQuery {
            after_seq: Some(after),
            location: f.location().map(|l| EntityId::from(l.as_str())),
            kind_tag: f.kind(),
            ..Default::default()
        };
        for ev in store.events(branch, &q).await? {
            if f.all() || f.kind().is_some() || is_story(&ev) {
                out.push(event_row(&ev, &names));
            }
        }
    }
    Ok((out, head))
}

const KINDS: &[&str] = &[
    "intent",
    "thought",
    "note",
    "message",
    "outcome",
    "speech",
    "state_change",
    "dice_roll",
    "ruling",
    "lore_fact",
    "meta",
];

async fn branch_log(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Path(branch): Path<String>,
    Query(f): Query<Filter>,
) -> WebResult<Html<String>> {
    let branch: BranchId = branch
        .parse()
        .map_err(|_| WebError("not a branch id".into()))?;
    let store = app.store.clone();
    let b = store.branch(branch).await?;
    let controls = format!(
        "{}{}",
        branches::panel(&app, &headers, &b).await?,
        runs::panel(&app, &headers, &b).await?
    );
    let world = store
        .worlds()
        .await?
        .into_iter()
        .find(|w| w.id == b.world)
        .map(|w| w.name)
        .unwrap_or_default();
    let (head, state) = store.head_state(branch).await?;
    let after = f.after.unwrap_or(head.saturating_sub(2000));
    let (rows, head) = rows(&store, branch, &f, after).await?;

    let option = |value: &str, label: &str, selected: bool| {
        format!(
            "<option value='{}'{}>{}</option>",
            esc(value),
            if selected { " selected" } else { "" },
            esc(label)
        )
    };
    let mut chars = vec![option(
        "",
        "Everyone (narrator's view)",
        f.character().is_none(),
    )];
    let mut locs = vec![option("", "Any place", f.location().is_none())];
    let mut ents: Vec<_> = state.entities.values().collect();
    ents.sort_by(|a, b| a.name.cmp(&b.name));
    for e in ents {
        match e.kind {
            EntityKind::Character => chars.push(option(
                e.id.as_str(),
                &e.name,
                f.character().as_deref() == Some(e.id.as_str()),
            )),
            EntityKind::Location => locs.push(option(
                e.id.as_str(),
                &e.name,
                f.location().as_deref() == Some(e.id.as_str()),
            )),
            _ => {}
        }
    }
    let mut kinds = vec![option("", "Story events", f.kind().is_none())];
    kinds.extend(
        KINDS
            .iter()
            .map(|k| option(k, k, f.kind().as_deref() == Some(*k))),
    );

    let readers: Vec<String> = {
        let mut cs: Vec<_> = state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Character)
            .collect();
        cs.sort_by(|a, b| a.name.cmp(&b.name));
        cs.iter()
            .map(|c| {
                format!(
                    "<a href='/s/{branch}/{}'>{}</a>",
                    url_enc(c.id.as_str()),
                    esc(&c.name)
                )
            })
            .collect()
    };
    let qs = f.query_string();
    let body = format!(
        "<h1>{} · {}</h1>\
         <form class=filters method=get>\
           <select name=character>{}</select><select name=location>{}</select><select name=kind>{}</select>\
           <label><input type=checkbox name=all value=1{}> behind the scenes</label>\
           <button>Show</button> <span class=live id=live>live</span>\
         </form>\
         <p class=muted>A character view shows only what that character perceived, thought and wrote: exactly what its mind was given.</p>\
         <table class=log><tbody id=rows>{}</tbody></table>\
         <script>\
           const rows = document.getElementById('rows'), live = document.getElementById('live');\
           const src = new EventSource('/b/{}/stream?after={}{}{}');\
           src.onmessage = (m) => {{ const atEnd = window.innerHeight + window.scrollY >= document.body.scrollHeight - 40;\
             rows.insertAdjacentHTML('beforeend', m.data); if (atEnd) window.scrollTo(0, document.body.scrollHeight); }};\
           src.onopen = () => live.textContent = 'live';\
           src.onerror = () => live.textContent = 'reconnecting…';\
         </script>",
        esc(&world),
        esc(&b.label),
        chars.join(""),
        locs.join(""),
        kinds.join(""),
        if f.all() { " checked" } else { "" },
        if rows.is_empty() {
            "<tr><td class=muted>Nothing yet.</td></tr>".to_owned()
        } else {
            rows.join("\n")
        },
        branch,
        head,
        if qs.is_empty() { "" } else { "&" },
        qs
    );
    let body = body.replacen(
        "</h1>",
        &format!(
            "</h1>{controls}<p><a href='/b/{branch}/world'>Look around the world</a> · <a href='/b/{branch}/map'>Map</a> · <a href='/b/{branch}/choices'>Progress and choices</a></p>\
             <p>Read the story as: {}</p>",
            readers.join(" · ")
        ),
        1,
    );
    Ok(page(&format!("{world} · {}", b.label), &body))
}

/// New rows as they are written, polled from the store once a second.
async fn stream(
    State(store): State<Store>,
    Path(branch): Path<String>,
    Query(f): Query<Filter>,
) -> WebResult<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>> {
    let branch: BranchId = branch
        .parse()
        .map_err(|_| WebError("not a branch id".into()))?;
    let start = match f.after {
        Some(a) => a,
        None => store.head_seq(branch).await?,
    };
    let s = futures::stream::unfold((store, f, start), move |(store, f, last)| async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let head = store.head_seq(branch).await.unwrap_or(last);
        if head <= last {
            return Some((Ok(SseEvent::default().comment("idle")), (store, f, last)));
        }
        let (html, next) = match rows(&store, branch, &f, last).await {
            Ok((r, h)) => (r.join("\n"), h),
            Err(e) => {
                tracing::warn!(error = e.0, "stream query failed");
                (String::new(), last)
            }
        };
        let ev = if html.is_empty() {
            SseEvent::default().comment("filtered")
        } else {
            SseEvent::default().data(html)
        };
        Some((Ok(ev), (store, f, next)))
    });
    Ok(Sse::new(s).keep_alive(KeepAlive::default()))
}

async fn event_detail(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> WebResult<Html<String>> {
    let store = app.store.clone();
    let id: EventId = id.parse().map_err(|_| WebError("not an event id".into()))?;
    let ev = store
        .event(id)
        .await?
        .ok_or_else(|| WebError("no such event".into()))?;
    let (_, state) = store.head_state(ev.branch).await?;
    let names = Names::from_state(&state);
    let mut body = format!(
        "<h1>Event #{} <span class=muted>{}</span></h1><p><a href='/b/{}'>Back to the log</a></p>\
         <table class=log><tbody>{}</tbody></table>",
        ev.seq,
        ev.kind.tag(),
        ev.branch,
        event_row(&ev, &names)
    );
    body.push_str(&format!(
        "<p class=muted>Visibility: {} · Source: {}{}</p>",
        esc(&serde_json::to_string(&ev.visibility)?),
        esc(&serde_json::to_string(&ev.source)?),
        ev.caused_by
            .map(|c| format!(" · Caused by <a href='/e/{c}'>{c}</a>"))
            .unwrap_or_default()
    ));
    if let Some(call) = ev.source.call() {
        body.push_str(&format!(
            "<p>LLM call: <a href='/call/{}'>{}</a></p>",
            call.0, call.0
        ));
    }
    let ps = store.perceptions_of(id).await?;
    body.push_str("<h2>Who perceived it</h2>");
    if ps.is_empty() {
        body.push_str("<p class=muted>Nobody perceived this event directly.</p>");
    } else {
        body.push_str("<table class=log><tbody>");
        for p in ps {
            body.push_str(&format!(
                "<tr><td class=a><a href='/b/{}?character={}'>{}</a></td><td class=k>{:?} · {:?}</td><td class=x>{}</td></tr>",
                ev.branch,
                url_enc(p.observer.as_str()),
                esc(&names.of(&p.observer)),
                p.channel,
                p.fidelity,
                esc(&p.text)
            ));
        }
        body.push_str("</tbody></table>");
    }
    if app.signed_in(&headers) {
        body.push_str(&branches::event_controls(&ev));
    }
    body.push_str(&format!(
        "<h2>Raw</h2><pre>{}</pre>",
        esc(&serde_json::to_string_pretty(&ev)?)
    ));
    Ok(page(&format!("Event #{}", ev.seq), &body))
}

async fn call_detail(
    State(store): State<Store>,
    Path(id): Path<String>,
) -> WebResult<Html<String>> {
    let id: ulid::Ulid = id.parse().map_err(|_| WebError("not a call id".into()))?;
    let c = store
        .call(id)
        .await?
        .ok_or_else(|| WebError("no such call".into()))?;
    let mut body = format!(
        "<h1>LLM call</h1><p class=muted>{} · role {} · profile {} · {} on {} · {} attempt(s) · tokens in {} (+{} cached) out {} · ${:.6} · {} ms</p>",
        c.id,
        esc(&c.context.role),
        esc(&c.profile),
        esc(&c.model),
        esc(&c.backend),
        c.attempts,
        c.usage.input_tokens,
        c.usage.cache_read_tokens,
        c.usage.output_tokens,
        c.cost_usd,
        c.finished_at_ms - c.started_at_ms
    );
    if let Some(e) = &c.error {
        body.push_str(&format!("<p class=hidden>Error: {}</p>", esc(e)));
    }
    if let Some(r) = &c.response {
        body.push_str(&format!(
            "<h2>Response</h2><pre>{}</pre>",
            esc(&serde_json::to_string_pretty(r)?)
        ));
    }
    body.push_str(&format!(
        "<h2>Request</h2><pre>{}</pre>",
        esc(&serde_json::to_string_pretty(&c.request)?)
    ));
    Ok(page("LLM call", &body))
}

#[derive(Debug, Default, Deserialize)]
struct StoryQuery {
    /// World time in ms: mark the scene containing it.
    t: Option<i64>,
}

/// A character's story: rendered prose where it exists, the raw perspective where
/// it doesn't, with switching to another character at the same world time and the
/// events behind each paragraph. Rendering itself costs money, so it happens from
/// the command line (`tn story --render`), never from this read-only page.
async fn story_page(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Path((branch, character)): Path<(String, String)>,
    Query(q): Query<StoryQuery>,
) -> WebResult<Html<String>> {
    let branch: BranchId = branch
        .parse()
        .map_err(|_| WebError("not a branch id".into()))?;
    let store = app.store.clone();
    let who = EntityId::from(character.as_str());
    let (_, state) = store.head_state(branch).await?;
    let me = state
        .get(&who)
        .filter(|e| e.kind == EntityKind::Character)
        .ok_or_else(|| WebError("no such character".into()))?;
    let names = Names::from_state(&state);
    let mut others: Vec<_> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && e.id != who)
        .collect();
    others.sort_by(|a, b| a.name.cmp(&b.name));

    let scenes = tn_story::scenes(&store, branch, &who, &tn_story::SceneRules::default()).await?;
    let here =
        q.t.and_then(|t| tn_story::scene_at(&scenes, tn_core::WorldTime(t)));
    let mut body = format!(
        "<h1>{}</h1><p class=muted><a href='/b/{branch}'>Log</a> · {} scenes. Each scene links to the same moment in another character's story.</p>",
        esc(&me.name),
        scenes.len()
    );
    let mut unrendered = 0;
    for sc in &scenes {
        if store
            .render(branch, &who, None, sc.first_seq(), sc.last_seq())
            .await?
            .is_none()
        {
            unrendered += 1;
        }
    }
    if unrendered > 0 && app.gateway().is_some() && app.signed_in(&headers) {
        body.push_str(&format!(
            "<form class=runbox method=post action='/s/{branch}/{}/narrate'>\
             {unrendered} scene(s) not narrated yet. Narrate the next \
             <input type=number name=max_scenes value=3 min=1 max=50 style='width:4em'> \
             with a cap of $<input type=number name=max_usd value=0.5 min=0.01 step=0.01 style='width:5em'> \
             <button class=primary>Narrate</button></form>{}",
            url_enc(who.as_str()),
            worlds::WORKING
        ));
    }
    if scenes.is_empty() {
        body.push_str("<p class=muted>Nothing has happened to this character yet.</p>");
    }
    for s in &scenes {
        let place = s.location.as_ref().map(|l| names.of(l)).unwrap_or_default();
        let switch: Vec<String> = others
            .iter()
            .map(|o| {
                format!(
                    "<a href='/s/{branch}/{}?t={}#here'>{}</a>",
                    url_enc(o.id.as_str()),
                    s.start().0,
                    esc(&o.name)
                )
            })
            .collect();
        body.push_str(&format!(
            "<section class=scene{}><h2>Scene {} <span class=muted>· {} · {}</span></h2><p class='muted switch'>Meanwhile: {}</p>",
            if here == Some(s.index) { " id=here" } else { "" },
            s.index + 1,
            s.start(),
            esc(&place),
            switch.join(" · ")
        ));
        match store
            .render(branch, &who, None, s.first_seq(), s.last_seq())
            .await?
        {
            Some(r) => {
                for p in &r.paragraphs {
                    let mut curtain = String::new();
                    for id in &p.events {
                        if let Some(ev) = store.event(*id).await? {
                            curtain.push_str(&event_row(&ev, &names));
                        }
                    }
                    body.push_str(&format!(
                        "{}<details class=curtain><summary>behind the curtain</summary><table class=log><tbody>{curtain}</tbody></table>{}</details>",
                        p.text
                            .split("\n\n")
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                            .map(|t| format!("<p class=prose>{}</p>", esc(t)))
                            .collect::<String>(),
                        r.call.map(|c| format!("<p class=muted>Narrated by <a href='/call/{c}'>this call</a>.</p>")).unwrap_or_default()
                    ));
                }
            }
            None => {
                body.push_str("<p class=muted>Not narrated yet (<code>tn story --render</code>). What they experienced:</p><table class=log><tbody>");
                for it in &s.items {
                    body.push_str(&format!(
                        "<tr><td class=t>{}</td><td class=s><a href='/e/{}'>#{}</a></td><td class=x>{}</td></tr>",
                        it.time,
                        it.event,
                        it.seq,
                        esc(&it.line())
                    ));
                }
                body.push_str("</tbody></table>");
            }
        }
        body.push_str("</section>");
    }
    Ok(page(&me.name, &body))
}

#[derive(serde::Deserialize)]
struct NarrateForm {
    max_usd: String,
    #[serde(default)]
    max_scenes: String,
}

/// Narrate a character's next unrendered scenes, under a spending cap, with the
/// server's story style. Slow: the page waits for it.
async fn narrate(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Path((branch, character)): Path<(String, String)>,
    axum::Form(f): axum::Form<NarrateForm>,
) -> WebResult<axum::response::Response> {
    let back = format!("/s/{branch}/{}", url_enc(&character));
    if let Err(r) = app.gate(&headers, &back) {
        return Ok(r);
    }
    let live = app.live();
    let gw = live
        .gateway
        .clone()
        .ok_or_else(|| WebError("narration needs a model: check torment.toml".into()))?;
    let usd: f64 = f
        .max_usd
        .trim()
        .parse()
        .ok()
        .filter(|u: &f64| u.is_finite() && *u > 0.0)
        .ok_or_else(|| WebError("the cap must be a positive number of dollars".into()))?;
    let max_scenes: usize = match f.max_scenes.trim() {
        "" => 3,
        n => n
            .parse()
            .map_err(|_| WebError("the number of scenes must be a whole number".into()))?,
    };
    let branch: BranchId = branch
        .parse()
        .map_err(|_| WebError("not a branch id".into()))?;
    let b = app.store.branch(branch).await?;
    let wf = tn_world::load_definition(&app.store, b.world).await?;
    let profile = [wf.world.tone.trim(), live.story_content.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let run = ulid::Ulid::new().to_string();
    gw.add_cap(tn_llm::Cap {
        scope: format!("run:{run}"),
        period: tn_llm::Period::Total,
        usd,
    })?;
    let who = EntityId::from(character.as_str());
    let ctx = tn_llm::CallContext::default()
        .world(b.world.to_string())
        .branch(branch.to_string())
        .actor(who.to_string())
        .run(run);
    let narrator = tn_story::Narrator::new(gw, ctx);
    tn_story::story(
        &app.store,
        Some(&narrator),
        branch,
        &who,
        &live.story_style,
        &profile,
        max_scenes,
    )
    .await?;
    Ok(axum::response::Redirect::to(&back).into_response())
}

#[cfg(test)]
mod tests;
