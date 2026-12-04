//! Making worlds from the web UI: describe a world, let the model write the
//! world file, review and edit it, regenerate or revise it by instruction, then
//! import it.
//!
//! Everything here changes the record or spends money, so it needs the
//! password. Without one configured, these pages say how to enable them and
//! the rest of the UI stays read-only.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::extract::{FromRef, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, extract::Query};
use serde::Deserialize;
use tn_llm::{CallContext, Cap, Gateway, Period};
use tn_store::{Store, WorldDraft};
use tn_world::generate::{self, check};

use super::{WebResult, esc, page};

const COOKIE: &str = "tn_session";

/// What the web UI runs with.
#[derive(Clone)]
pub struct App {
    pub store: Store,
    /// Settings that the settings page can change while the server runs.
    live: Arc<RwLock<Live>>,
    /// The session cookie value, fresh each time the server starts.
    session: String,
    /// Simulations running in this server, by branch.
    pub(crate) runs: crate::runs::Runs,
    /// The config file the settings page edits, if the server has one.
    pub(crate) config_path: Option<PathBuf>,
    /// The password came from `TN_WEB_PASSWORD`, so the file doesn't set it.
    pub(crate) password_from_env: bool,
}

/// Settings that can change while the server runs.
#[derive(Clone, Default)]
pub(crate) struct Live {
    /// For world generation and runs. Without one, drafts can still be written by hand.
    pub gateway: Option<Arc<Gateway>>,
    /// Why there is no gateway, if building it failed.
    pub gateway_error: Option<String>,
    /// Required to change anything. Without one, the UI is read-only.
    pub password: Option<String>,
    /// Spending cap for each generate, regenerate or revise.
    pub generation_max_usd: f64,
    /// How stories are narrated from the story pages.
    pub story_style: tn_story::Style,
    /// Content guidance for narration, added to each world's own tone.
    pub story_content: String,
}

impl App {
    pub fn read_only(store: Store) -> Self {
        Self::new(store, None, None)
    }

    pub fn new(store: Store, gateway: Option<Arc<Gateway>>, password: Option<String>) -> Self {
        Self {
            store,
            live: Arc::new(RwLock::new(Live {
                gateway,
                password: password.filter(|p| !p.is_empty()),
                generation_max_usd: 2.0,
                ..Default::default()
            })),
            session: ulid::Ulid::new().to_string(),
            runs: Default::default(),
            config_path: None,
            password_from_env: false,
        }
    }

    /// Narration and generation settings from the config file.
    pub fn with_settings(
        self,
        generation_max_usd: f64,
        style: tn_story::Style,
        content: String,
    ) -> Self {
        {
            let mut l = self.live.write().unwrap();
            l.generation_max_usd = generation_max_usd;
            l.story_style = style;
            l.story_content = content;
        }
        self
    }

    /// Let the settings page edit `path`, the file the server was started
    /// with. `password_from_env`: the password came from the environment, so
    /// the file's password is ignored.
    pub fn with_config_file(mut self, path: PathBuf, password_from_env: bool) -> Self {
        self.config_path = Some(path);
        self.password_from_env = password_from_env;
        self
    }

    pub(crate) fn live(&self) -> Live {
        self.live.read().unwrap().clone()
    }

    pub(crate) fn set_live(&self, live: Live) {
        *self.live.write().unwrap() = live;
    }

    pub fn gateway(&self) -> Option<Arc<Gateway>> {
        self.live.read().unwrap().gateway.clone()
    }

    fn password(&self) -> Option<String> {
        self.live.read().unwrap().password.clone()
    }

    pub(crate) fn signed_in(&self, headers: &HeaderMap) -> bool {
        self.password().is_some()
            && headers
                .get_all(header::COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(';'))
                .filter_map(|kv| kv.trim().split_once('='))
                .any(|(k, v)| k == COOKIE && v == self.session)
    }

    /// Ok if signed in, otherwise the page to show instead.
    pub(crate) fn gate(&self, headers: &HeaderMap, next: &str) -> Result<(), Response> {
        if self.signed_in(headers) {
            return Ok(());
        }
        if self.password().is_none() {
            return Err((
                StatusCode::FORBIDDEN,
                page(
                    "Read-only",
                    "<h1>Read-only</h1><p>Making and changing worlds needs a password. Set <code>TN_WEB_PASSWORD</code> \
                     in the environment (or <code>[web] password</code> in <code>torment.toml</code>) and restart \
                     <code>tn serve</code>.</p>",
                ),
            )
                .into_response());
        }
        Err(Redirect::to(&format!("/login?next={}", urlencode(next))).into_response())
    }
}

impl FromRef<App> for Store {
    fn from_ref(app: &App) -> Store {
        app.store.clone()
    }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Only local paths, so a login link can't send someone elsewhere.
fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n) if n.starts_with('/') && !n.starts_with("//") => n.to_owned(),
        _ => "/".into(),
    }
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/new", get(new_page).post(create))
        .route("/drafts", get(drafts_page))
        .route("/draft/{id}", get(draft_page).post(draft_action))
        .route("/w/{world}/delete", post(delete_world))
}

/// The button on the worlds list that deletes one, after asking.
pub(crate) fn delete_button(w: &tn_core::World) -> String {
    format!(
        "<form method=post action='/w/{}/delete'><button class=danger data-name='{}' \
         onclick=\"return confirm('Delete ' + this.dataset.name + ' and all its branches? This can\\'t be undone.')\">\
         Delete world</button></form>",
        w.id,
        esc(&w.name)
    )
}

async fn delete_world(
    State(app): State<App>,
    headers: HeaderMap,
    Path(world): Path<String>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, "/") {
        return Ok(r);
    }
    let id: tn_core::WorldId = world.parse().map_err(|_| "not a world id".to_owned())?;
    let branches = app.store.branches(id).await?;
    // A run still going would write into the deleted world: pause it first.
    let running: Vec<String> = {
        let runs = app.runs.lock().unwrap();
        branches
            .iter()
            .filter(|b| runs.get(&b.id).is_some_and(|r| r.ended.is_none()))
            .map(|b| b.label.clone())
            .collect()
    };
    if !running.is_empty() {
        for b in &branches {
            crate::runs::stop(&app, b.id);
        }
        return Ok((
            StatusCode::CONFLICT,
            page(
                "Still running",
                &format!(
                    "<h1>Still running</h1><p>This world has a run going on {}. I've asked it to pause after \
                     its current beat; delete the world again once it has stopped.</p><p><a href='/'>Back to worlds</a></p>",
                    esc(&running.join(", "))
                ),
            ),
        )
            .into_response());
    }
    app.store.delete_world(id).await?;
    {
        let mut runs = app.runs.lock().unwrap();
        for b in &branches {
            runs.remove(&b.id);
        }
    }
    Ok(Redirect::to("/").into_response())
}

#[derive(Deserialize)]
struct Next {
    next: Option<String>,
}

async fn login_page(Query(q): Query<Next>) -> Html<String> {
    page(
        "Sign in",
        &format!(
            "<h1>Sign in</h1><form method=post action='/login'><input type=hidden name=next value='{}'>\
             <label for=pw>Password</label><input type=password id=pw name=password autofocus>\
             <div class=actions><button class=primary>Sign in</button></div></form>",
            esc(&safe_next(q.next.as_deref()))
        ),
    )
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
    next: Option<String>,
}

async fn login(State(app): State<App>, Form(f): Form<LoginForm>) -> Response {
    let ok = app.password().is_some_and(|p| p == f.password);
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            page(
                "Sign in",
                "<h1>Sign in</h1><p class=problem>Wrong password.</p><p><a href='/login'>Try again</a></p>",
            ),
        )
            .into_response();
    }
    let mut resp = Redirect::to(&safe_next(f.next.as_deref())).into_response();
    let cookie = format!(
        "{COOKIE}={}; Path=/; HttpOnly; SameSite=Strict",
        app.session
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

async fn logout() -> Response {
    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("tn_session=; Path=/; Max-Age=0"),
    );
    resp
}

/// Disable the buttons and say so while a slow request runs.
pub(crate) const WORKING: &str = "<p id=working>Working… the model can take a minute or two.</p>\
<script>document.querySelectorAll('form.gen').forEach(f=>f.addEventListener('submit',()=>{\
f.querySelectorAll('button').forEach(b=>setTimeout(()=>b.disabled=true,0));\
document.getElementById('working').style.display='block';}));</script>";

async fn new_page(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Err(r) = app.gate(&headers, "/new") {
        return r;
    }
    let note = if app.gateway().is_some() {
        "Describe the world you want: the setting, who is in it, what they want, and what should make it interesting. \
         The model writes a world file you can review, edit and revise before importing."
    } else {
        "No model is configured for generation, so this starts an empty draft to write by hand. Configure a \
         <code>worldbuild</code> role in <code>torment.toml</code> to generate."
    };
    page(
        "New world",
        &format!(
            "<h1>New world</h1><p class=muted>{note}</p><form class=gen method=post action='/new'>\
             <label for=d>Description</label>\
             <textarea class=prose-in id=d name=description rows=8 required placeholder='A lighthouse on a storm-bound island. \
             The keeper is hiding a shipwreck survivor; a customs officer arrives to search the island...'></textarea>\
             {}<div class=actions><button class=primary>Generate</button></div></form>{WORKING}",
            model_select(&app)
        ),
    )
    .into_response()
}

#[derive(Deserialize)]
struct NewForm {
    description: String,
    /// A model profile, or empty for the worldbuild role's.
    #[serde(default)]
    profile: String,
}

/// A dropdown of model profiles for generation, defaulting to the role's.
pub(crate) fn model_select(app: &App) -> String {
    let Some(gw) = app.gateway() else {
        return String::new();
    };
    let default = ["worldbuild", "narrator", "ask", "player"]
        .iter()
        .find_map(|r| gw.profile_for_role(r))
        .map(str::to_owned);
    let mut opts = format!(
        "<option value=''>Default{}</option>",
        default
            .as_ref()
            .map(|d| format!(
                " ({}: {})",
                esc(d),
                esc(&gw
                    .profiles()
                    .into_iter()
                    .find(|(n, _)| n == d)
                    .map(|(_, p)| p.model)
                    .unwrap_or_default())
            ))
            .unwrap_or_default()
    );
    for (name, p) in gw.profiles() {
        opts.push_str(&format!(
            "<option value='{}'>{} ({} on {})</option>",
            esc(&name),
            esc(&name),
            esc(&p.model),
            esc(&p.backend)
        ));
    }
    format!(
        "<label for=profile>Model</label><select id=profile name=profile>{opts}</select>          <a class=muted href='/settings'>models and settings</a>"
    )
}

async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    Form(f): Form<NewForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, "/new") {
        return Ok(r);
    }
    let draft = app.store.create_draft(f.description.trim()).await?;
    if app.gateway().is_some() {
        regenerate(&app, &draft, f.description.trim(), None, None, &f.profile).await?;
    }
    Ok(Redirect::to(&format!("/draft/{}", draft.id)).into_response())
}

/// Generate (or revise) and save the result, keeping the text even if it
/// doesn't load.
async fn regenerate(
    app: &App,
    draft: &WorldDraft,
    description: &str,
    current: Option<&str>,
    instructions: Option<&str>,
    profile: &str,
) -> WebResult<()> {
    let Some(gw) = app.gateway() else {
        return Err("No model is configured for world generation.".into());
    };
    let run = format!("worldgen:{}:{}", draft.id, ulid::Ulid::new());
    gw.add_cap(Cap {
        scope: format!("run:{run}"),
        period: Period::Total,
        usd: app.live().generation_max_usd,
    })
    .map_err(|e| e.to_string())?;
    let ctx = CallContext::default().run(run);
    match generate::generate(
        &gw,
        &ctx,
        description,
        current,
        instructions,
        Some(profile.trim()).filter(|p| !p.is_empty()),
    )
    .await
    {
        Ok(g) => {
            app.store
                .update_draft(&draft.id, description, &g.toml, g.problem.as_deref())
                .await?;
        }
        Err(e) => {
            // Keep what was there and say what went wrong.
            let toml = current.unwrap_or(&draft.toml);
            app.store
                .update_draft(
                    &draft.id,
                    description,
                    toml,
                    Some(&format!("Generation failed: {e}")),
                )
                .await?;
        }
    }
    Ok(())
}

async fn drafts_page(State(app): State<App>, headers: HeaderMap) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, "/drafts") {
        return Ok(r);
    }
    let mut body = String::from("<h1>Drafts</h1><p><a href='/new'>New world</a></p>");
    let drafts = app.store.drafts().await?;
    if drafts.is_empty() {
        body.push_str("<p class=muted>No drafts yet.</p>");
    }
    body.push_str("<ul>");
    for d in drafts {
        let name = tn_world::WorldFile::parse(&d.toml)
            .map(|w| w.world.name)
            .unwrap_or_else(|_| "(untitled)".into());
        let status = match (&d.world, &d.problem) {
            (Some(_), _) => "imported",
            (None, Some(_)) => "doesn't load yet",
            (None, None) => "ready to import",
        };
        let about: String = d.description.chars().take(140).collect();
        body.push_str(&format!(
            "<li><a href='/draft/{}'>{}</a> <span class=muted>{status} · {}</span></li>",
            d.id,
            esc(&name),
            esc(&about)
        ));
    }
    body.push_str("</ul>");
    Ok(page("Drafts", &body).into_response())
}

async fn draft_page(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/draft/{id}")) {
        return Ok(r);
    }
    let Some(d) = app.store.draft(&id).await? else {
        return Ok((
            StatusCode::NOT_FOUND,
            page("Not found", "<p>No such draft.</p>"),
        )
            .into_response());
    };
    let status = match &d.problem {
        Some(p) if p.starts_with("Generation failed") => format!("<p class=problem>{}</p>", esc(p)),
        Some(p) => format!("<p class=problem>This doesn't load yet: {}</p>", esc(p)),
        None => match tn_world::WorldFile::parse(&d.toml) {
            Ok(w) => format!(
                "<p class=ok>Loads: {} locations, {} characters, {} items, {} channels, {} watchers.</p>",
                w.locations.len(),
                w.characters.len(),
                w.items.len(),
                w.channels.len(),
                w.watchers.len()
            ),
            Err(_) => String::new(),
        },
    };
    let imported = d
        .world
        .as_ref()
        .map(|w| {
            format!(
                "<p class=ok>Imported as a world (id <code>{}</code>). Importing again makes another copy.</p>",
                esc(w)
            )
        })
        .unwrap_or_default();
    let gen_note = if app.gateway().is_some() {
        ""
    } else {
        "<p class=muted>No model is configured, so regenerating and revising are unavailable.</p>"
    };
    let body = format!(
        "<h1>Draft world</h1>{imported}{status}\
         <form class=gen method=post action='/draft/{id}'>\
         <label for=d>Description</label><textarea class=prose-in id=d name=description rows=4>{desc}</textarea>\
         <label for=t>World file</label><textarea id=t name=toml rows=36 spellcheck=false>{toml}</textarea>\
         <div class=actions>\
           <button class=primary name=action value=import>Import</button>\
           <button name=action value=save>Save and check</button>\
           <button name=action value=regenerate>Regenerate from description</button>\
           <button name=action value=delete formnovalidate>Delete draft</button>\
         </div>\
         <label for=i>Revise with instructions</label>\
         <textarea class=prose-in id=i name=instructions rows=3 placeholder='Add a second island reachable at low tide. Make the officer an NPC.'></textarea>\
         <div class=actions><button name=action value=revise>Revise</button></div>\
         {models}</form>{gen_note}{WORKING}\
         <p class=muted>The format is described in <code>docs/world-format.md</code>.</p>",
        id = esc(&d.id),
        desc = esc(&d.description),
        toml = esc(&d.toml),
        models = model_select(&app),
    );
    Ok(page("Draft world", &body).into_response())
}

#[derive(Deserialize)]
struct DraftForm {
    action: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    toml: String,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    profile: String,
}

async fn draft_action(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<DraftForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/draft/{id}")) {
        return Ok(r);
    }
    let Some(d) = app.store.draft(&id).await? else {
        return Ok((
            StatusCode::NOT_FOUND,
            page("Not found", "<p>No such draft.</p>"),
        )
            .into_response());
    };
    // Browsers send CRLF from textareas.
    let toml = f.toml.replace("\r\n", "\n");
    let description = f.description.replace("\r\n", "\n");
    let description = description.trim();
    let back = Redirect::to(&format!("/draft/{id}")).into_response();
    match f.action.as_str() {
        "save" => {
            let problem = check(&toml).err();
            app.store
                .update_draft(&id, description, &toml, problem.as_deref())
                .await?;
            Ok(back)
        }
        "regenerate" => {
            regenerate(&app, &d, description, None, None, &f.profile).await?;
            Ok(back)
        }
        "revise" => {
            regenerate(
                &app,
                &d,
                description,
                Some(&toml),
                Some(&f.instructions),
                &f.profile,
            )
            .await?;
            Ok(back)
        }
        "import" => match check(&toml) {
            Err(problem) => {
                app.store
                    .update_draft(&id, description, &toml, Some(&problem))
                    .await?;
                Ok(back)
            }
            Ok(wf) => {
                app.store
                    .update_draft(&id, description, &toml, None)
                    .await?;
                let (world, branch) = tn_world::import(&app.store, &wf).await?;
                app.store
                    .mark_draft_imported(&id, &world.id.to_string())
                    .await?;
                Ok(Redirect::to(&format!("/b/{}", branch.id)).into_response())
            }
        },
        "delete" => {
            app.store.delete_draft(&id).await?;
            Ok(Redirect::to("/drafts").into_response())
        }
        other => Err(format!("unknown action {other}").into()),
    }
}
