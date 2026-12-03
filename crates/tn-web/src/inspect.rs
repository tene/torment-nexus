//! Inspecting and editing a world's current state: walk from place to place,
//! see who and what is where (hidden things included), what each character
//! sees, and, signed in, create, change, move and delete things.
//!
//! Edits are ordinary state-change events from a human, so they show in the log
//! and branch like everything else.

use axum::Form;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::Value;
use tn_core::{
    BranchId, Entity, EntityId, EntityKind, EventDraft, EventKind, ExitTarget, Props, Source,
    StateOp, Visibility, WorldState,
};
use tn_sim::describe::{description, look_around};
use tn_sim::recognize;

use super::{App, WebResult, esc, page};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/b/{branch}/world", get(world_page))
        .route("/b/{branch}/at/{entity}", get(entity_page))
        .route("/b/{branch}/edit", post(edit))
}

fn parse_branch(s: &str) -> WebResult<BranchId> {
    s.parse().map_err(|_| "not a branch id".to_owned().into())
}

fn link(branch: BranchId, e: &Entity) -> String {
    format!(
        "<a href='/b/{branch}/at/{}'>{}</a>",
        esc(e.id.as_str()),
        esc(&e.name)
    )
}

fn flags(e: &Entity) -> String {
    let mut f = Vec::new();
    for k in [
        "hidden",
        "invisible",
        "makes_invisible",
        "sees_invisible",
        "fixed",
        "container",
        "closed",
        "locked",
    ] {
        if e.props.get(k).and_then(Value::as_bool) == Some(true) {
            f.push(k);
        }
    }
    if e.prop_str("channel").is_some() {
        f.push("channel item");
    }
    if e.props.get("improvised").and_then(Value::as_bool) == Some(true) {
        f.push("improvised");
    }
    if f.is_empty() {
        String::new()
    } else {
        format!(" <span class=muted>({})</span>", f.join(", "))
    }
}

/// Items inside `container`, as a nested list.
fn item_tree(state: &WorldState, branch: BranchId, container: &EntityId) -> String {
    let items: Vec<&Entity> = state
        .contents(container)
        .filter(|e| e.kind == EntityKind::Item)
        .collect();
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul>");
    for i in items {
        out.push_str(&format!(
            "<li>{}{}{}</li>",
            link(branch, i),
            flags(i),
            item_tree(state, branch, &i.id)
        ));
    }
    out.push_str("</ul>");
    out
}

async fn world_page(State(app): State<App>, Path(branch): Path<String>) -> WebResult<Html<String>> {
    let id = parse_branch(&branch)?;
    let b = app.store.branch(id).await?;
    let name = app
        .store
        .worlds()
        .await?
        .into_iter()
        .find(|w| w.id == b.world)
        .map(|w| w.name)
        .unwrap_or_else(|| "World".into());
    let (_, state) = app.store.head_state(id).await?;
    let mut body = format!(
        "<h1>{}</h1><p class=muted><a href='/b/{id}'>Back to the log</a> · {} · state as of now</p><h2>Places</h2><ul>",
        esc(&name),
        esc(&b.label)
    );
    let mut places: Vec<&Entity> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Location)
        .collect();
    places.sort_by_key(|e| e.name.clone());
    for l in places {
        let people: Vec<String> = state
            .contents(&l.id)
            .filter(|e| e.kind == EntityKind::Character)
            .map(|c| esc(&c.name))
            .collect();
        body.push_str(&format!(
            "<li>{}{}</li>",
            link(id, l),
            if people.is_empty() {
                String::new()
            } else {
                format!(" <span class=muted>· {}</span>", people.join(", "))
            }
        ));
    }
    body.push_str("</ul>");
    let travelling: Vec<String> = state
        .entities
        .values()
        .filter(|e| {
            e.kind == EntityKind::Character
                && e.container
                    .as_ref()
                    .and_then(|c| state.get(c))
                    .is_some_and(|c| c.kind == EntityKind::Exit)
        })
        .map(|c| link(id, c))
        .collect();
    if !travelling.is_empty() {
        body.push_str(&format!(
            "<p>On the way somewhere: {}</p>",
            travelling.join(", ")
        ));
    }
    let channels: Vec<String> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Channel)
        .map(|c| link(id, c))
        .collect();
    if !channels.is_empty() {
        body.push_str(&format!("<h2>Channels</h2><p>{}</p>", channels.join(", ")));
    }
    Ok(page(&name, &body))
}

async fn entity_page(
    State(app): State<App>,
    headers: HeaderMap,
    Path((branch, entity)): Path<(String, String)>,
) -> WebResult<Response> {
    let id = parse_branch(&branch)?;
    let (_, state) = app.store.head_state(id).await?;
    let eid = EntityId::from(entity.as_str());
    let Some(e) = state.get(&eid) else {
        return Err(format!("nothing called {entity} exists now").into());
    };
    let signed_in = app.signed_in(&headers);
    let mut body = format!(
        "<p class=muted><a href='/b/{id}/world'>World</a> · <a href='/b/{id}'>Log</a></p>\
         <h1>{} <span class=muted>[{}] · {:?}</span></h1>",
        esc(&e.name),
        esc(e.id.as_str()),
        e.kind
    );
    if let Some(c) = e.container.as_ref().and_then(|c| state.get(c)) {
        body.push_str(&format!("<p>In: {}</p>", link(id, c)));
    }
    let desc = description(e);
    if !desc.is_empty() {
        for para in desc.split("\n\n") {
            body.push_str(&format!("<p class=prose>{}</p>", esc(para)));
        }
    }
    match e.kind {
        EntityKind::Location => body.push_str(&location_sections(&state, id, e)),
        EntityKind::Character => body.push_str(&character_sections(&state, id, e)),
        EntityKind::Exit => {
            if let Some(ExitTarget::Location { id: to }) = &e.target
                && let Some(dest) = state.get(to)
            {
                body.push_str(&format!("<p>Leads to {}{}</p>", link(id, dest), flags(e)));
            }
        }
        _ => {
            body.push_str(&flags(e));
            let inside = item_tree(&state, id, &e.id);
            if !inside.is_empty() {
                body.push_str(&format!("<h2>Inside</h2>{inside}"));
            }
        }
    }
    let props: Vec<String> = e
        .props
        .iter()
        .filter(|(k, _)| !["description", "sheet", "goals"].contains(&k.as_str()))
        .map(|(k, v)| format!("{} = {}", esc(k), esc(&v.to_string())))
        .collect();
    if !props.is_empty() {
        body.push_str(&format!(
            "<details><summary class=muted>Properties</summary><pre>{}</pre></details>",
            props.join("\n")
        ));
    }
    if signed_in {
        body.push_str(&edit_forms(&state, id, e));
    }
    Ok(page(&e.name, &body).into_response())
}

fn location_sections(state: &WorldState, branch: BranchId, loc: &Entity) -> String {
    let mut out = String::new();
    let exits: Vec<String> = state
        .contents(&loc.id)
        .filter(|e| e.kind == EntityKind::Exit)
        .map(|x| {
            let dir = x
                .prop_str("direction")
                .map(|d| format!(" ({})", esc(d)))
                .unwrap_or_default();
            let dest = match &x.target {
                Some(ExitTarget::Location { id }) => state
                    .get(id)
                    .map(|d| format!(" → {}", link(branch, d)))
                    .unwrap_or_default(),
                _ => " → (not built yet)".into(),
            };
            format!("<li>{}{dir}{dest}{}</li>", link(branch, x), flags(x))
        })
        .collect();
    if !exits.is_empty() {
        out.push_str(&format!("<h2>Ways out</h2><ul>{}</ul>", exits.join("")));
    }
    let people: Vec<&Entity> = state
        .contents(&loc.id)
        .filter(|e| e.kind == EntityKind::Character)
        .collect();
    if !people.is_empty() {
        out.push_str("<h2>People here</h2>");
        for c in people {
            out.push_str(&format!(
                "<p>{}{concealed} <span class=muted>· <a href='/s/{branch}/{cid}'>story</a> · \
                 <a href='/b/{branch}?character={cid}'>as they saw it</a></span></p>\
                 <details><summary class=muted>What {name} sees now</summary><pre>{view}</pre></details>",
                link(branch, c),
                concealed = tn_sim::visibility::summary_at(state, &loc.id)
                    .into_iter()
                    .find(|l| l.contains(&format!("[{}]", c.id)))
                    .map(|l| {
                        let why = l.split_once("] is ").map(|(_, r)| r).unwrap_or(&l);
                        format!(" <span class=muted>({})</span>", esc(why.trim_end_matches('.')))
                    })
                    .unwrap_or_default(),
                cid = esc(c.id.as_str()),
                name = esc(&c.name),
                view = esc(&recognize::for_observer(
                    state,
                    &c.id,
                    &look_around(state, &c.id)
                )),
            ));
        }
    }
    let things = item_tree(state, branch, &loc.id);
    if !things.is_empty() {
        out.push_str(&format!(
            "<h2>Things here</h2><p class=muted>Hidden and closed-away things included.</p>{things}"
        ));
    }
    out
}

fn character_sections(state: &WorldState, branch: BranchId, c: &Entity) -> String {
    let mut out = format!(
        "<p class=muted><a href='/s/{branch}/{cid}'>Story</a> · <a href='/b/{branch}?character={cid}'>Their log</a></p>",
        cid = esc(c.id.as_str())
    );
    for (label, key) in [("Sheet", "sheet"), ("Goals", "goals")] {
        if let Some(t) = c.prop_str(key).filter(|t| !t.trim().is_empty()) {
            out.push_str(&format!(
                "<h2>{label}</h2><p class=prose>{}</p>",
                esc(t.trim())
            ));
        }
    }
    let carried = item_tree(state, branch, &c.id);
    if !carried.is_empty() {
        out.push_str(&format!("<h2>Carrying</h2>{carried}"));
    }
    if !c.equipped.is_empty() {
        let worn: Vec<String> = c
            .equipped
            .iter()
            .filter_map(|(slot, i)| {
                state
                    .get(i)
                    .map(|i| format!("{} ({})", link(branch, i), esc(slot)))
            })
            .collect();
        out.push_str(&format!("<p>Wearing or holding: {}</p>", worn.join(", ")));
    }
    if state.location_of(&c.id).is_some() {
        out.push_str(&format!(
            "<details><summary class=muted>What {} sees now</summary><pre>{}</pre></details>",
            esc(&c.name),
            esc(&recognize::for_observer(
                state,
                &c.id,
                &look_around(state, &c.id)
            ))
        ));
    }
    out
}

/// Where things can be put: places, people, and containers.
fn destinations(state: &WorldState, selected: Option<&EntityId>) -> String {
    let mut opts: Vec<(String, &EntityId)> = state
        .entities
        .values()
        .filter_map(|e| {
            let label = match e.kind {
                EntityKind::Location => format!("Place: {}", e.name),
                EntityKind::Character => format!("Carried by: {}", e.name),
                EntityKind::Item
                    if e.props.get("container").and_then(Value::as_bool) == Some(true) =>
                {
                    format!("Inside: {}", e.name)
                }
                _ => return None,
            };
            Some((label, &e.id))
        })
        .collect();
    opts.sort();
    opts.iter()
        .map(|(label, id)| {
            format!(
                "<option value='{}'{}>{}</option>",
                esc(id.as_str()),
                if Some(*id) == selected {
                    " selected"
                } else {
                    ""
                },
                esc(label)
            )
        })
        .collect()
}

fn edit_forms(state: &WorldState, branch: BranchId, e: &Entity) -> String {
    let id = esc(e.id.as_str());
    let back = format!("/b/{branch}/at/{}", e.id);
    let action = format!("/b/{branch}/edit");
    let hidden = |op: &str| {
        format!(
            "<input type=hidden name=op value={op}><input type=hidden name=entity value='{id}'>\
             <input type=hidden name=back value='{}'>",
            esc(&back)
        )
    };
    let mut out = String::from("<h2>Edit</h2>");
    out.push_str(&format!(
        "<details><summary>Name and description</summary><form method=post action='{action}'>{}\
         <label>Name</label><input type=text name=name value='{}'>\
         <label>Description</label><textarea class=prose-in name=description rows=5>{}</textarea>\
         <div class=actions><button class=primary>Save</button></div></form></details>",
        hidden("describe"),
        esc(&e.name),
        esc(&description(e))
    ));
    if matches!(e.kind, EntityKind::Item | EntityKind::Character) {
        out.push_str(&format!(
            "<details><summary>Move</summary><form method=post action='{action}'>{}\
             <label>To</label><select name=container>{}</select>\
             <div class=actions><button class=primary>Move</button></div></form></details>",
            hidden("move"),
            destinations(state, e.container.as_ref())
        ));
    }
    out.push_str(&format!(
        "<details><summary>Set a property</summary><form method=post action='{action}'>{}\
         <label>Key</label><input type=text name=key placeholder='locked'>\
         <label>Value <span class=muted>(true, false, a number, text or JSON; empty removes it)</span></label>\
         <input type=text name=value placeholder='true'>\
         <div class=actions><button class=primary>Set</button></div></form></details>",
        hidden("prop")
    ));
    if matches!(e.kind, EntityKind::Location | EntityKind::Character)
        || e.props.get("container").and_then(Value::as_bool) == Some(true)
    {
        out.push_str(&format!(
            "<details><summary>Add an item {}</summary><form method=post action='{action}'>{}\
             <input type=hidden name=container value='{id}'>\
             <label>Name</label><input type=text name=name placeholder='a brass lantern' required>\
             <label>Description</label><textarea class=prose-in name=description rows=3></textarea>\
             <div class=actions>\
             <label style='margin:0'><input type=checkbox name=hidden_flag value=1> hidden</label>\
             <label style='margin:0'><input type=checkbox name=fixed value=1> fixed</label>\
             <label style='margin:0'><input type=checkbox name=container_flag value=1> container</label>\
             <label style='margin:0'><input type=checkbox name=closed value=1> closed</label>\
             <label style='margin:0'><input type=checkbox name=locked value=1> locked</label>\
             <button class=primary>Add</button></div></form></details>",
            match e.kind {
                EntityKind::Location => "here",
                EntityKind::Character => "to what they carry",
                _ => "inside",
            },
            hidden("create")
        ));
    }
    if e.kind == EntityKind::Item {
        out.push_str(&format!(
            "<form method=post action='{action}'>{}<div class=actions>\
             <button onclick=\"return confirm('Delete {}? Anything inside it stays where it was.')\">Delete</button>\
             </div></form>",
            hidden("delete"),
            esc(&e.name).replace('\'', "&#39;")
        ));
    }
    out
}

#[derive(Deserialize)]
struct EditForm {
    op: String,
    entity: String,
    #[serde(default)]
    back: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    container: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    hidden_flag: Option<String>,
    #[serde(default)]
    fixed: Option<String>,
    #[serde(default)]
    container_flag: Option<String>,
    #[serde(default)]
    closed: Option<String>,
    #[serde(default)]
    locked: Option<String>,
}

/// A fresh id from a name: "a brass lantern" becomes `brass_lantern`, then
/// `brass_lantern_2` if taken.
fn fresh_id(state: &WorldState, name: &str) -> EntityId {
    let lower = name.trim().to_lowercase();
    let base = ["a ", "an ", "the "]
        .iter()
        .find_map(|a| lower.strip_prefix(a))
        .unwrap_or(&lower);
    let mut slug: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug.trim_matches('_');
    let slug = if slug.is_empty() { "item" } else { slug };
    let mut id = EntityId::from(slug);
    let mut n = 2;
    while state.get(&id).is_some() {
        id = EntityId::from(format!("{slug}_{n}").as_str());
        n += 1;
    }
    id
}

fn parse_value(v: &str) -> Value {
    let t = v.trim();
    if t.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(t).unwrap_or_else(|_| Value::String(t.to_owned()))
}

async fn edit(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<EditForm>,
) -> WebResult<Response> {
    let back = if f.back.starts_with('/') && !f.back.starts_with("//") {
        f.back.clone()
    } else {
        format!("/b/{branch}/world")
    };
    if let Err(r) = app.gate(&headers, &back) {
        return Ok(r);
    }
    let id = parse_branch(&branch)?;
    let (_, state) = app.store.head_state(id).await?;
    let entity = EntityId::from(f.entity.as_str());
    let e = state
        .get(&entity)
        .ok_or_else(|| format!("nothing called {} exists now", f.entity))?;
    let text = |s: &str| s.replace("\r\n", "\n").trim().to_owned();
    let mut back = back;
    let ops: Vec<StateOp> = match f.op.as_str() {
        "describe" => {
            let mut ops = Vec::new();
            let name = text(&f.name);
            if !name.is_empty() && name != e.name {
                ops.push(StateOp::Rename {
                    entity: entity.clone(),
                    name,
                });
            }
            let desc = text(&f.description);
            if desc != description(e) {
                ops.push(StateOp::SetProp {
                    entity: entity.clone(),
                    key: "description".into(),
                    value: Value::String(desc),
                });
            }
            ops
        }
        "move" => vec![StateOp::MoveTo {
            entity: entity.clone(),
            container: EntityId::from(f.container.as_str()),
        }],
        "prop" => {
            let key = f.key.trim();
            if key.is_empty() {
                return Err("a property needs a key".into());
            }
            vec![StateOp::SetProp {
                entity: entity.clone(),
                key: key.to_owned(),
                value: parse_value(&f.value),
            }]
        }
        "create" => {
            let name = text(&f.name);
            if name.is_empty() {
                return Err("a new item needs a name".into());
            }
            let new = fresh_id(&state, &name);
            let mut props = Props::new();
            props.insert("description".into(), Value::String(text(&f.description)));
            for (key, on) in [
                ("hidden", &f.hidden_flag),
                ("fixed", &f.fixed),
                ("container", &f.container_flag),
                ("closed", &f.closed),
                ("locked", &f.locked),
            ] {
                if on.is_some() {
                    props.insert(key.into(), Value::Bool(true));
                }
            }
            back = format!("/b/{id}/at/{new}");
            vec![StateOp::Create {
                id: new,
                kind: EntityKind::Item,
                name,
                container: Some(EntityId::from(f.container.as_str())),
                props,
            }]
        }
        "delete" => {
            back = e
                .container
                .as_ref()
                .map(|c| format!("/b/{id}/at/{c}"))
                .unwrap_or_else(|| format!("/b/{id}/world"));
            vec![StateOp::Destroy {
                entity: entity.clone(),
            }]
        }
        other => return Err(format!("unknown edit {other}").into()),
    };
    if ops.is_empty() {
        return Ok(Redirect::to(&back).into_response());
    }
    // Check first, for a readable error.
    let mut trial = state.clone();
    trial
        .apply_all(&ops)
        .map_err(|(_, err)| format!("that change doesn't fit the world: {err}"))?;
    let now = app
        .store
        .events(
            id,
            &tn_store::EventQuery {
                after_seq: Some(app.store.head_seq(id).await?.saturating_sub(1)),
                ..Default::default()
            },
        )
        .await?
        .last()
        .map(|e| e.world_time)
        .unwrap_or_default();
    let location = state
        .location_of(&entity)
        .cloned()
        .or_else(|| (e.kind == EntityKind::Location).then(|| entity.clone()));
    let mut draft =
        EventDraft::new(now, EventKind::StateChange(ops), Visibility::System).source(Source::Human);
    if let Some(l) = location {
        draft = draft.at(l);
    }
    app.store.append(id, draft, vec![]).await?;
    Ok(Redirect::to(&back).into_response())
}
