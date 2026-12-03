//! Running simulations from the web UI: start a run on a branch with a
//! spending cap, watch it on the live log, and pause it. Runs live in the
//! server process; pausing stops between beats, and starting again continues
//! from where it stopped.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Form;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::post;
use serde::Deserialize;
use tn_core::{Branch, BranchId};
use tn_llm::Period;

use super::{App, WebResult, esc};

/// One run started from the web UI.
#[derive(Clone, Debug)]
pub(crate) struct Run {
    pub run_id: String,
    pub max_usd: f64,
    pub stop: Arc<AtomicBool>,
    /// Why it stopped, once it has.
    pub ended: Option<String>,
}

pub(crate) type Runs = Arc<Mutex<HashMap<BranchId, Run>>>;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/b/{branch}/run", post(start))
        .route("/b/{branch}/pause", post(pause))
}

fn running(app: &App, branch: BranchId) -> Option<Run> {
    app.runs
        .lock()
        .unwrap()
        .get(&branch)
        .filter(|r| r.ended.is_none())
        .cloned()
}

/// Ask a run on `branch`, if any, to stop after its beat.
pub(crate) fn stop(app: &App, branch: BranchId) {
    if let Some(r) = running(app, branch) {
        r.stop.store(true, Ordering::SeqCst);
    }
}

/// The controls shown on a branch's log page, for someone signed in.
pub(crate) async fn panel(app: &App, headers: &HeaderMap, b: &Branch) -> WebResult<String> {
    if !app.signed_in(headers) {
        return Ok(String::new());
    }
    let last = app.runs.lock().unwrap().get(&b.id).cloned();
    let spent = |r: &Run| {
        app.gateway
            .as_ref()
            .and_then(|g| g.spent(&format!("run:{}", r.run_id), Period::Total).ok())
            .unwrap_or(0.0)
    };
    let status = match &last {
        Some(r) if r.ended.is_none() => format!(
            "<b>Running</b> · ${:.2} of ${:.2} spent{}",
            spent(r),
            r.max_usd,
            if r.stop.load(Ordering::SeqCst) {
                " · pausing after this beat"
            } else {
                ""
            }
        ),
        Some(r) => format!(
            "Stopped: {} · ${:.2} spent in the last run",
            esc(r.ended.as_deref().unwrap_or("")),
            spent(r)
        ),
        None => "Not running.".into(),
    };
    let id = b.id;
    let buttons = if last.as_ref().is_some_and(|r| r.ended.is_none()) {
        format!("<form method=post action='/b/{id}/pause'><button>Pause</button></form>")
    } else if app.gateway.is_none() {
        "<span class=muted>No model is configured, so runs can't start here.</span>".into()
    } else if b.paused {
        "<span class=muted>This branch is paused; resume it under branch controls to run it.</span>"
            .into()
    } else {
        format!(
            "<form method=post action='/b/{id}/run' class=actions style='margin:0'>\
             <label style='margin:0;align-self:center'>Spend up to $</label>\
             <input type=text name=max_usd value='1.00' size=5 style='width:5em'>\
             <label style='margin:0;align-self:center'>beats (optional)</label>\
             <input type=text name=max_beats value='' size=5 style='width:5em'>\
             <button class=primary>Run</button></form>"
        )
    };
    Ok(format!(
        "<div class=runbox><span class=ok>{status}</span> {buttons}</div>"
    ))
}

#[derive(Deserialize)]
struct StartForm {
    max_usd: String,
    #[serde(default)]
    max_beats: String,
}

async fn start(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<StartForm>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/b/{branch}")) {
        return Ok(r);
    }
    let id: BranchId = branch.parse().map_err(|_| "not a branch id".to_owned())?;
    let back = Redirect::to(&format!("/b/{id}")).into_response();
    if running(&app, id).is_some() {
        return Ok(back);
    }
    let Some(gw) = app.gateway.clone() else {
        return Err("No model is configured.".into());
    };
    let max_usd: f64 = f
        .max_usd
        .trim()
        .trim_start_matches('$')
        .parse()
        .map_err(|_| "the spending cap must be a number of dollars".to_owned())?;
    if !(max_usd > 0.0 && max_usd.is_finite()) {
        return Err("the spending cap must be positive".into());
    }
    let max_beats = match f.max_beats.trim() {
        "" => None,
        n => Some(
            n.parse::<u64>()
                .map_err(|_| "beats must be a whole number".to_owned())?,
        ),
    };
    let b = app.store.branch(id).await?;
    if b.paused {
        return Err("This branch is paused.".into());
    }
    let mut engine = tn_sim::launch(app.store.clone(), gw, b.world, id, max_usd, max_beats).await?;
    let stop = Arc::new(AtomicBool::new(false));
    app.runs.lock().unwrap().insert(
        id,
        Run {
            run_id: engine.run_id().to_owned(),
            max_usd,
            stop: stop.clone(),
            ended: None,
        },
    );
    let runs = app.runs.clone();
    // Time travel moves the run to a new branch; its controls move with it.
    let mut moved = engine.follow_branch();
    let follow = {
        let runs = runs.clone();
        let run = runs.lock().unwrap().get(&id).cloned();
        tokio::spawn(async move {
            let mut from = id;
            while moved.changed().await.is_ok() {
                let to = *moved.borrow_and_update();
                let mut all = runs.lock().unwrap();
                if let Some(r) = all.get_mut(&from) {
                    r.ended = Some(format!("time travel: the run continues on branch {to}"));
                }
                if let Some(r) = &run {
                    all.insert(to, r.clone());
                }
                from = to;
            }
        })
    };
    tokio::spawn(async move {
        let result = engine.run_while(&stop).await;
        let id = engine.branch();
        drop(engine);
        let _ = follow.await;
        let ended = match result {
            Ok(reason) => describe(&reason),
            Err(e) => format!("error: {e}"),
        };
        tracing::info!(branch = %id, %ended, "web run ended");
        if let Some(r) = runs.lock().unwrap().get_mut(&id) {
            r.ended = Some(ended);
        }
    });
    Ok(back)
}

fn describe(reason: &tn_sim::StopReason) -> String {
    use tn_sim::StopReason::*;
    match reason {
        ScenarioEnd(why) => format!("the scenario ended ({why})"),
        Budget(why) => format!("spending cap reached ({why})"),
        MaxBeats => "beat limit reached".into(),
        Until => "time limit reached".into(),
        NoActors => "nobody left to act".into(),
        Stopped => "paused".into(),
        AwaitingChoices => "waiting for you to make a choice (see Progress)".into(),
    }
}

async fn pause(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
) -> WebResult<Response> {
    if let Err(r) = app.gate(&headers, &format!("/b/{branch}")) {
        return Ok(r);
    }
    let id: BranchId = branch.parse().map_err(|_| "not a branch id".to_owned())?;
    if let Some(r) = running(&app, id) {
        r.stop.store(true, Ordering::SeqCst);
    }
    Ok(Redirect::to(&format!("/b/{id}")).into_response())
}
