//! Branching from the web UI (design §4.4): every branch's lineage and forks,
//! and, signed in, forking from any event (rewind), editing an event into a
//! new branch, renaming and pausing branches, and the human's levers on a
//! running world: inject an event at a place, whisper to a character, give
//! them a goal, each optionally on a fresh branch so the original stays as it
//! was.

use std::collections::BTreeMap;

use axum::Form;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use serde::Deserialize;
use tn_core::{
    Branch, BranchId, EntityId, EntityKind, Event, EventDraft, EventId, EventKind, MetaEvent,
    PerceptionDraft, Source, StateOp, Visibility, WorldId, WorldTime,
};
use tn_store::{EventQuery, Store};

use super::{App, WebResult, esc};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/b/{branch}/fork", post(fork))
        .route("/b/{branch}/settings", post(settings))
        .route("/b/{branch}/lever", post(lever))
        .route("/e/{event}/edit", post(edit_fork))
}

fn parse_branch(s: &str) -> WebResult<BranchId> {
    s.parse().map_err(|_| "not a branch id".to_owned().into())
}

/// The world time of the event at `seq` (or the latest before it).
async fn time_at(store: &Store, branch: BranchId, seq: u64) -> WebResult<WorldTime> {
    Ok(store
        .events(
            branch,
            &EventQuery {
                up_to: Some(seq),
                after_seq: Some(seq.saturating_sub(1)),
                ..Default::default()
            },
        )
        .await?
        .last()
        .map(|e| e.world_time)
        .unwrap_or(WorldTime::EPOCH))
}

/// A world's branches as a tree: each fork under the branch it came from.
pub(crate) async fn tree(store: &Store, world: WorldId) -> WebResult<String> {
    let all = store.branches(world).await?;
    let mut heads = BTreeMap::new();
    for b in &all {
        heads.insert(b.id, store.head_seq(b.id).await?);
    }
    let mut children: BTreeMap<Option<BranchId>, Vec<&Branch>> = BTreeMap::new();
    for b in &all {
        // A branch whose parent is missing shows at the top.
        let parent = b.parent.filter(|p| all.iter().any(|o| o.id == *p));
        children.entry(parent).or_default().push(b);
    }
    fn render(
        at: Option<BranchId>,
        children: &BTreeMap<Option<BranchId>, Vec<&Branch>>,
        heads: &BTreeMap<BranchId, u64>,
    ) -> String {
        let Some(kids) = children.get(&at) else {
            return String::new();
        };
        let mut out = String::from("<ul>");
        for b in kids {
            out.push_str(&format!(
                "<li><a href='/b/{}'>{}</a> <span class=muted>{} events{}{}</span>{}</li>",
                b.id,
                esc(&b.label),
                heads.get(&b.id).copied().unwrap_or(0),
                if b.parent.is_some() {
                    format!(" · forked at #{}", b.fork_seq)
                } else {
                    String::new()
                },
                if b.paused { " · paused" } else { "" },
                render(Some(b.id), children, heads)
            ));
        }
        out.push_str("</ul>");
        out
    }
    Ok(render(None, &children, &heads))
}

/// A branch's lineage and forks, and, signed in, its controls and levers.
pub(crate) async fn panel(app: &App, headers: &HeaderMap, b: &Branch) -> WebResult<String> {
    let store = &app.store;
    let mut lineage = Vec::new();
    let mut cur = b.clone();
    while let Some(p) = cur.parent {
        let parent = store.branch(p).await?;
        lineage.push(format!(
            "<a href='/b/{}'>{}</a> at #{}",
            parent.id,
            esc(&parent.label),
            cur.fork_seq
        ));
        cur = parent;
    }
    let forks: Vec<String> = store
        .branches(b.world)
        .await?
        .into_iter()
        .filter(|o| o.parent == Some(b.id))
        .map(|o| {
            format!(
                "<a href='/b/{}'>{}</a> <span class=muted>(at #{}{})</span>",
                o.id,
                esc(&o.label),
                o.fork_seq,
                if o.paused { ", paused" } else { "" }
            )
        })
        .collect();
    let mut out = String::from("<div class=branchbox>");
    if b.paused {
        out.push_str("<b>Paused.</b> ");
    }
    if lineage.is_empty() {
        out.push_str("<span class=muted>The original timeline.</span>");
    } else {
        out.push_str(&format!("Forked from {}.", lineage.join(", from ")));
    }
    if !forks.is_empty() {
        out.push_str(&format!(" Forks: {}.", forks.join(", ")));
    }
    if !app.signed_in(headers) {
        out.push_str("</div>");
        return Ok(out);
    }
    let id = b.id;
    let head = store.head_seq(id).await?;
    let (_, state) = store.head_state(id).await?;
    let mut places: Vec<_> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .collect();
    places.sort_by(|a, b| a.name.cmp(&b.name));
    let mut people: Vec<_> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character && e.container.is_some())
        .collect();
    people.sort_by(|a, b| a.name.cmp(&b.name));
    let options = |es: &[&tn_core::Entity]| {
        es.iter()
            .map(|e| {
                format!(
                    "<option value='{}'>{}</option>",
                    esc(e.id.as_str()),
                    esc(&e.name)
                )
            })
            .collect::<String>()
    };
    let (places, people) = (options(&places), options(&people));
    let lever = |op: &str, what: &str, targets: &str, placeholder: &str| {
        format!(
            "<form method=post action='/b/{id}/lever'><input type=hidden name=op value={op}>\
             <label>{what}</label><div class=row><select name=target>{targets}</select>\
             <input type=text name=text placeholder='{placeholder}'></div>\
             <div class=row><label class=inline><input type=checkbox name=fork value=1> on a new branch</label>\
             <button>{what}</button></div></form>"
        )
    };
    out.push_str(&format!(
        "<details><summary>Branch controls and levers</summary>\
         <form method=post action='/b/{id}/fork'><label>Fork</label><div class=row>\
           <input type=text name=label placeholder='Label for the new branch'>\
           <span class=muted>at #</span><input type=text name=seq value='{head}' style='width:6em'>\
           <label class=inline><input type=checkbox name=pause_old value=1> pause this one</label>\
           <button>Fork</button></div>\
           <p class=muted>The new branch shares everything up to that event and goes its own way after. To rewind, fork at an earlier event (or use the buttons on any event's page).</p></form>\
         <form method=post action='/b/{id}/settings'><label>Rename</label><div class=row>\
           <input type=hidden name=op value=rename><input type=text name=label value='{}'><button>Rename</button></div></form>\
         <form method=post action='/b/{id}/settings'><input type=hidden name=op value={}><input type=hidden name=label value=''>\
           <div class=row><button>{}</button> <span class=muted>A paused branch can be read but not run.</span></div></form>\
         {}{}{}\
         </details>",
        esc(&b.label),
        if b.paused { "resume" } else { "pause" },
        if b.paused { "Resume this branch" } else { "Pause this branch" },
        lever(
            "inject",
            "Inject an event",
            &places,
            "What everyone there sees happen"
        ),
        lever(
            "whisper",
            "Whisper",
            &people,
            "A message from outside the story"
        ),
        lever("goal", "Add a goal", &people, "The new goal, second person"),
    ));
    out.push_str("</div>");
    Ok(out)
}

/// Fork and edit forms for one event's page.
pub(crate) fn event_controls(ev: &Event) -> String {
    let id = ev.id;
    let b = ev.branch;
    let mut out = format!(
        "<h2>Branch from here</h2><div class=actions>\
         <form method=post action='/b/{b}/fork'><input type=hidden name=seq value='{}'><input type=hidden name=label value='From #{} on'>\
           <button>Fork after this event</button></form>\
         <form method=post action='/b/{b}/fork'><input type=hidden name=seq value='{}'><input type=hidden name=label value='Before #{}'>\
           <button>Fork just before it</button></form></div>",
        ev.seq,
        ev.seq,
        ev.seq.saturating_sub(1),
        ev.seq
    );
    if let Some((what, text)) = editable(&ev.kind) {
        out.push_str(&format!(
            "<form method=post action='/e/{id}/edit'><label>Edit {what} on a new branch</label>\
             <textarea name=text rows=4 class=prose-in>{}</textarea>\
             <label>Label for the new branch</label><input type=text name=label value='Edit of #{}'>\
             <label>Why (optional)</label><input type=text name=note>\
             <p class=muted>The new branch has everything before this event, then this event as edited. Nothing after it carries over, including state changes that came with it.</p>\
             <div class=actions><button class=primary>Edit and fork</button></div></form>",
            esc(text),
            ev.seq
        ));
    }
    out
}

/// What can be edited in an event, and its text now.
fn editable(kind: &EventKind) -> Option<(&'static str, &str)> {
    match kind {
        EventKind::Speech { text, .. } => Some(("what was said", text)),
        EventKind::Message { text, .. } => Some(("the message", text)),
        EventKind::Thought { text } => Some(("the thought", text)),
        EventKind::Outcome {
            public_text,
            summary,
            ..
        } => Some((
            "what happened",
            if public_text.is_empty() {
                summary
            } else {
                public_text
            },
        )),
        _ => None,
    }
}

fn back_to(path: &str) -> Response {
    Redirect::to(path).into_response()
}

#[derive(Deserialize)]
struct ForkForm {
    seq: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    pause_old: Option<String>,
}

/// Fork `parent` at `seq`, recording who did it in the new branch.
async fn new_branch(store: &Store, parent: BranchId, seq: u64, label: &str) -> WebResult<Branch> {
    let label = if label.trim().is_empty() {
        format!("Fork at #{seq}")
    } else {
        label.trim().to_owned()
    };
    let b = store.fork(parent, seq, &label).await?;
    let t = time_at(store, b.id, seq).await?;
    store
        .append(
            b.id,
            EventDraft::new(
                t,
                EventKind::Meta(MetaEvent::BranchCreated { label }),
                Visibility::System,
            )
            .source(Source::Human),
            vec![],
        )
        .await?;
    Ok(b)
}

async fn fork(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<ForkForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/b/{branch}")) {
        return Ok(r);
    }
    let id = parse_branch(&branch)?;
    let seq: u64 = f
        .seq
        .trim()
        .trim_start_matches('#')
        .parse()
        .map_err(|_| "the fork point must be an event number".to_owned())?;
    let b = new_branch(&app.store, id, seq, &f.label).await?;
    if f.pause_old.is_some() {
        crate::runs::stop(&app, id);
        app.store.set_paused(id, true).await?;
    }
    Ok(back_to(&format!("/b/{}", b.id)))
}

#[derive(Deserialize)]
struct SettingsForm {
    op: String,
    #[serde(default)]
    label: String,
}

async fn settings(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<SettingsForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/b/{branch}")) {
        return Ok(r);
    }
    let id = parse_branch(&branch)?;
    match f.op.as_str() {
        "rename" => {
            let label = f.label.trim();
            if label.is_empty() {
                return Err("a branch needs a label".into());
            }
            app.store.rename_branch(id, label).await?;
        }
        "pause" => {
            crate::runs::stop(&app, id);
            app.store.set_paused(id, true).await?;
        }
        "resume" => app.store.set_paused(id, false).await?,
        other => return Err(format!("unknown setting {other}").into()),
    }
    Ok(back_to(&format!("/b/{id}")))
}

#[derive(Deserialize)]
struct LeverForm {
    op: String,
    target: String,
    text: String,
    #[serde(default)]
    fork: Option<String>,
}

async fn lever(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<LeverForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/b/{branch}")) {
        return Ok(r);
    }
    let mut id = parse_branch(&branch)?;
    let text = f.text.replace("\r\n", "\n").trim().to_owned();
    if text.is_empty() {
        return Err("say what happens".into());
    }
    let store = &app.store;
    if f.fork.is_some() {
        let head = store.head_seq(id).await?;
        let what = match f.op.as_str() {
            "inject" => "Injected",
            "whisper" => "Whispered",
            _ => "New goal",
        };
        let short: String = text.chars().take(40).collect();
        id = new_branch(store, id, head, &format!("{what}: {short}"))
            .await?
            .id;
    }
    let (head, state) = store.head_state(id).await?;
    let now = time_at(store, id, head).await?;
    let target = EntityId::from(f.target.as_str());
    let name = state
        .get(&target)
        .map(|e| e.name.clone())
        .ok_or_else(|| format!("nothing called {} exists here", f.target))?;
    let kind = state.get(&target).map(|e| e.kind);
    let note = match (f.op.as_str(), kind) {
        ("inject", Some(EntityKind::Location)) => {
            let perceptions: Vec<PerceptionDraft> = state
                .contents(&target)
                .filter(|e| e.kind == EntityKind::Character)
                .map(|c| {
                    PerceptionDraft::full(
                        c.id.clone(),
                        tn_core::Sense::Sight,
                        tn_sim::recognize::for_observer(&state, &c.id, &text),
                    )
                })
                .collect();
            store
                .append(
                    id,
                    EventDraft::new(
                        now,
                        EventKind::Outcome {
                            summary: text.clone(),
                            public_text: text.clone(),
                            hidden_truth: None,
                            duration: None,
                        },
                        Visibility::Perceivable,
                    )
                    .at(target.clone())
                    .source(Source::Human),
                    perceptions,
                )
                .await?;
            format!("Human, at {name}: {text}")
        }
        ("whisper", Some(EntityKind::Character)) => {
            store
                .append(
                    id,
                    EventDraft::new(
                        now,
                        EventKind::Meta(MetaEvent::Whisper {
                            to: target.clone(),
                            text: text.clone(),
                        }),
                        Visibility::private(target.clone()),
                    )
                    .source(Source::Human),
                    vec![],
                )
                .await?;
            format!("Human whispers to {name}: {text}")
        }
        ("goal", Some(EntityKind::Character)) => {
            let goals = state
                .get(&target)
                .and_then(|c| c.prop_str("goals"))
                .unwrap_or("")
                .trim()
                .to_owned();
            store
                .append(
                    id,
                    EventDraft::new(
                        now,
                        EventKind::StateChange(vec![StateOp::SetProp {
                            entity: target.clone(),
                            key: "goals".into(),
                            value: serde_json::json!(format!("{goals}\n\n{text}").trim()),
                        }]),
                        Visibility::System,
                    )
                    .by(target.clone())
                    .source(Source::Human),
                    vec![],
                )
                .await?;
            format!("Human adds a goal for {name}: {text}")
        }
        (op, _) => return Err(format!("can't {op} {name}").into()),
    };
    store
        .append(
            id,
            EventDraft::new(
                now,
                EventKind::Meta(MetaEvent::Inject { note }),
                Visibility::System,
            )
            .source(Source::Human),
            vec![],
        )
        .await?;
    Ok(back_to(&format!("/b/{id}")))
}

#[derive(Deserialize)]
struct EditForm {
    text: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    note: String,
}

/// Fork just before an event and write it again, edited, on the new branch.
async fn edit_fork(
    State(app): State<App>,
    headers: HeaderMap,
    Path(event): Path<String>,
    Form(f): Form<EditForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/e/{event}")) {
        return Ok(r);
    }
    let store = &app.store;
    let id: EventId = event.parse().map_err(|_| "not an event id".to_owned())?;
    let ev = store
        .event(id)
        .await?
        .ok_or_else(|| "no such event".to_owned())?;
    let Some((_, old)) = editable(&ev.kind) else {
        return Err("only speech, messages, thoughts and outcomes can be edited".into());
    };
    let old = old.to_owned();
    let new = f.text.replace("\r\n", "\n").trim().to_owned();
    if new.is_empty() {
        return Err("the edited text is empty".into());
    }
    if ev.seq == 0 {
        return Err("the first event can't be edited".into());
    }
    let label = if f.label.trim().is_empty() {
        format!("Edit of #{}", ev.seq)
    } else {
        f.label.clone()
    };
    let b = new_branch(store, ev.branch, ev.seq - 1, &label).await?;
    let kind = match ev.kind.clone() {
        EventKind::Speech {
            speaker,
            volume,
            to,
            ..
        } => EventKind::Speech {
            speaker,
            text: new.clone(),
            volume,
            to,
        },
        EventKind::Message { channel, .. } => EventKind::Message {
            channel,
            text: new.clone(),
        },
        EventKind::Thought { .. } => EventKind::Thought { text: new.clone() },
        EventKind::Outcome {
            summary,
            public_text,
            hidden_truth,
            duration,
        } => EventKind::Outcome {
            summary: if public_text.is_empty() {
                new.clone()
            } else {
                summary
            },
            public_text: if public_text.is_empty() {
                public_text
            } else {
                new.clone()
            },
            hidden_truth,
            duration,
        },
        _ => unreachable!("checked editable"),
    };
    // What each observer perceived, with the old words swapped for the new.
    let perceptions: Vec<PerceptionDraft> = store
        .perceptions_of(ev.id)
        .await?
        .into_iter()
        .map(|p| PerceptionDraft {
            observer: p.observer,
            channel: p.channel,
            fidelity: p.fidelity,
            text: p.text.replace(&old, &new),
        })
        .collect();
    let mut draft =
        EventDraft::new(ev.world_time, kind, ev.visibility.clone()).source(Source::Human);
    draft.location = ev.location.clone();
    draft.actor = ev.actor.clone();
    draft.caused_by = ev.caused_by;
    store.append(b.id, draft, perceptions).await?;
    store
        .append(
            b.id,
            EventDraft::new(
                ev.world_time,
                EventKind::Meta(MetaEvent::HumanEdit {
                    replaced: ev.id,
                    note: f.note.trim().to_owned(),
                }),
                Visibility::System,
            )
            .source(Source::Human),
            vec![],
        )
        .await?;
    Ok(back_to(&format!("/b/{}?all=1", b.id)))
}
