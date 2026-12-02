//! `tn`: the Torment Nexus command line.
//!
//! Commands check configuration, make test calls through the metered gateway,
//! import worlds, run the simulation under a spend cap, and read the log.

mod config;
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
    },
    /// Print one LLM call in full, as JSON.
    Call { id: String },
    /// Import a world file, creating the world and its main branch.
    Import { file: PathBuf },
    /// List worlds and their branches.
    Worlds,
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
    /// Serve the read-only web log browser.
    Serve {
        /// Address to listen on. Keep it on localhost unless you mean to share it.
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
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
        Cmd::Calls { limit } => {
            for c in store.recent_calls(limit).await? {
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
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let wf = tn_world::WorldFile::parse(&text)?;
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
                    println!("    {}  {:<12} {head} events{paused}", b.id, b.label);
                }
            }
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
            let wf = tn_world::load_definition(&store, w.id).await?;
            let gw = Arc::new(Gateway::from_config(&cfg.llm, Arc::new(store.clone())).await?);
            let run = ulid::Ulid::new().to_string();
            gw.add_cap(Cap {
                scope: format!("run:{run}"),
                period: Period::Total,
                usd: max_usd,
            })?;
            let ctx = CallContext::default()
                .world(w.id.to_string())
                .branch(b.id.to_string())
                .run(run.clone());
            let minds_map = tn_sim::llm_minds(&wf, &gw, &ctx);
            let resolver = tn_sim::Resolver::new(
                gw.clone(),
                wf.world.rules.clone(),
                wf.world.tone.clone(),
                ctx,
            );
            let config = tn_sim::EngineConfig {
                run_id: run.clone(),
                max_beats,
                ..Default::default()
            };
            let mut engine =
                tn_sim::Engine::new(store.clone(), b.id, wf, minds_map, resolver, config).await?;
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
            drop(engine);
            let _ = printer.await;
            let spent = gw
                .spent(&format!("run:{run}"), Period::Total)
                .unwrap_or(0.0);
            eprintln!("\nStopped: {:?}. Spent ${spent:.4}.", stop?);
            Ok(())
        }
        Cmd::Serve { addr } => {
            let listener = tokio::net::TcpListener::bind(&addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            eprintln!("Serving the log browser (read-only) at http://{addr}/");
            axum::serve(listener, tn_web::router(store)).await?;
            Ok(())
        }
        Cmd::Log {
            world,
            branch,
            character,
            all,
        } => {
            let (_, b) = show::find_branch(&store, &world, branch.as_deref()).await?;
            let names = show::Names::load(&store, b.id).await?;
            match character {
                Some(c) => show::character_log(&store, b.id, &c, &names).await,
                None => {
                    for ev in store.events(b.id, &tn_store::EventQuery::default()).await? {
                        if let Some(line) = show::event_line(&ev, &names, all) {
                            println!("{line}");
                        }
                    }
                    Ok(())
                }
            }
        }
    }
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
