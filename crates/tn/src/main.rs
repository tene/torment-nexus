//! `tn`: the Torment Nexus command line.
//!
//! Commands check configuration, make test calls through the metered gateway,
//! import worlds, run the simulation under a spend cap, and read the log.

use tn_config as config;
mod show;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::TormentConfig;
use tn_llm::{CallContext, Cap, CompletionRequest, Gateway, Period};
use tn_store::Store;

#[derive(Parser)]
#[command(
    name = "tn",
    version,
    about = "Torment Nexus: a multi-agent storytelling engine"
)]
struct Cli {
    /// Path to the config file.
    #[arg(
        long,
        short,
        global = true,
        default_value = "torment.toml",
        env = "TN_CONFIG"
    )]
    config: PathBuf,
    /// Override the database path from the config file.
    #[arg(long, global = true, env = "TN_DB")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write an example torment.toml to edit.
    Init {
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Validate the config and show which backends have API keys.
    Check,
    /// Send one prompt through the gateway, with budgets and logging, and print the reply.
    Ask {
        prompt: String,
        /// Role whose default profile to use.
        #[arg(long, default_value = "ask")]
        role: String,
        /// Use this model profile instead of the role's.
        #[arg(long)]
        profile: Option<String>,
        /// Cap the spend of this one invocation.
        #[arg(long, default_value_t = 0.25)]
        max_usd: f64,
        #[arg(long)]
        max_tokens: Option<u32>,
    },
    /// Show each budget cap and what has been spent against it.
    Budget,
    /// List recent LLM calls.
    Calls {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Only calls for this role (player, resolver, ...).
        #[arg(long)]
        role: Option<String>,
        /// Only calls for this character id.
        #[arg(long)]
        actor: Option<String>,
        /// Only calls that failed.
        #[arg(long)]
        errors: bool,
        /// One JSON object per line (without the full request and response).
        #[arg(long)]
        json: bool,
    },
    /// Show an event and the model call behind it: the prompt it was given
    /// and what it answered.
    Why {
        #[arg(long)]
        world: String,
        #[arg(long)]
        branch: Option<String>,
        /// The event's seq, as `tn log` prints it.
        seq: u64,
        /// Print the whole prompt instead of its end.
        #[arg(long)]
        full: bool,
    },
    /// Print one LLM call in full, as JSON.
    Call { id: String },
    /// Import a world file, creating the world and its main branch.
    Import { file: PathBuf },
    /// List worlds and their branches.
    Worlds,
    /// Fork a branch at an event, to rewind or try something else from there.
    Fork {
        /// World name or id.
        #[arg(long)]
        world: String,
        /// Branch label or id (default: main).
        #[arg(long)]
        branch: Option<String>,
        /// The last event (seq) the new branch shares; default the head.
        #[arg(long)]
        at: Option<u64>,
        /// Label for the new branch.
        #[arg(long)]
        label: String,
        /// Pause the branch forked from.
        #[arg(long)]
        pause: bool,
    },
    /// Report what looks wrong in a branch: characters repeating
    /// themselves, failing or idle, and model calls (and failures) by role.
    Health {
        #[arg(long)]
        world: String,
        #[arg(long)]
        branch: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Pause or resume a branch.
    Pause {
        #[arg(long)]
        world: String,
        #[arg(long)]
        branch: Option<String>,
        /// Resume it instead.
        #[arg(long)]
        resume: bool,
    },
    /// Run the simulation on a branch until the scenario ends or a limit is hit.
    Run {
        /// World name or id.
        #[arg(long)]
        world: String,
        /// Branch label or id (default: main).
        #[arg(long)]
        branch: Option<String>,
        /// Spend cap for this run, in US dollars. Required.
        #[arg(long)]
        max_usd: f64,
        /// Stop after this many beats.
        #[arg(long)]
        max_beats: Option<u64>,
        /// Stop once this much world time has passed, in minutes.
        #[arg(long)]
        minutes: Option<i64>,
        /// Also print private thoughts, notes and intents as they happen.
        #[arg(long)]
        minds: bool,
    },
    /// Serve the web UI: the log browser and story reader, and (with a
    /// password) world generation.
    Serve {
        /// Address to listen on. Keep it on localhost unless you mean to share it.
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
    },
    /// Print a character's story. With --render, narrate scenes not yet rendered.
    Story {
        #[arg(long)]
        world: String,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        character: String,
        /// Narrate missing scenes (costs money; needs --max-usd).
        #[arg(long)]
        render: bool,
        /// Spend cap for rendering, in US dollars.
        #[arg(long)]
        max_usd: Option<f64>,
        /// Render at most this many new scenes.
        #[arg(long, default_value_t = 20)]
        max_scenes: usize,
        /// first or third (default from [story] in torment.toml).
        #[arg(long)]
        person: Option<String>,
        /// past or present.
        #[arg(long)]
        tense: Option<String>,
        /// low, medium or high.
        #[arg(long)]
        interiority: Option<String>,
    },
    /// Print a branch's events, or everything one character experienced.
    Log {
        #[arg(long)]
        world: String,
        #[arg(long)]
        branch: Option<String>,
        /// Show only what this character perceived, thought and wrote.
        #[arg(long)]
        character: Option<String>,
        /// Include state changes and private records.
        #[arg(long)]
        all: bool,
        /// One JSON object per line: whole events, or (with --character)
        /// what they perceived and their private records.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();

    if let Cmd::Init { force } = cli.cmd {
        if cli.config.exists() && !force {
            bail!(
                "{} already exists (use --force to overwrite)",
                cli.config.display()
            );
        }
        std::fs::write(&cli.config, config::EXAMPLE)?;
        println!(
            "Wrote {}. Set the API key environment variables it names, then run `tn check`.",
            cli.config.display()
        );
        return Ok(());
    }

    let cfg = TormentConfig::load(&cli.config)?;
    let db_path = cli.db.clone().unwrap_or_else(|| cfg.database.clone());
    let store = Store::open(&db_path)
        .await
        .with_context(|| format!("opening {}", db_path.display()))?;

    match cli.cmd {
        Cmd::Init { .. } => unreachable!(),
        Cmd::Check => check(&cfg),
        Cmd::Ask {
            prompt,
            role,
            profile,
            max_usd,
            max_tokens,
        } => {
            let gw = Gateway::from_config(&cfg.llm, Arc::new(store)).await?;
            let run = ulid::Ulid::new().to_string();
            gw.add_cap(Cap {
                scope: format!("run:{run}"),
                period: Period::Total,
                usd: max_usd,
            })?;
            let mut req = CompletionRequest::new().user(prompt);
            req.profile = profile;
            req.max_tokens = max_tokens;
            let ctx = CallContext::role(role).run(run);
            let (name, p) = gw.resolve_profile(&ctx, &req)?;
            eprintln!("Asking {} ({} on {})...", name, p.model, p.backend);
            let out = gw.complete(&ctx, &req).await?;
            println!("{}", out.response.text());
            let u = out.response.usage;
            eprintln!(
                "\ncall {}  model {}  stop {:?}  tokens in {} (+{} cached) out {}  cost ${:.6}",
                out.id,
                out.response.model,
                out.response.stop_reason,
                u.input_tokens,
                u.cache_read_tokens,
                u.output_tokens,
                out.cost_usd
            );
            Ok(())
        }
        Cmd::Budget => {
            let gw = Gateway::from_config(&cfg.llm, Arc::new(store)).await?;
            println!(
                "{:<24} {:<8} {:>10} {:>10}",
                "scope", "period", "spent", "cap"
            );
            for (cap, spent) in gw.budget_summary() {
                println!(
                    "{:<24} {:<8} {:>10.4} {:>10.2}",
                    cap.scope,
                    format!("{:?}", cap.period).to_lowercase(),
                    spent,
                    cap.usd
                );
            }
            Ok(())
        }
        Cmd::Calls {
            limit,
            role,
            actor,
            errors,
            json,
        } => {
            let calls = store.recent_calls(limit.max(1) * 10).await?;
            let calls = calls
                .into_iter()
                .filter(|c| role.as_ref().is_none_or(|r| &c.context.role == r))
                .filter(|c| {
                    actor
                        .as_ref()
                        .is_none_or(|a| c.context.actor.as_ref() == Some(a))
                })
                .filter(|c| !errors || c.error.is_some())
                .take(limit as usize);
            for c in calls {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "id": c.id.to_string(),
                            "finished_at_ms": c.finished_at_ms,
                            "role": c.context.role,
                            "actor": c.context.actor,
                            "branch": c.context.branch,
                            "profile": c.profile,
                            "model": c.model,
                            "cost_usd": c.cost_usd,
                            "input_tokens": c.usage.input_tokens,
                            "output_tokens": c.usage.output_tokens,
                            "attempts": c.attempts,
                            "error": c.error,
                        })
                    );
                    continue;
                }
                let status = c.error.as_deref().map_or("ok".to_owned(), |e| {
                    format!("error: {}", e.chars().take(60).collect::<String>())
                });
                println!(
                    "{}  {:<10} {:<10} {:<22} ${:<9.6} {}",
                    c.id, c.context.role, c.profile, c.model, c.cost_usd, status
                );
            }
            Ok(())
        }
        Cmd::Call { id } => {
            let id: ulid::Ulid = id.parse().context("not a call id")?;
            let call = store.call(id).await?.context("no such call")?;
            println!("{}", serde_json::to_string_pretty(&call)?);
            Ok(())
        }
        Cmd::Import { file } => {
            let wf = tn_world::WorldFile::load(&file)?;
            let (world, branch) = tn_world::import(&store, &wf).await?;
            println!(
                "Imported \"{}\" as world {} (branch main: {}).",
                world.name, world.id, branch.id
            );
            println!("Run it with: tn run --world {:?} --max-usd 1", world.name);
            Ok(())
        }
        Cmd::Worlds => {
            for w in store.worlds().await? {
                println!("{}  {}", w.id, w.name);
                for b in store.branches(w.id).await? {
                    let head = store.head_seq(b.id).await?;
                    let paused = if b.paused { "  (paused)" } else { "" };
                    let from = match b.parent {
                        Some(p) => format!("  (forked from {p} at #{})", b.fork_seq),
                        None => String::new(),
                    };
                    println!("    {}  {:<12} {head} events{paused}{from}", b.id, b.label);
                }
            }
            Ok(())
        }
        Cmd::Fork {
            world,
            branch,
            at,
            label,
            pause,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let at = match at {
                Some(a) => a,
                None => store.head_seq(b.id).await?,
            };
            let new = store.fork(b.id, at, &label).await?;
            if pause {
                store.set_paused(b.id, true).await?;
            }
            println!("Forked {} at #{at}: {}  {}", b.label, new.id, new.label);
            Ok(())
        }
        Cmd::Health {
            world,
            branch,
            json,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let h = tn_sim::health::report(&store, b.id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&h)?);
            } else {
                print!("{}", h.render());
            }
            Ok(())
        }
        Cmd::Pause {
            world,
            branch,
            resume,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            store.set_paused(b.id, !resume).await?;
            println!("{} {}", b.label, if resume { "resumed" } else { "paused" });
            Ok(())
        }
        Cmd::Run {
            world,
            branch,
            max_usd,
            max_beats,
            minutes,
            minds,
        } => {
            if max_usd.is_nan() || max_usd <= 0.0 {
                bail!("--max-usd must be positive");
            }
            let (w, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            if b.paused {
                bail!("branch {} is paused", b.label);
            }
            let gw = Arc::new(Gateway::from_config(&cfg.llm, Arc::new(store.clone())).await?);
            let mut engine =
                tn_sim::launch(store.clone(), gw.clone(), w.id, b.id, max_usd, max_beats).await?;
            let run = engine.run_id().to_owned();
            if let Some(m) = minutes {
                engine.run_for(tn_core::WorldDuration::minutes(m));
            }
            eprintln!(
                "Running {} / {} from {} with a ${max_usd:.2} cap (run {run}).",
                w.name,
                b.label,
                engine.now()
            );
            let mut rx = engine.subscribe();
            let names = show::Names::load(&store, b.id).await?;
            let printer = tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let Some(line) = show::event_line(&ev, &names, minds) {
                                println!("{line}");
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            eprintln!("({n} events not shown; see `tn log`)");
                        }
                        Err(_) => break,
                    }
                }
            });
            let stop = engine.run().await;
            let ended_on = engine.branch();
            drop(engine);
            if ended_on != b.id {
                eprintln!(
                    "\nTime travel moved the story to branch {ended_on}; the branch it left is paused."
                );
            }
            let _ = printer.await;
            let spent = gw
                .spent(&format!("run:{run}"), Period::Total)
                .unwrap_or(0.0);
            eprintln!("\nStopped: {:?}. Spent ${spent:.4}.", stop?);
            Ok(())
        }
        Cmd::Serve { addr } => {
            let from_env = std::env::var("TN_WEB_PASSWORD")
                .ok()
                .filter(|p| !p.is_empty());
            let password_from_env = from_env.is_some();
            let password = from_env
                .or(cfg.web.password.clone())
                .filter(|p| !p.is_empty());
            let gateway = match Gateway::from_config(&cfg.llm, Arc::new(store.clone())).await {
                Ok(g) => Some(Arc::new(g)),
                Err(e) => {
                    eprintln!("World generation is off: {e}");
                    None
                }
            };
            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            if password.is_some() {
                eprintln!("Serving at http://{addr}/ (sign in to generate and import worlds)");
            } else {
                eprintln!(
                    "Serving at http://{addr}/ (read-only; set TN_WEB_PASSWORD or [web] password to make worlds)"
                );
            }
            let app = tn_web::App::new(store, gateway, password)
                .with_settings(
                    cfg.web.generation_max_usd,
                    cfg.story.style.clone(),
                    cfg.story.content.clone(),
                )
                .with_config_file(cli.config.clone(), password_from_env);
            axum::serve(listener, tn_web::app(app)).await?;
            Ok(())
        }
        Cmd::Story {
            world,
            branch,
            character,
            render,
            max_usd,
            max_scenes,
            person,
            tense,
            interiority,
        } => {
            let (w, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let wf = tn_world::load_definition(&store, w.id).await?;
            let names = show::Names::load(&store, b.id).await?;
            let who = names
                .find(&character)
                .with_context(|| format!("no character {character:?}"))?;
            let mut style = cfg.story.style.clone();
            if let Some(p) = pick(person)? {
                style.person = p;
            }
            if let Some(t) = pick(tense)? {
                style.tense = t;
            }
            if let Some(i) = pick(interiority)? {
                style.interiority = i;
            }
            let profile = [wf.world.tone.trim(), cfg.story.content.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let narrator = if render {
                let usd = max_usd.context("--render needs --max-usd")?;
                if usd.is_nan() || usd <= 0.0 {
                    bail!("--max-usd must be positive");
                }
                let gw = Arc::new(Gateway::from_config(&cfg.llm, Arc::new(store.clone())).await?);
                let run = ulid::Ulid::new().to_string();
                gw.add_cap(Cap {
                    scope: format!("run:{run}"),
                    period: Period::Total,
                    usd,
                })?;
                let ctx = CallContext::default()
                    .world(w.id.to_string())
                    .branch(b.id.to_string())
                    .actor(who.to_string())
                    .run(run);
                Some(tn_story::Narrator::new(gw, ctx))
            } else {
                None
            };
            let scenes = tn_story::story(
                &store,
                narrator.as_ref(),
                b.id,
                &who,
                &style,
                &profile,
                max_scenes,
            )
            .await?;
            for s in &scenes {
                let place = s
                    .scene
                    .location
                    .as_ref()
                    .map(|l| names.of(l))
                    .unwrap_or_default();
                println!(
                    "\n## Scene {} · {} · {}\n",
                    s.scene.index + 1,
                    s.scene.start(),
                    place
                );
                match &s.render {
                    Some(r) => {
                        for p in &r.paragraphs {
                            println!("{}\n", p.text);
                        }
                    }
                    None => {
                        println!("(not rendered yet: run with --render --max-usd ...)");
                        for item in &s.scene.items {
                            println!("  {} {}", item.time, item.line());
                        }
                    }
                }
            }
            Ok(())
        }
        Cmd::Why {
            world,
            branch,
            seq,
            full,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let names = show::Names::load(&store, b.id).await?;
            show::why(&store, b.id, seq, full, &names).await
        }
        Cmd::Log {
            world,
            branch,
            character,
            all,
            json,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let names = show::Names::load(&store, b.id).await?;
            match character {
                Some(c) if json => show::character_log_json(&store, b.id, &c, &names).await,
                Some(c) => show::character_log(&store, b.id, &c, &names).await,
                None => {
                    for ev in store.events(b.id, &tn_store::EventQuery::default()).await? {
                        if json {
                            if all || show::event_line(&ev, &names, false).is_some() {
                                println!("{}", serde_json::to_string(&ev)?);
                            }
                            continue;
                        }
                        if let Some(line) = show::event_line(&ev, &names, all) {
                            println!("#{:<5} {line}", ev.seq);
                        }
                    }
                    Ok(())
                }
            }
        }
    }
}

/// Parse a style flag such as `--tense present`.
fn pick<T: serde::de::DeserializeOwned>(v: Option<String>) -> Result<Option<T>> {
    v.map(|v| {
        serde_json::from_value(serde_json::Value::String(v.to_lowercase()))
            .with_context(|| format!("unknown style value {v:?}"))
    })
    .transpose()
}

fn check(cfg: &TormentConfig) -> Result<()> {
    println!("Config is valid. Database: {}", cfg.database.display());
    println!("\nBackends:");
    for (name, b) in &cfg.llm.backends {
        let key = match b.api_key(name) {
            Ok(Some(_)) => "key found".to_owned(),
            Ok(None) => "no key configured".to_owned(),
            Err(e) => format!("MISSING: {e}"),
        };
        println!("  {name:<12} {:<18} {key}", format!("{:?}", b.kind));
    }
    println!("\nRoles:");
    for (role, profile) in &cfg.llm.roles {
        let m = &cfg.llm.models[profile];
        println!("  {role:<12} {profile:<10} {} on {}", m.model, m.backend);
    }
    println!(
        "\nBudget: ${:.2}/day, ${:.2}/month, plus {} extra caps",
        cfg.llm.budget.daily_usd,
        cfg.llm.budget.monthly_usd,
        cfg.llm.budget.caps.len()
    );
    Ok(())
}
