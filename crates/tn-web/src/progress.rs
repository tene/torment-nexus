//! Character progress and development choices (design §11.2): who has which
//! level, XP, perks and quests, and the choices waiting on them. Signed in, a
//! human can make any waiting choice, or confirm what a character proposed.
//! A choice made here is an ordinary state change from a human, and the
//! character is told about it from outside the story.

use std::collections::{BTreeMap, HashMap};

use axum::Form;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde_json::Value;
use tn_core::{
    BranchId, EntityId, EntityKind, EventDraft, EventKind, MetaEvent, Source, Visibility,
};
use tn_sim::choices::{self, Pick, Rule};
use tn_world::Chooser;

use super::{App, WebResult, esc, page};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/b/{branch}/choices", get(choices_page))
        .route("/b/{branch}/choose", post(choose))
}

fn parse_branch(s: &str) -> WebResult<BranchId> {
    s.parse().map_err(|_| "not a branch id".to_owned().into())
}

fn list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

async fn choices_page(
    State(app): State<App>,
    Path(branch): Path<String>,
) -> WebResult<Html<String>> {
    let id = parse_branch(&branch)?;
    let (_, state) = app.store.head_state(id).await?;
    let mut body = format!(
        "<h1>Progress and choices</h1><p class=muted><a href='/b/{id}'>Back to the log</a> · <a href='/b/{id}/world'>World</a></p>"
    );
    let mut people: Vec<&tn_core::Entity> = state
        .entities
        .values()
        .filter(|e| e.kind == EntityKind::Character)
        .collect();
    people.sort_by_key(|e| e.name.clone());
    let mut any = false;
    for c in people {
        let level = c.props.get(choices::LEVEL).and_then(Value::as_i64);
        let xp = c.props.get(tn_sim::watchers::XP).and_then(Value::as_i64);
        let perks = list(c.props.get(choices::PERKS));
        let achievements = list(c.props.get(tn_sim::watchers::ACHIEVEMENTS));
        let quests = tn_sim::watchers::quest_lines(c);
        let waiting = choices::pending(c);
        let build = tn_sim::creation::build_of(c);
        if build.is_none()
            && level.is_none()
            && xp.is_none()
            && perks.is_empty()
            && achievements.is_empty()
            && quests.is_empty()
            && waiting.is_empty()
        {
            continue;
        }
        any = true;
        body.push_str(&format!(
            "<h2><a href='/b/{id}/at/{}'>{}</a></h2><p>",
            esc(c.id.as_str()),
            esc(&c.name)
        ));
        let mut facts = Vec::new();
        if let Some(b) = &build {
            facts.push(format!(
                "Being created, not yet in the story: section {} of {}, {} of {} points left",
                (b.next + 1).min(b.sections.len().max(1)),
                b.sections.len(),
                b.left,
                b.points
            ));
        }
        if let Some(l) = level {
            facts.push(format!("Level {l}"));
        }
        if let Some(x) = xp {
            facts.push(format!("{x} XP"));
        }
        if !perks.is_empty() {
            facts.push(format!("Perks: {}", esc(&perks.join(", "))));
        }
        if !achievements.is_empty() {
            facts.push(format!("Achievements: {}", esc(&achievements.join("; "))));
        }
        body.push_str(&facts.join(" · "));
        body.push_str("</p>");
        if !quests.is_empty() {
            body.push_str("<pre class=quests>");
            body.push_str(&esc(&quests.join("\n")));
            body.push_str("</pre>");
        }
        for (cid, p) in &waiting {
            body.push_str(&choice_form(id, &c.id, cid, p));
        }
    }
    if !any {
        body.push_str("<p class=muted>Nobody has any progress or choices yet.</p>");
    }
    Ok(page("Progress and choices", &body))
}

fn choice_form(branch: BranchId, who: &EntityId, id: &str, p: &choices::Pending) -> String {
    let proposal = p.proposal.clone().unwrap_or_default();
    let mut out = format!(
        "<form method=post action='/b/{branch}/choose' class=choice><input type=hidden name=character value='{}'>\
         <input type=hidden name=choice value='{}'><p><b>{}</b> <span class=muted>({}; {})</span></p>",
        esc(who.as_str()),
        esc(id),
        esc(p.prompt.trim()),
        esc(&p.rule_text()),
        match p.chooser {
            Chooser::Agent => "the character chooses, or you can",
            Chooser::Human => "yours to choose",
            Chooser::AgentProposes => "the character proposes, you confirm",
        }
    );
    if let Some(pr) = &p.proposal {
        out.push_str(&format!(
            "<p>Proposed: {}{}</p>",
            esc(&if pr.points.is_empty() {
                pr.picks.join(", ")
            } else {
                pr.points
                    .iter()
                    .map(|(k, v)| format!("{k} {v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
            if pr.reasoning.trim().is_empty() {
                String::new()
            } else {
                format!(" <span class=muted>({})</span>", esc(pr.reasoning.trim()))
            }
        ));
    }
    out.push_str("<ul>");
    for o in &p.options {
        let label = format!(
            "<b>{}</b>{}{}",
            esc(&o.name),
            if matches!(p.rule, Rule::Budget { .. }) {
                format!(" (cost {})", o.cost)
            } else {
                String::new()
            },
            if o.description.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", esc(o.description.trim()))
            }
        );
        let input = match p.rule {
            Rule::Points { .. } => format!(
                "<input type=number name='pts_{}' min=0 {} value='{}' style='width:4em'>",
                esc(&o.id),
                o.max.map(|m| format!("max={m}")).unwrap_or_default(),
                proposal.points.get(&o.id).copied().unwrap_or(0)
            ),
            _ => format!(
                "<input type=checkbox name='pick_{}'{}>",
                esc(&o.id),
                if proposal.picks.contains(&o.id) {
                    " checked"
                } else {
                    ""
                }
            ),
        };
        out.push_str(&format!("<li><label>{input} {label}</label></li>"));
    }
    out.push_str(&format!(
        "</ul><button>{}</button></form>",
        if p.proposal.is_some() {
            "Confirm"
        } else {
            "Choose"
        }
    ));
    out
}

async fn choose(
    State(app): State<App>,
    headers: HeaderMap,
    Path(branch): Path<String>,
    Form(f): Form<HashMap<String, String>>,
) -> WebResult<Response> {
    let back = format!("/b/{branch}/choices");
    if let Err(r) = app.gate(&headers, &back) {
        return Ok(r);
    }
    let id = parse_branch(&branch)?;
    let who = EntityId::from(f.get("character").map(String::as_str).unwrap_or(""));
    let choice = f.get("choice").cloned().unwrap_or_default();
    let mut pick = Pick {
        by: "human".into(),
        ..Default::default()
    };
    let mut points = BTreeMap::new();
    for (k, v) in &f {
        if let Some(o) = k.strip_prefix("pick_") {
            pick.picks.push(o.to_owned());
        } else if let Some(o) = k.strip_prefix("pts_") {
            let n: i64 = v.trim().parse().unwrap_or(0);
            if n != 0 {
                points.insert(o.to_owned(), n);
            }
        }
    }
    pick.picks.sort();
    pick.points = points;
    let (_, state) = app.store.head_state(id).await?;
    if let Some(p) = state
        .get(&who)
        .and_then(|e| choices::pending(e).remove(&choice))
        .and_then(|p| p.proposal)
        && p.picks.iter().all(|x| pick.picks.contains(x))
        && p.points == pick.points
    {
        pick.reasoning = p.reasoning;
    }
    let (ops, names) = choices::apply(&state, &who, &choice, &pick)
        .map_err(|e| format!("that choice doesn't work: {e}"))?;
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
    let mut draft = EventDraft::new(now, EventKind::StateChange(ops), Visibility::System)
        .by(who.clone())
        .source(Source::Human);
    if let Some(l) = state.location_of(&who) {
        draft = draft.at(l.clone());
    }
    app.store.append(id, draft, vec![]).await?;
    app.store
        .append(
            id,
            EventDraft::new(
                now,
                EventKind::Meta(MetaEvent::Whisper {
                    to: who.clone(),
                    text: format!("Your author made a choice for you: {names}."),
                }),
                Visibility::private(who.clone()),
            )
            .source(Source::Human),
            vec![],
        )
        .await?;
    Ok(Redirect::to(&back).into_response())
}
