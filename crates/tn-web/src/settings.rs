//! The settings page: edit `torment.toml` from the browser (roles, model
//! profiles, backends, budget, or the whole file) and apply it without a
//! restart. Edits keep the file's comments; each is checked before it is
//! written, and a bad one leaves the file as it was. Model fields offer a
//! searchable list of what each backend's models endpoint reports.
//!
//! Runs already going keep the models they started with; new runs,
//! generations and narration use the new settings. Changing the database path
//! still needs a restart.

use std::sync::Arc;

use axum::Form;
use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use serde::Deserialize;
use tn_config::{Edit, TormentConfig};
use tn_llm::{BackendType, Gateway};

use super::{App, WebResult, esc, page};

/// Roles the engine uses, with what each is for.
const ROLES: &[(&str, &str)] = &[
    ("player", "characters' minds"),
    ("location", "minor characters (mind = \"npc\")"),
    ("resolver", "the referee"),
    ("review", "second looks at big rulings"),
    ("narrator", "story narration"),
    ("worldbuild", "world generation and new places"),
    ("judge", "judging deeds against watchers"),
    ("faction", "factions' offscreen turns"),
    ("director", "the story director"),
    ("summarize", "memory consolidation"),
    ("embedding", "memory recall embeddings"),
    ("ask", "tn ask"),
];

const EFFORTS: &[&str] = &["", "low", "medium", "high", "xhigh", "max"];

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/settings", get(settings_page).post(save))
        .route("/settings/models", get(models))
}

/// Apply a parsed config to the running server.
pub(crate) async fn reload(app: &App, cfg: &TormentConfig) {
    let mut live = app.live();
    match Gateway::from_config(&cfg.llm, Arc::new(app.store.clone())).await {
        Ok(g) => {
            live.gateway = Some(Arc::new(g));
            live.gateway_error = None;
        }
        Err(e) => {
            live.gateway = None;
            live.gateway_error = Some(e.to_string());
        }
    }
    live.generation_max_usd = cfg.web.generation_max_usd;
    live.story_style = cfg.story.style.clone();
    live.story_content = cfg.story.content.clone();
    // Never lock everyone out: a file without a password keeps the current one.
    if !app.password_from_env
        && let Some(p) = cfg.web.password.clone().filter(|p| !p.is_empty())
    {
        live.password = Some(p);
    }
    app.set_live(live);
}

#[derive(Deserialize)]
struct Shown {
    saved: Option<String>,
}

async fn settings_page(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<Shown>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, "/settings") {
        return Ok(r);
    }
    let Some(path) = app.config_path.clone() else {
        return Ok(page(
            "Settings",
            "<h1>Settings</h1><p class=muted>This server wasn't started with a config file, so there is nothing to edit here.</p>",
        )
        .into_response());
    };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut body = format!(
        "<h1>Settings</h1><p class=muted>Editing <code>{}</code>. Changes apply as soon as they are saved: new runs, \
         world generation and narration use them; runs already going keep the models they started with. \
         Comments in the file are kept. Changing the database path needs a restart.</p>",
        esc(&path.display().to_string())
    );
    if let Some(s) = q.saved {
        body.push_str(&format!("<p class=ok>Saved: {}.</p>", esc(&s)));
    }
    if let Some(e) = app.live().gateway_error {
        body.push_str(&format!(
            "<p class=problem>Models are off until this is fixed: {}</p>",
            esc(&e)
        ));
    }
    match TormentConfig::parse(&text) {
        Ok(cfg) => body.push_str(&forms(&cfg)),
        Err(e) => body.push_str(&format!(
            "<p class=problem>The file doesn't load, so only the raw editor is available: {}</p>",
            esc(&format!("{e:#}"))
        )),
    }
    body.push_str(&format!(
        "<h2>The whole file</h2><form method=post action='/settings'><input type=hidden name=op value=raw>\
         <textarea name=text rows=30 spellcheck=false>{}</textarea>\
         <div class=actions><button class=primary>Save the file</button></div></form>",
        esc(&text)
    ));
    body.push_str(SCRIPT);
    Ok(page("Settings", &body).into_response())
}

fn options(values: &[String], selected: &str) -> String {
    values
        .iter()
        .map(|v| {
            format!(
                "<option value='{0}'{1}>{0}</option>",
                esc(v),
                if v == selected { " selected" } else { "" }
            )
        })
        .collect()
}

fn num(v: Option<f64>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

/// The structured forms: roles, profiles, backends, budget.
fn forms(cfg: &TormentConfig) -> String {
    let llm = &cfg.llm;
    let profiles: Vec<String> = llm.models.keys().cloned().collect();
    let backends: Vec<String> = llm.backends.keys().cloned().collect();
    let mut out = String::new();

    // Roles.
    out.push_str("<h2>Roles</h2><form method=post action='/settings'><input type=hidden name=op value=roles><table class=log><tbody>");
    let mut roles: Vec<(String, String)> = ROLES
        .iter()
        .map(|(r, d)| (r.to_string(), d.to_string()))
        .collect();
    for r in llm.roles.keys() {
        if !roles.iter().any(|(n, _)| n == r) {
            roles.push((r.clone(), String::new()));
        }
    }
    for (role, about) in roles {
        let current = llm.roles.get(&role).cloned().unwrap_or_default();
        out.push_str(&format!(
            "<tr><td class=a>{}</td><td><select name='role.{}'><option value=''>(unset)</option>{}</select></td><td class=muted>{}</td></tr>",
            esc(&role),
            esc(&role),
            options(&profiles, &current),
            esc(&about)
        ));
    }
    out.push_str(
        "</tbody></table><div class=actions><button class=primary>Save roles</button></div></form>",
    );

    // Profiles.
    out.push_str(
        "<h2>Model profiles</h2><p class=muted>A model on a backend, with prices for budgeting (dollars per million tokens). \
         The model field lists what the backend offers: start typing to search.</p>",
    );
    let profile_form = |i: usize, name: Option<&str>, p: Option<&tn_llm::ModelProfile>| {
        let backend = p
            .map(|p| p.backend.clone())
            .unwrap_or_else(|| backends.first().cloned().unwrap_or_default());
        let effort = p.and_then(|p| p.effort.clone()).unwrap_or_default();
        let efforts: String = EFFORTS
            .iter()
            .map(|e| {
                format!(
                    "<option value='{e}'{}>{}</option>",
                    if *e == effort { " selected" } else { "" },
                    if e.is_empty() { "(default)" } else { e }
                )
            })
            .collect();
        format!(
            "<form method=post action='/settings' class='profile setting'>\
             <input type=hidden name=op value=profile>\
             <div class=row>{name_field}\
               <select name=backend>{backends}</select>\
               <input type=text name=model list=dl{i} value='{model}' placeholder='model' autocomplete=off>\
               <datalist id=dl{i}></datalist>\
               <button class=load>List models</button> <span class='st muted'></span></div>\
             <div class=row><span class=muted>input $</span><input type=text name=input value='{input}' class=n>\
               <span class=muted>output $</span><input type=text name=output value='{output}' class=n>\
               <span class=muted>cache read $</span><input type=text name=cache_read value='{cache}' class=n placeholder='10%'>\
               <span class=muted>max output</span><input type=text name=max_output_tokens value='{max}' class=n>\
               <span class=muted>effort</span><select name=effort>{efforts}</select>\
               <span class=muted>timeout s</span><input type=text name=timeout_secs value='{timeout}' class=n placeholder='backend'>\
               <button class=primary>{save}</button>{delete}</div></form>",
            name_field = match name {
                Some(n) => format!(
                    "<input type=hidden name=name value='{0}'><b>{0}</b>",
                    esc(n)
                ),
                None =>
                    "<input type=text name=name placeholder='new profile name' class='n w'>".into(),
            },
            backends = options(&backends, &backend),
            model = esc(p.map(|p| p.model.as_str()).unwrap_or("")),
            input = num(p.map(|p| p.price.input)),
            output = num(p.map(|p| p.price.output)),
            cache = num(p.and_then(|p| p.price.cache_read)),
            max = p.map(|p| p.max_output_tokens).unwrap_or(8000),
            timeout = p
                .and_then(|p| p.timeout_secs)
                .map(|t| t.to_string())
                .unwrap_or_default(),
            save = if name.is_some() {
                "Save"
            } else {
                "Add profile"
            },
            delete = match name {
                Some(n) => format!(" <button name=delete value='{}'>Delete</button>", esc(n)),
                None => String::new(),
            },
        )
    };
    for (i, (name, p)) in llm.models.iter().enumerate() {
        out.push_str(&profile_form(i, Some(name), Some(p)));
    }
    out.push_str(&profile_form(llm.models.len(), None, None));

    // Backends.
    out.push_str("<h2>Backends</h2><p class=muted>API keys are never stored in the file: name the environment variable that holds one.</p>");
    let backend_form = |name: Option<&str>, b: Option<&tn_llm::BackendConfig>| {
        let kind = match b.map(|b| b.kind) {
            Some(BackendType::Anthropic) => "anthropic",
            _ => "openai_compatible",
        };
        let key = match (name, b) {
            (Some(n), Some(b)) => match b.api_key(n) {
                Ok(Some(_)) => "<span class=muted>key found</span>".to_owned(),
                Ok(None) => "<span class=muted>no key configured</span>".to_owned(),
                Err(e) => format!("<span class=hidden>{}</span>", esc(&e.to_string())),
            },
            _ => String::new(),
        };
        format!(
            "<form method=post action='/settings' class='backend setting'><input type=hidden name=op value=backend>\
             <div class=row>{name_field}\
               <select name=kind><option value=anthropic{a}>anthropic</option><option value=openai_compatible{o}>openai_compatible</option></select>\
               <input type=text name=base_url value='{url}' placeholder='base URL (https://api.anthropic.com by default for anthropic)'></div>\
             <div class=row><span class=muted>key in $</span><input type=text name=api_key_env value='{env}' class='n w' placeholder='ENV_VAR'> {key}\
               <span class=muted>at once</span><input type=text name=max_concurrency value='{conc}' class=n>\
               <span class=muted>timeout s</span><input type=text name=timeout_secs value='{timeout}' class=n placeholder='1800'>\
               <button class=primary>{save}</button>{extra}</div></form>",
            name_field = match name {
                Some(n) => format!(
                    "<input type=hidden name=name value='{0}'><b>{0}</b>",
                    esc(n)
                ),
                None =>
                    "<input type=text name=name placeholder='new backend name' class='n w'>".into(),
            },
            a = if kind == "anthropic" { " selected" } else { "" },
            o = if kind == "openai_compatible" {
                " selected"
            } else {
                ""
            },
            url = esc(b.and_then(|b| b.base_url.as_deref()).unwrap_or("")),
            env = esc(b.and_then(|b| b.api_key_env.as_deref()).unwrap_or("")),
            conc = b.map(|b| b.max_concurrency).unwrap_or(4),
            // Blank for the default, so saving doesn't pin it.
            timeout = b
                .map(|b| b.timeout_secs)
                .filter(|t| *t != 1800)
                .map(|t| t.to_string())
                .unwrap_or_default(),
            save = if name.is_some() {
                "Save"
            } else {
                "Add backend"
            },
            extra = match name {
                Some(n) => format!(
                    " <button name=delete value='{0}'>Delete</button> <button class=probe data-backend='{0}'>List models</button> <span class='st muted'></span>",
                    esc(n)
                ),
                None => String::new(),
            },
        )
    };
    for (name, b) in &llm.backends {
        out.push_str(&backend_form(Some(name), Some(b)));
    }
    out.push_str(&backend_form(None, None));

    // Budget.
    out.push_str(&format!(
        "<h2>Budget</h2><form method=post action='/settings'><input type=hidden name=op value=budget>\
         <div class=row><span class=muted>per day $</span><input type=text name=daily_usd value='{}' class=n>\
         <span class=muted>per month $</span><input type=text name=monthly_usd value='{}' class=n>\
         <span class=muted>each world generation $</span><input type=text name=generation_max_usd value='{}' class=n>\
         <button class=primary>Save budget</button></div>\
         <p class=muted>Other caps (per role, world or run) are in the file's <code>[[budget.caps]]</code>.</p></form>",
        llm.budget.daily_usd, llm.budget.monthly_usd, cfg.web.generation_max_usd
    ));
    out
}

const SCRIPT: &str = r#"<script>
const lists = {};
function models(b) {
  if (!lists[b]) lists[b] = fetch('/settings/models?backend=' + encodeURIComponent(b)).then(r => r.json());
  return lists[b];
}
const escq = s => s.replace(/[&"<]/g, c => ({'&': '&amp;', '"': '&quot;', '<': '&lt;'}[c]));
document.querySelectorAll('form.profile').forEach(f => {
  const sel = f.querySelector('select[name=backend]'), inp = f.querySelector('input[name=model]');
  const dl = f.querySelector('datalist'), st = f.querySelector('.st');
  async function load(fresh) {
    if (fresh) delete lists[sel.value];
    st.textContent = 'asking ' + sel.value + '…';
    const r = await models(sel.value);
    if (r.error) { st.textContent = r.error; return; }
    dl.innerHTML = r.models.map(m => '<option value="' + escq(m) + '">').join('');
    st.textContent = r.models.length + ' models: type to search';
  }
  sel.addEventListener('change', () => load(false));
  inp.addEventListener('focus', () => { if (!dl.options.length) load(false); });
  f.querySelector('button.load').addEventListener('click', e => { e.preventDefault(); load(true); inp.focus(); });
});
document.querySelectorAll('button.probe').forEach(b => b.addEventListener('click', async e => {
  e.preventDefault();
  const st = b.parentElement.querySelector('.st');
  st.textContent = 'asking…';
  delete lists[b.dataset.backend];
  const r = await models(b.dataset.backend);
  st.textContent = r.error ? r.error : r.models.length + ' models: ' + r.models.slice(0, 8).join(', ') + (r.models.length > 8 ? '…' : '');
}));
</script>"#;

#[derive(Deserialize)]
struct ModelsQuery {
    backend: String,
}

/// What a saved backend's models endpoint lists, as JSON.
async fn models(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<ModelsQuery>,
) -> Json<serde_json::Value> {
    if !app.signed_in(&headers) {
        return Json(serde_json::json!({"error": "sign in first"}));
    }
    let Some(path) = &app.config_path else {
        return Json(serde_json::json!({"error": "no config file"}));
    };
    let cfg = match std::fs::read_to_string(path)
        .map_err(anyhow_like)
        .and_then(|t| TormentConfig::parse(&t).map_err(|e| format!("{e:#}")))
    {
        Ok(c) => c,
        Err(e) => return Json(serde_json::json!({"error": e})),
    };
    let Some(b) = cfg.llm.backends.get(&q.backend) else {
        return Json(
            serde_json::json!({"error": format!("no backend {}; save it first", q.backend)}),
        );
    };
    match tn_llm::list_models(&q.backend, b).await {
        Ok(m) => Json(serde_json::json!({ "models": m })),
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

fn anyhow_like(e: std::io::Error) -> String {
    e.to_string()
}

fn field<'a>(f: &'a [(String, String)], k: &str) -> &'a str {
    f.iter()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.trim())
        .unwrap_or("")
}

fn money(f: &[(String, String)], k: &str, what: &str) -> Result<f64, String> {
    let v = field(f, k).trim_start_matches('$');
    let n: f64 = v
        .parse()
        .map_err(|_| format!("{what} must be a number, not {v:?}"))?;
    if !n.is_finite() || n < 0.0 {
        return Err(format!("{what} can't be negative"));
    }
    Ok(n)
}

fn opt_money(f: &[(String, String)], k: &str, what: &str) -> Result<Option<f64>, String> {
    if field(f, k).is_empty() {
        Ok(None)
    } else {
        money(f, k, what).map(Some)
    }
}

/// An optional timeout in whole seconds; empty means the default.
fn secs(f: &[(String, String)]) -> Result<Option<u64>, String> {
    match field(f, "timeout_secs") {
        "" => Ok(None),
        v => v
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| format!("the timeout must be a whole number of seconds, not {v:?}")),
    }
}

/// The edits a settings form asks for, and what to call them.
fn edits(f: &[(String, String)]) -> Result<(Vec<Edit>, String), String> {
    let name = field(f, "name").to_owned();
    let delete = field(f, "delete").to_owned();
    Ok(match field(f, "op") {
        "roles" => (
            f.iter()
                .filter_map(|(k, v)| {
                    let role = k.strip_prefix("role.")?;
                    Some(Edit::Role {
                        role: role.to_owned(),
                        profile: Some(v.trim().to_owned()).filter(|p| !p.is_empty()),
                    })
                })
                .collect(),
            "roles".into(),
        ),
        "profile" if !delete.is_empty() => (
            vec![Edit::RemoveProfile(delete.clone())],
            format!("removed profile {delete}"),
        ),
        "profile" => {
            if field(f, "model").is_empty() {
                return Err("a profile needs a model".into());
            }
            let max: u32 = field(f, "max_output_tokens")
                .parse()
                .map_err(|_| "max output tokens must be a whole number".to_owned())?;
            (
                vec![Edit::Profile {
                    name: name.clone(),
                    backend: field(f, "backend").to_owned(),
                    model: field(f, "model").to_owned(),
                    input: if field(f, "input").is_empty() {
                        0.0
                    } else {
                        money(f, "input", "the input price")?
                    },
                    output: if field(f, "output").is_empty() {
                        0.0
                    } else {
                        money(f, "output", "the output price")?
                    },
                    cache_read: opt_money(f, "cache_read", "the cache read price")?,
                    max_output_tokens: max,
                    effort: Some(field(f, "effort").to_owned()).filter(|e| !e.is_empty()),
                    timeout_secs: secs(f)?,
                }],
                format!("profile {name}"),
            )
        }
        "backend" if !delete.is_empty() => (
            vec![Edit::RemoveBackend(delete.clone())],
            format!("removed backend {delete}"),
        ),
        "backend" => {
            let conc: usize = field(f, "max_concurrency")
                .parse()
                .map_err(|_| "requests at once must be a whole number".to_owned())?;
            (
                vec![Edit::Backend {
                    name: name.clone(),
                    kind: field(f, "kind").to_owned(),
                    base_url: Some(field(f, "base_url").to_owned()).filter(|u| !u.is_empty()),
                    api_key_env: Some(field(f, "api_key_env").to_owned()).filter(|k| !k.is_empty()),
                    max_concurrency: conc,
                    timeout_secs: secs(f)?,
                }],
                format!("backend {name}"),
            )
        }
        "budget" => (
            vec![
                Edit::Budget {
                    daily_usd: money(f, "daily_usd", "the daily cap")?,
                    monthly_usd: money(f, "monthly_usd", "the monthly cap")?,
                },
                Edit::GenerationCap(money(f, "generation_max_usd", "the generation cap")?),
            ],
            "budget".into(),
        ),
        other => return Err(format!("unknown setting {other}")),
    })
}

async fn save(
    State(app): State<App>,
    headers: HeaderMap,
    Form(f): Form<Vec<(String, String)>>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, "/settings") {
        return Ok(r);
    }
    let Some(path) = app.config_path.clone() else {
        return Err("this server wasn't started with a config file".into());
    };
    let current = std::fs::read_to_string(&path)?;
    let result = if field(&f, "op") == "raw" {
        let text = field(&f, "text").replace("\r\n", "\n") + "\n";
        TormentConfig::parse(&text)
            .map(|cfg| (text, cfg, "the file".to_owned()))
            .map_err(|e| format!("{e:#}"))
    } else {
        edits(&f).and_then(|(edits, what)| {
            tn_config::apply(&current, &edits)
                .map(|(text, cfg)| (text, cfg, what))
                .map_err(|e| format!("{e:#}"))
        })
    };
    let (text, cfg, what) = match result {
        Ok(r) => r,
        Err(problem) => {
            return Ok(page(
                "Settings",
                &format!(
                    "<h1>Not saved</h1><p class=problem>{}</p><p>The file is unchanged. <a href='/settings'>Back to settings</a></p>",
                    esc(&problem)
                ),
            )
            .into_response());
        }
    };
    tn_config::save(&path, &text).map_err(|e| format!("{e:#}"))?;
    reload(&app, &cfg).await;
    Ok(Redirect::to(&format!("/settings?saved={}", super::url_enc(&what))).into_response())
}
