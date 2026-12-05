//! The scheduler (design §7): a discrete-event world clock.
//!
//! Every character with a mind has a time it is next free. The engine picks the
//! earliest; everyone due within the beat window acts in that beat. Actors at the
//! same location are resolved together, so simultaneous actions are ruled as
//! simultaneous. Someone waiting wakes early on anything they perceive (or, if
//! they wait "until disturbed", only on being named, spoken to, shouted at or
//! messaged); someone busy with an action wakes only on being disturbed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::future::join_all;
use tn_core::{
    BranchId, EntityId, EntityKind, Event, EventDraft, EventId, EventKind, MetaEvent,
    PerceptionDraft, Source, Visibility, WorldDuration, WorldState, WorldTime,
};
use tn_llm::{CallContext, Gateway, LlmError};
use tn_store::{EventQuery, Store, StoreError};
use tn_world::{MindKind, WorldFile};
use tokio::sync::broadcast;

use crate::describe::{look_around, name_of};
use crate::mind::{LlmMind, Mind, MindConfig, SimError, TurnContext, TurnOutput};
use crate::recognize;
use crate::resolver::{Resolver, Submitted, failure, recent_line};
use crate::timetravel;

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub run_id: String,
    /// Actors due within this much of the earliest act in the same beat.
    pub beat_window: WorldDuration,
    pub max_beats: Option<u64>,
    /// Stop before the clock passes this time.
    pub until: Option<WorldTime>,
    /// Start building an unexplored place when someone sets off toward it,
    /// rather than when they arrive.
    pub prefetch: bool,
    /// Judge deeds against watchers' questions every this many beats.
    pub judge_every: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            run_id: ulid::Ulid::new().to_string(),
            beat_window: WorldDuration::secs(2),
            max_beats: None,
            until: None,
            prefetch: true,
            judge_every: 5,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StopReason {
    ScenarioEnd(String),
    Budget(String),
    MaxBeats,
    Until,
    NoActors,
    /// Asked to stop between beats (paused from the UI).
    Stopped,
    /// Nobody can act until a human makes a waiting choice, such as a section
    /// of character creation.
    AwaitingChoices,
}

/// An engine for `branch` with LLM minds and resolver, every call capped by
/// `max_usd` for this run. Shared by `tn run` and the web UI.
pub async fn launch(
    store: Store,
    gateway: Arc<Gateway>,
    world: tn_core::WorldId,
    branch: tn_core::BranchId,
    max_usd: f64,
    max_beats: Option<u64>,
) -> Result<Engine, SimError> {
    let wf = tn_world::load_definition(&store, world)
        .await
        .map_err(|e| SimError::Mind {
            character: "world".into(),
            message: e.to_string(),
        })?;
    let run = ulid::Ulid::new().to_string();
    gateway.add_cap(tn_llm::Cap {
        scope: format!("run:{run}"),
        period: tn_llm::Period::Total,
        usd: max_usd,
    })?;
    let ctx = CallContext::default()
        .world(world.to_string())
        .branch(branch.to_string())
        .run(run.clone());
    let mut minds = llm_minds(&wf, &gateway, &ctx);
    let mind_for = mind_factory(&wf, &gateway, &ctx);
    // People made while exploring, on an earlier run, need minds too.
    let (_, state) = store.head_state(branch).await?;
    for c in state.entities.values() {
        if c.kind == EntityKind::Character
            && !minds.contains_key(&c.id)
            && wf.character(&c.id).is_none()
            && c.prop_str("mind").is_some_and(|m| m != "none")
        {
            minds.insert(c.id.clone(), mind_for(c));
        }
    }
    let resolver = Resolver::new(
        gateway.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx.clone(),
    )
    .with_improvise(wf.world.improvise)
    .with_mechanics(&wf)
    .with_cache(Arc::new(store.clone()))
    .with_wikis(Arc::new(
        crate::wiki::Wikis::new(
            wf.world.wikis.clone(),
            Arc::new(crate::wiki::Http::default()),
        )
        .with_cache(store.clone()),
    ));
    let builder = crate::worldbuild::Worldbuilder::new(
        gateway.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx.clone(),
    );
    let judge = crate::watchers::Judge::new(gateway.clone(), ctx.clone());
    let director = crate::director::Director::new(
        gateway.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx.clone(),
    );
    let factions = crate::factions::Factions::new(
        gateway.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx.clone(),
    );
    let cartographer = crate::cartographer::Cartographer::new(
        gateway.clone(),
        wf.world.rules.clone(),
        wf.world.tone.clone(),
        ctx,
    );
    let config = EngineConfig {
        run_id: run,
        max_beats,
        ..Default::default()
    };
    Ok(Engine::new(store, branch, wf, minds, resolver, config)
        .await?
        .with_growth(Growth {
            builder,
            mind_for: Box::new(mind_for),
            cartographer: Some(cartographer),
        })
        .with_judge(judge)
        .with_factions(factions)
        .with_director(director))
}

/// Makes minds for people created mid-story: NPC minds unless their `mind`
/// prop says "player".
pub fn mind_factory(
    world: &WorldFile,
    gateway: &Arc<Gateway>,
    ctx: &CallContext,
) -> impl Fn(&tn_core::Entity) -> Arc<dyn Mind> + Send + Sync + 'static {
    let (rules, tone) = (world.world.rules.clone(), world.world.tone.clone());
    let gateway = gateway.clone();
    let ctx = ctx.clone();
    move |c: &tn_core::Entity| {
        let mut config = if c.prop_str("mind") == Some("player") {
            MindConfig::player(&rules, &tone)
        } else {
            MindConfig::npc(&rules, &tone)
        };
        config.embed_profile = gateway.profile_for_role("embedding").map(str::to_owned);
        Arc::new(LlmMind::new(
            gateway.clone(),
            ctx.clone().actor(c.id.to_string()),
            config,
        )) as Arc<dyn Mind>
    }
}

/// Build an LLM mind for every character whose world-file mind is not `none`.
pub fn llm_minds(
    world: &WorldFile,
    gateway: &Arc<Gateway>,
    ctx: &CallContext,
) -> BTreeMap<EntityId, Arc<dyn Mind>> {
    let mut out: BTreeMap<EntityId, Arc<dyn Mind>> = BTreeMap::new();
    for c in &world.characters {
        let mut config = match c.mind {
            MindKind::Player => MindConfig::player(&world.world.rules, &world.world.tone),
            MindKind::Npc => MindConfig::npc(&world.world.rules, &world.world.tone),
            MindKind::None => continue,
        };
        config.profile = c.model.clone();
        config.embed_profile = gateway.profile_for_role("embedding").map(str::to_owned);
        let ctx = ctx.clone().actor(c.id.clone());
        out.insert(
            c.id.as_str().into(),
            Arc::new(LlmMind::new(gateway.clone(), ctx, config)),
        );
    }
    out
}

pub struct Engine {
    store: Store,
    branch: BranchId,
    world: WorldFile,
    minds: BTreeMap<EntityId, Arc<dyn Mind>>,
    resolver: Resolver,
    config: EngineConfig,
    busy: BTreeMap<EntityId, WorldTime>,
    last_seen: BTreeMap<EntityId, u64>,
    now: WorldTime,
    beats: u64,
    events: broadcast::Sender<Event>,
    /// How each character who chose to wait is waiting.
    waiting: BTreeMap<EntityId, tn_core::WaitUntil>,
    /// `set_prop` watchers that have fired in this run.
    fired: std::collections::BTreeSet<String>,
    /// Builds unexplored places, and minds for the people in them.
    growth: Option<Growth>,
    /// Places built so far this run, for spacing cartographer surveys.
    grown: u32,
    /// Places being built ahead of a traveller's arrival, by exit.
    prefetched: BTreeMap<EntityId, tokio::task::JoinHandle<Prefetch>>,
    /// Judges watchers with fuzzy conditions, if set.
    judge: Option<crate::watchers::Judge>,
    /// Deeds waiting to be judged.
    deeds: Vec<crate::watchers::Deed>,
    beats_since_judged: u32,
    /// The sky last set on outdoor places: (daylight, weather).
    sky: Option<(&'static str, Option<String>)>,
    /// When each sleeper will wake if nothing disturbs them.
    sleep_until: BTreeMap<EntityId, WorldTime>,
    /// World schedules due up to this time have been seen to.
    schedule_checked: WorldTime,
    /// A judged watcher ended the scenario.
    ended: Option<String>,
    /// Plays factions' offscreen turns, if set.
    factions: Option<crate::factions::Factions>,
    /// Plans the story, if set and the world's intensity isn't off.
    director: Option<crate::director::Director>,
    /// When the director next looks, and its notes; loaded from the log.
    director_next: Option<WorldTime>,
    director_notes: String,
    /// The branch being written; time travel moves the run to a new one.
    branch_tx: tokio::sync::watch::Sender<BranchId>,
}

/// On a location: what the referee set to happen there later.
pub const SCHEDULED: &str = "scheduled";

/// Something set to happen at a place.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Scheduled {
    pub at: WorldTime,
    pub text: String,
    /// State changes that happen then, as the referee wrote them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<tn_core::StateOp>,
}

/// What is set to happen at `place`, soonest first.
pub fn scheduled(place: &tn_core::Entity) -> Vec<Scheduled> {
    place
        .props
        .get(SCHEDULED)
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// How the director's notes are marked in the log.
const DIRECTOR_NOTES: &str = "Director's notes: ";

type Prefetch = Result<Result<crate::worldbuild::Built, String>, LlmError>;

impl Drop for Engine {
    fn drop(&mut self) {
        for h in self.prefetched.values() {
            h.abort();
        }
    }
}

/// Makes a mind for someone created mid-story.
pub type MindFactory = Box<dyn Fn(&tn_core::Entity) -> Arc<dyn Mind> + Send + Sync>;

/// What the engine needs to grow the world as characters explore.
pub struct Growth {
    pub builder: crate::worldbuild::Worldbuilder,
    /// A mind for someone created mid-story, from their entity.
    pub mind_for: MindFactory,
    /// Links nearby places every few places built, if set.
    pub cartographer: Option<crate::cartographer::Cartographer>,
}

fn budget_reason(e: &SimError) -> Option<String> {
    match e {
        SimError::Llm(err @ LlmError::BudgetExceeded { .. }) => Some(err.to_string()),
        _ => None,
    }
}

impl Engine {
    /// Let characters explore unexplored exits, generating places as they go.
    /// Judge deeds against watchers with a `judge` question.
    pub fn with_judge(mut self, judge: crate::watchers::Judge) -> Self {
        self.judge = Some(judge);
        self
    }

    pub fn with_director(mut self, director: crate::director::Director) -> Self {
        self.director = Some(director);
        self
    }

    pub fn with_factions(mut self, factions: crate::factions::Factions) -> Self {
        self.factions = Some(factions);
        self
    }

    pub fn with_growth(mut self, growth: Growth) -> Self {
        self.growth = Some(growth);
        self
    }

    /// Prepare to run `branch` from its head. The clock starts at the latest event's
    /// time, and every character with a mind is due immediately.
    pub async fn new(
        store: Store,
        branch: BranchId,
        world: WorldFile,
        minds: BTreeMap<EntityId, Arc<dyn Mind>>,
        resolver: Resolver,
        config: EngineConfig,
    ) -> Result<Self, SimError> {
        let head = store.head_seq(branch).await?;
        let last = store
            .events(
                branch,
                &EventQuery {
                    after_seq: Some(head.saturating_sub(1)),
                    ..Default::default()
                },
            )
            .await?;
        let now = last
            .last()
            .map(|e| e.world_time)
            .unwrap_or_else(|| world.start_time())
            .max(world.start_time());
        let busy = minds.keys().map(|k| (k.clone(), now)).collect();
        let (events, _) = broadcast::channel(1024);
        Ok(Self {
            store,
            branch,
            world,
            minds,
            resolver,
            config,
            busy,
            last_seen: BTreeMap::new(),
            now,
            beats: 0,
            events,
            fired: Default::default(),
            waiting: Default::default(),
            growth: None,
            grown: 0,
            prefetched: BTreeMap::new(),
            judge: None,
            deeds: Vec::new(),
            beats_since_judged: 0,
            sky: None,
            sleep_until: BTreeMap::new(),
            schedule_checked: now,
            ended: None,
            factions: None,
            director: None,
            director_next: None,
            director_notes: String::new(),
            branch_tx: tokio::sync::watch::Sender::new(branch),
        })
    }

    /// Every event the engine writes, as it writes it.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// The branch the run is writing to. Time travel moves it to a new branch.
    pub fn branch(&self) -> BranchId {
        self.branch
    }

    /// Follows the branch the run is writing to, as time travel moves it.
    pub fn follow_branch(&self) -> tokio::sync::watch::Receiver<BranchId> {
        self.branch_tx.subscribe()
    }

    /// This run's id, the scope of its spending cap (`run:<id>`).
    pub fn run_id(&self) -> &str {
        &self.config.run_id
    }

    pub fn now(&self) -> WorldTime {
        self.now
    }

    /// Stop once the clock would pass `d` beyond the current time.
    pub fn run_for(&mut self, d: WorldDuration) {
        self.config.until = Some(self.now + d);
    }

    async fn write(
        &self,
        draft: EventDraft,
        mut perceptions: Vec<PerceptionDraft>,
    ) -> Result<Event, StoreError> {
        // Each observer reads people they don't know by name as what they look like.
        if !perceptions.is_empty() {
            let (_, state) = self.store.head_state(self.branch).await?;
            // Sleepers perceive only what would wake them: their name, a
            // shout, words to them, a touch, a message, or their own doing.
            perceptions.retain(|p| {
                let Some(o) = state.get(&p.observer).filter(|o| crate::body::is_asleep(o)) else {
                    return true;
                };
                let first = o.name.split_whitespace().next().unwrap_or("");
                match p.channel {
                    tn_core::Sense::Proprioception
                    | tn_core::Sense::Touch
                    | tn_core::Sense::Message => true,
                    tn_core::Sense::Sound => {
                        p.text.contains("shout")
                            || p.text.contains(" to you")
                            || (!first.is_empty() && p.text.contains(first))
                    }
                    _ => false,
                }
            });
            // Posts on a channel are signed, not seen, so they keep their names.
            for p in perceptions
                .iter_mut()
                .filter(|p| p.channel != tn_core::Sense::Message)
            {
                p.text = recognize::for_observer(&state, &p.observer, &p.text);
            }
        }
        let ev = self.store.append(self.branch, draft, perceptions).await?;
        let _ = self.events.send(ev.clone());
        Ok(ev)
    }

    async fn meta(&self, m: MetaEvent) -> Result<(), SimError> {
        self.write(
            EventDraft::new(self.now, EventKind::Meta(m), Visibility::System),
            vec![],
        )
        .await?;
        Ok(())
    }

    /// Give characters who have never perceived anything a first look around.
    async fn first_look(&self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        for who in self.minds.keys() {
            if state.get(who).is_some_and(crate::creation::building) {
                continue;
            }
            let p = self
                .store
                .perspective(self.branch, who.clone(), None)
                .await?;
            if !p.perceptions(0).await?.is_empty() {
                continue;
            }
            let loc = state.location_of(who).cloned();
            let mut draft = EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary: format!("{} takes in their surroundings", name_of(&state, who)),
                    public_text: String::new(),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .by(who.clone());
            if let Some(l) = loc {
                draft = draft.at(l);
            }
            self.write(
                draft,
                vec![PerceptionDraft::full(
                    who.clone(),
                    tn_core::Sense::Sight,
                    look_around(&state, who),
                )],
            )
            .await?;
        }
        Ok(())
    }

    fn watcher_fired(&self, state: &WorldState) -> Option<String> {
        self.world.watchers.iter().find_map(|w| {
            (w.effect() == "end_scenario" && w.judge.is_none() && watcher_holds(w, state))
                .then(|| w.description.clone())
        })
    }

    /// Apply `set_prop` watchers whose conditions now hold, once each per run.
    /// Anyone who can newly see a person because of it notices them.
    async fn fire_setters(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let due: Vec<(String, tn_core::StateOp, String)> = self
            .world
            .watchers
            .iter()
            .filter(|w| {
                w.effect() == "set_prop" && w.judge.is_none() && !self.fired.contains(&w.id)
            })
            .filter(|w| watcher_holds(w, &state))
            .filter_map(|w| Some((w.id.clone(), w.set.as_ref()?.op(), w.description.clone())))
            .collect();
        for (id, op, description) in due {
            self.fired.insert(id);
            let (_, before) = self.store.head_state(self.branch).await?;
            let mut after = before.clone();
            if let Err(e) = after.apply(&op) {
                tracing::warn!(%e, "watcher could not set its property");
                continue;
            }
            let tn_core::StateOp::SetProp { entity, .. } = &op else {
                continue;
            };
            let loc = after.location_of(entity).cloned();
            let mut perceptions = Vec::new();
            if after
                .get(entity)
                .is_some_and(|e| e.kind == EntityKind::Character)
            {
                for b in crate::perceive::bystanders(&after, entity) {
                    if !crate::visibility::sees(&before, &b, entity)
                        && crate::visibility::sees(&after, &b, entity)
                    {
                        perceptions.push(PerceptionDraft::full(
                            b,
                            tn_core::Sense::Sight,
                            format!("You notice {} here.", name_of(&after, entity)),
                        ));
                    }
                }
            }
            let mut draft = EventDraft::new(
                self.now,
                EventKind::StateChange(vec![op.clone()]),
                Visibility::System,
            );
            if let Some(l) = loc {
                draft = draft.at(l);
            }
            self.wake(&perceptions, &[], &after);
            self.write(draft, perceptions).await?;
            tracing::info!(watcher = %description, "watcher set a property");
        }
        Ok(())
    }

    /// Award reward watchers whose conditions now hold, once per earner.
    async fn fire_rewards(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let due: Vec<(EntityId, String)> = self
            .world
            .watchers
            .iter()
            .filter(|w| w.effect() == "reward" && w.judge.is_none())
            .filter(|w| watcher_holds(w, &state))
            .filter_map(|w| {
                let who = w.who.clone().or_else(|| {
                    // A character the conditions are about, or one holding
                    // what they are about.
                    w.when
                        .iter()
                        .flat_map(|c| std::iter::once(c.entity.clone()).chain(c.within.clone()))
                        .find(|e| {
                            state
                                .get(&e.as_str().into())
                                .is_some_and(|x| x.kind == EntityKind::Character)
                        })
                })?;
                let who = EntityId::from(who.as_str());
                (!crate::watchers::has_earned(&state, &who, &w.id)).then(|| (who, w.id.clone()))
            })
            .collect();
        for (who, id) in due {
            self.grant(&who, &id, None).await?;
        }
        Ok(())
    }

    /// Ask the judge about the deeds since it last ran.
    async fn judge_deeds(&mut self) -> Result<(), SimError> {
        self.beats_since_judged = 0;
        if self.deeds.is_empty() {
            return Ok(());
        }
        let deeds = std::mem::take(&mut self.deeds);
        let Some(judge) = &self.judge else {
            return Ok(());
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let (verdicts, call) = judge.judge(&self.world, &state, &deeds).await?;
        for v in verdicts {
            tracing::info!(watcher = %v.watcher, character = %v.character, why = %v.why, ?call, "judged");
            self.grant(&v.character, &v.watcher, Some(v.why)).await?;
        }
        Ok(())
    }

    /// A watcher fires for `who`: rewards, quest progress, notices, and anyone
    /// it notifies.
    async fn grant(
        &mut self,
        who: &EntityId,
        watcher: &str,
        why: Option<String>,
    ) -> Result<(), SimError> {
        let Some(w) = self
            .world
            .watchers
            .iter()
            .find(|w| w.id == watcher)
            .cloned()
        else {
            return Ok(());
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        if crate::watchers::has_earned(&state, who, &w.id) {
            return Ok(());
        }
        let award = crate::watchers::award(&state, &self.world, who, &w);
        let source = Source::Watcher {
            watcher: w.id.clone(),
        };
        let mut draft = EventDraft::new(
            self.now,
            EventKind::StateChange(award.ops.clone()),
            Visibility::System,
        )
        .by(who.clone())
        .source(source.clone());
        if let Some(l) = state.location_of(who) {
            draft = draft.at(l.clone());
        }
        self.write(draft, vec![]).await?;
        tracing::info!(watcher = %w.id, character = %who, why = why.as_deref().unwrap_or(""), "watcher fired");
        for text in award.notices {
            self.whisper(who, text, source.clone()).await?;
        }
        let message = w
            .message
            .clone()
            .unwrap_or_else(|| format!("{} has done it: {}.", name_of(&state, who), w.description));
        for n in &w.notify {
            self.whisper(&EntityId::from(n.as_str()), message.clone(), source.clone())
                .await?;
        }
        if w.effect() == "end_scenario" {
            self.ended = Some(format!("{} ({})", w.description, name_of(&state, who)));
        }
        if let Some(c) = &w.choose {
            self.offer_choice(who, c).await?;
        }
        self.level_up(who).await?;
        Ok(())
    }

    /// If `who`'s XP has passed a level threshold, raise their level and offer
    /// the world's level-up choice once per level gained.
    async fn level_up(&mut self, who: &EntityId) -> Result<(), SimError> {
        if self.world.world.levels.is_empty() {
            return Ok(());
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        let Some(e) = state.get(who) else {
            return Ok(());
        };
        let xp = e
            .props
            .get(crate::watchers::XP)
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let reached = crate::choices::level_for(&self.world.world.levels, xp);
        let was = e
            .props
            .get(crate::choices::LEVEL)
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(1);
        if reached <= was {
            return Ok(());
        }
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                    entity: who.clone(),
                    key: crate::choices::LEVEL.into(),
                    value: serde_json::json!(reached),
                }]),
                Visibility::System,
            )
            .by(who.clone())
            .source(Source::Engine),
            vec![],
        )
        .await?;
        self.whisper(who, format!("You reached level {reached}."), Source::Engine)
            .await?;
        if let Some(c) = self.world.world.level_up.clone() {
            for _ in was..reached {
                self.offer_choice(who, &c).await?;
            }
        }
        Ok(())
    }

    /// Give every faction that is due its offscreen turn (design §12.1).
    async fn tick_factions(&mut self) -> Result<(), SimError> {
        use crate::factions;
        let Some(fx) = self.factions.clone() else {
            return Ok(());
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let due: Vec<tn_core::Entity> = state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Faction && factions::due(e, self.now))
            .cloned()
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        let (places, regions) = factions::places(&state);
        for f in due {
            let mut seen = f
                .props
                .get(factions::SEEN)
                .and_then(serde_json::Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut members = Vec::new();
            let mut reports = Vec::new();
            for m in factions::members(&f) {
                let Some(me) = state.get(&m) else {
                    continue;
                };
                members.push(match state.location_of(&m) {
                    Some(l) => format!("{} [{}], at {}", me.name, m, name_of(&state, l)),
                    None => format!("{} [{}]", me.name, m),
                });
                let after = seen
                    .get(m.as_str())
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                let p = self.store.perspective(self.branch, m.clone(), None).await?;
                let got = p.perceptions(after).await?;
                if let Some(last) = got.last() {
                    seen.insert(m.to_string(), serde_json::json!(last.seq));
                }
                reports.extend(factions::recent_reports(
                    &me.name,
                    got.into_iter()
                        .map(|p| p.text)
                        .filter(|t| !t.starts_with(&format!("Word from {}:", f.name)))
                        .collect(),
                ));
            }
            let recent: Vec<String> = self
                .store
                .events(
                    self.branch,
                    &EventQuery {
                        actor: Some(f.id.clone()),
                        kind_tag: Some("lore_fact".into()),
                        ..Default::default()
                    },
                )
                .await?
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::LoreFact(l) => Some(format!("[{}] {}", e.world_time, l.text)),
                    _ => None,
                })
                .collect();
            let recent = recent[recent.len().saturating_sub(8)..].to_vec();
            let view = factions::View {
                faction: f.clone(),
                now: self.now,
                members,
                reports,
                places: places.clone(),
                regions: regions.clone(),
                recent,
            };
            let turn = fx.turn(&view).await?.checked(&state, &f);
            self.apply_faction_turn(&f, turn, seen).await?;
        }
        Ok(())
    }

    async fn apply_faction_turn(
        &mut self,
        f: &tn_core::Entity,
        turn: crate::factions::Turn,
        seen: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), SimError> {
        use crate::factions;
        let source = Source::Faction {
            faction: f.id.clone(),
            call: turn.call,
        };
        let every = f
            .props
            .get("every_secs")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(86_400)
            .max(60);
        let set = |key: &str, value: serde_json::Value| tn_core::StateOp::SetProp {
            entity: f.id.clone(),
            key: key.into(),
            value,
        };
        let mut ops = vec![
            set("plan", serde_json::json!(turn.plan)),
            set(
                factions::NEXT_TICK,
                serde_json::json!((self.now + WorldDuration::secs(every)).0),
            ),
            set(factions::SEEN, serde_json::Value::Object(seen)),
        ];
        if let Some(r) = &turn.resources {
            ops.push(set("resources", serde_json::json!(r)));
        }
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .by(f.id.clone())
                .source(source.clone()),
            vec![],
        )
        .await?;
        for e in turn.events {
            let mut d = EventDraft::new(
                self.now,
                EventKind::LoreFact(tn_core::LoreFact {
                    text: e.summary,
                    subjects: vec![f.id.clone()],
                    location: e.location.clone(),
                    region: e.region,
                    tags: vec!["offscreen".into(), f.id.to_string()],
                }),
                Visibility::Referee,
            )
            .by(f.id.clone())
            .source(source.clone());
            if let Some(l) = e.location {
                d = d.at(l);
            }
            self.write(d, vec![]).await?;
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        for (m, text) in turn.orders {
            let p = vec![PerceptionDraft::full(
                m.clone(),
                tn_core::Sense::Message,
                format!("Word from {}: {text}", f.name),
            )];
            self.wake(&p, &[], &state);
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Outcome {
                        summary: format!(
                            "{} sends word to {}: {text}",
                            f.name,
                            name_of(&state, &m)
                        ),
                        public_text: String::new(),
                        hidden_truth: None,
                        duration: None,
                    },
                    Visibility::Targeted {
                        audience: vec![m.clone()],
                    },
                )
                .by(f.id.clone())
                .source(source.clone()),
                p,
            )
            .await?;
        }
        for sp in turn.spawn {
            let mut extra = tn_core::Props::new();
            extra.insert("faction".into(), serde_json::json!(f.id));
            self.add_person(
                &sp.name,
                &sp.description,
                &sp.sheet,
                &sp.goals,
                &sp.location,
                extra,
                &format!("{} arrives, sent by {}", sp.name, f.name),
                source.clone(),
                true,
            )
            .await?;
        }
        Ok(())
    }

    /// Put a new person with a mind at `location`, and let those there see
    /// them arrive.
    #[allow(clippy::too_many_arguments)]
    async fn add_person(
        &mut self,
        name: &str,
        description: &str,
        sheet: &str,
        goals: &str,
        location: &EntityId,
        extra: tn_core::Props,
        summary: &str,
        source: Source,
        announce: bool,
    ) -> Result<EntityId, SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let id = crate::worldbuild::fresh_id(&state, &[], name);
        let mut props = extra;
        props.insert("description".into(), serde_json::json!(description));
        props.insert("sheet".into(), serde_json::json!(sheet));
        props.insert("goals".into(), serde_json::json!(goals));
        props.insert("mind".into(), serde_json::json!("npc"));
        let ops = vec![tn_core::StateOp::Create {
            id: id.clone(),
            kind: EntityKind::Character,
            name: name.to_owned(),
            container: Some(location.clone()),
            props,
        }];
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .at(location.clone())
                .by(id.clone())
                .source(source.clone()),
            vec![],
        )
        .await?;
        let (_, after) = self.store.head_state(self.branch).await?;
        if let (Some(g), Some(e)) = (&self.growth, after.get(&id)) {
            let mind = (g.mind_for)(e);
            self.minds.insert(id.clone(), mind);
            self.busy
                .insert(id.clone(), self.now + WorldDuration::secs(5));
        }
        // Someone summoned was seen appearing in the ruling that made them.
        let perceptions: Vec<PerceptionDraft> = crate::perceive::entrance(&after, &id, "")
            .into_iter()
            .filter(|p| announce || p.observer == id)
            .collect();
        self.wake(&perceptions, &[&id], &after);
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary: summary.to_owned(),
                    public_text: String::new(),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .at(location.clone())
            .by(id.clone())
            .source(source),
            perceptions,
        )
        .await?;
        Ok(id)
    }

    /// Let the director look at the world and pull its levers, if it's time
    /// (design §12.2).
    async fn direct(&mut self) -> Result<(), SimError> {
        use crate::director::{Action, View};
        let Some(d) = self.director.clone() else {
            return Ok(());
        };
        let Some((hours, max_actions)) = self.world.world.director.cadence() else {
            return Ok(());
        };
        let period = WorldDuration::secs((hours * 3600.0).round() as i64);
        if self.director_next.is_none() {
            // Pick up where an earlier run left off.
            let mut last = None;
            for e in self
                .store
                .events(
                    self.branch,
                    &EventQuery {
                        kind_tag: Some("meta".into()),
                        ..Default::default()
                    },
                )
                .await?
            {
                if let (Source::Director { .. }, EventKind::Meta(MetaEvent::Comment { text })) =
                    (&e.source, &e.kind)
                    && let Some(n) = text.strip_prefix(DIRECTOR_NOTES)
                {
                    last = Some(e.world_time);
                    self.director_notes = n.trim().to_owned();
                }
            }
            self.director_next = Some(last.unwrap_or(self.world.start_time()) + period);
        }
        if self.director_next.is_some_and(|t| self.now < t) {
            return Ok(());
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        let place = |id: Option<&EntityId>| {
            id.map(|l| name_of(&state, l))
                .unwrap_or_else(|| "nowhere yet".into())
        };
        let mut characters = Vec::new();
        for c in state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Character)
        {
            if crate::creation::building(c) {
                continue;
            }
            let mut line = format!(
                "{} [{}], at {}{}.\n  Goals: {}",
                c.name,
                c.id,
                place(state.location_of(&c.id)),
                if self.minds.contains_key(&c.id) {
                    ""
                } else {
                    " (doesn't act)"
                },
                c.prop_str("goals").unwrap_or("").trim().replace('\n', " ")
            );
            let quests = crate::watchers::quest_lines(c);
            if !quests.is_empty() {
                line.push_str(&format!(
                    "\n  Quests: {}",
                    quests.join("; ").replace('\n', " ")
                ));
            }
            characters.push(line);
        }
        let head = self.store.head_seq(self.branch).await?;
        let recent: Vec<String> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    after_seq: Some(head.saturating_sub(400)),
                    ..Default::default()
                },
            )
            .await?
            .iter()
            .filter_map(|e| {
                let line = crate::resolver::recent_line(&e.kind, &state)?;
                Some(format!(
                    "[{}] at {}: {line}",
                    e.world_time,
                    place(e.location.as_ref())
                ))
            })
            .collect();
        let recent = recent[recent.len().saturating_sub(40)..].to_vec();
        let factions = state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Faction)
            .map(|f| {
                format!(
                    "{} [{}]: wants {}; plan: {}",
                    f.name,
                    f.id,
                    f.prop_str("goals").unwrap_or("?").trim(),
                    f.prop_str("plan").unwrap_or("(none)").trim()
                )
            })
            .collect();
        let places = state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Location)
            .map(|l| format!("{} [{}]", l.name, l.id))
            .take(80)
            .collect();
        let attention = self
            .store
            .render_counts(self.branch)
            .await?
            .into_iter()
            .map(|(c, n)| format!("{}: {n} scene(s) read", name_of(&state, &c)))
            .collect();
        let view = View {
            now: self.now,
            characters,
            recent,
            factions,
            places,
            quests: self
                .world
                .quests
                .iter()
                .map(|q| format!("{}: {}", q.id, q.title))
                .collect(),
            attention,
            notes: self.director_notes.clone(),
            max_actions,
        };
        let plan = d.plan(&view).await?;
        self.director_next = Some(self.now + period);
        let source = Source::Director { call: plan.call };
        self.director_notes = plan.notes.clone();
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Meta(MetaEvent::Comment {
                    text: format!("{DIRECTOR_NOTES}{}", plan.notes),
                }),
                Visibility::Referee,
            )
            .source(source.clone()),
            vec![],
        )
        .await?;
        let is = |id: &EntityId, kind: EntityKind| state.get(id).is_some_and(|e| e.kind == kind);
        for a in plan.actions {
            let note = match a {
                Action::Inject { location, text } if is(&location, EntityKind::Location) => {
                    let present: Vec<EntityId> = state
                        .contents(&location)
                        .filter(|e| e.kind == EntityKind::Character)
                        .map(|e| e.id.clone())
                        .collect();
                    let perceptions: Vec<PerceptionDraft> = present
                        .iter()
                        .map(|c| {
                            PerceptionDraft::full(c.clone(), tn_core::Sense::Sight, text.clone())
                        })
                        .collect();
                    self.wake(&perceptions, &[], &state);
                    self.write(
                        EventDraft::new(
                            self.now,
                            EventKind::Outcome {
                                summary: text.clone(),
                                public_text: text.clone(),
                                hidden_truth: None,
                                duration: None,
                            },
                            Visibility::Perceivable,
                        )
                        .at(location.clone())
                        .source(source.clone()),
                        perceptions,
                    )
                    .await?;
                    format!("at {}: {text}", name_of(&state, &location))
                }
                Action::Whisper { to, text } if is(&to, EntityKind::Character) => {
                    self.whisper(&to, text.clone(), source.clone()).await?;
                    format!("whispers to {}: {text}", name_of(&state, &to))
                }
                Action::Create {
                    name,
                    description,
                    sheet,
                    goals,
                    location,
                } if is(&location, EntityKind::Location) => {
                    let summary = format!("{name} arrives");
                    self.add_person(
                        &name,
                        &description,
                        &sheet,
                        &goals,
                        &location,
                        tn_core::Props::new(),
                        &summary,
                        source.clone(),
                        true,
                    )
                    .await?;
                    format!(
                        "brings in {name} at {}: {goals}",
                        name_of(&state, &location)
                    )
                }
                Action::OfferQuest { to, quest } if is(&to, EntityKind::Character) => {
                    let Some(q) = self.world.quests.iter().find(|q| q.id == quest).cloned() else {
                        continue;
                    };
                    let c = state.get(&to).expect("checked");
                    let mut quests = c
                        .props
                        .get(crate::watchers::QUESTS)
                        .and_then(serde_json::Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    if quests.contains_key(&q.id) {
                        continue;
                    }
                    quests.insert(q.id.clone(), q.entry(&self.world.watchers));
                    self.write(
                        EventDraft::new(
                            self.now,
                            EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                                entity: to.clone(),
                                key: crate::watchers::QUESTS.into(),
                                value: serde_json::Value::Object(quests),
                            }]),
                            Visibility::System,
                        )
                        .by(to.clone())
                        .source(source.clone()),
                        vec![],
                    )
                    .await?;
                    self.whisper(
                        &to,
                        format!("New quest: {}. {}", q.title, q.description.trim()),
                        source.clone(),
                    )
                    .await?;
                    format!("offers {} the quest {}", name_of(&state, &to), q.title)
                }
                Action::AddGoal { to, goal } if is(&to, EntityKind::Character) => {
                    let goals = state
                        .get(&to)
                        .and_then(|c| c.prop_str("goals"))
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    self.write(
                        EventDraft::new(
                            self.now,
                            EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                                entity: to.clone(),
                                key: "goals".into(),
                                value: serde_json::json!(format!("{goals}\n\n{goal}").trim()),
                            }]),
                            Visibility::System,
                        )
                        .by(to.clone())
                        .source(source.clone()),
                        vec![],
                    )
                    .await?;
                    format!("adds a goal for {}: {goal}", name_of(&state, &to))
                }
                other => {
                    tracing::warn!(action = ?other, "director action names something that isn't there");
                    continue;
                }
            };
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Meta(MetaEvent::Inject {
                        note: format!("Director {note}"),
                    }),
                    Visibility::System,
                )
                .source(source.clone()),
                vec![],
            )
            .await?;
        }
        Ok(())
    }

    /// Move character creation along (design §11.3): offer each build's next
    /// section, have the author's mind make it when it is theirs, and insert
    /// characters whose builds are done. Characters being built don't act.
    /// Returns whether any build is waiting on a human.
    async fn build_characters(&mut self) -> Result<bool, SimError> {
        use crate::creation::{self, Next};
        let (_, state) = self.store.head_state(self.branch).await?;
        let builds: Vec<EntityId> = state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Character && creation::building(e))
            .map(|e| e.id.clone())
            .collect();
        let mut awaiting = false;
        for who in builds {
            self.busy.remove(&who);
            // Each pass takes one step; a build has a few sections at most.
            for _ in 0..32 {
                let (_, state) = self.store.head_state(self.branch).await?;
                let Some(e) = state.get(&who).cloned() else {
                    break;
                };
                let Some(b) = creation::build_of(&e) else {
                    break;
                };
                match creation::next(&e, &b) {
                    Next::Offer(def) => {
                        let mut ops = Vec::new();
                        match creation::section(&self.world, &e, &def, &b) {
                            Some(p) if !p.options.is_empty() => {
                                if let Some((o, _)) = crate::choices::offer_pending(&state, &who, p)
                                {
                                    ops = o;
                                }
                            }
                            _ => {}
                        }
                        if ops.is_empty() {
                            // Nothing to pick here: skip the section.
                            let mut v = e.props[creation::BUILD].clone();
                            v["next"] = serde_json::json!(b.next + 1);
                            ops.push(tn_core::StateOp::SetProp {
                                entity: who.clone(),
                                key: creation::BUILD.into(),
                                value: v,
                            });
                        }
                        self.write(
                            EventDraft::new(
                                self.now,
                                EventKind::StateChange(ops),
                                Visibility::System,
                            )
                            .by(who.clone())
                            .source(Source::Engine),
                            vec![],
                        )
                        .await?;
                    }
                    Next::Waiting(id, p) => {
                        let human = match p.chooser {
                            tn_world::Chooser::Human => true,
                            tn_world::Chooser::AgentProposes => p.proposal.is_some(),
                            tn_world::Chooser::Agent => false,
                        };
                        let Some(mind) = self.minds.get(&who).cloned().filter(|_| !human) else {
                            awaiting = true;
                            break;
                        };
                        let mut feedback = None;
                        let mut made = None;
                        for _ in 0..3 {
                            let pick = match mind
                                .build(crate::mind::BuildTurn {
                                    me: &e,
                                    id: &id,
                                    choice: &p,
                                    left: b.left,
                                    earlier: creation::earlier(&e),
                                    feedback: feedback.clone(),
                                })
                                .await
                            {
                                Ok(pick) => pick,
                                Err(SimError::Mind { message, .. }) => {
                                    feedback = Some(message);
                                    continue;
                                }
                                Err(e) => return Err(e),
                            };
                            let res = match p.chooser {
                                tn_world::Chooser::AgentProposes => {
                                    crate::choices::propose(&state, &who, &id, &pick)
                                }
                                _ => crate::choices::apply(&state, &who, &id, &pick)
                                    .map(|(ops, _)| ops),
                            };
                            match res {
                                Ok(ops) => {
                                    made = Some(ops);
                                    break;
                                }
                                Err(why) => feedback = Some(why),
                            }
                        }
                        let Some(ops) = made else {
                            tracing::warn!(character = %who, choice = %id, reason = ?feedback, "build pick failed; trying again next beat");
                            break;
                        };
                        self.write(
                            EventDraft::new(
                                self.now,
                                EventKind::StateChange(ops),
                                Visibility::System,
                            )
                            .by(who.clone())
                            .source(Source::Mind {
                                actor: who.clone(),
                                call: None,
                            }),
                            vec![],
                        )
                        .await?;
                    }
                    Next::Insert(start) => {
                        self.insert(&e, start).await?;
                        break;
                    }
                }
            }
        }
        Ok(awaiting)
    }

    /// Put a built character into the world: at their start, or where the
    /// worldbuilder places them, or else the first place in the world file.
    async fn insert(&mut self, e: &tn_core::Entity, start: Option<String>) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let who = e.id.clone();
        let is_place = |id: &EntityId| {
            state
                .get(id)
                .is_some_and(|l| l.kind == EntityKind::Location)
        };
        let mut placement = start
            .map(|s| EntityId::from(s.as_str()))
            .filter(is_place)
            .map(|location| crate::worldbuild::Placement {
                location,
                arrival: String::new(),
                situation: String::new(),
            });
        let mut call = None;
        if placement.is_none()
            && let Some(g) = &self.growth
        {
            let mut places: Vec<(EntityId, String, String)> = state
                .entities
                .values()
                .filter(|l| l.kind == EntityKind::Location)
                .map(|l| {
                    (
                        l.id.clone(),
                        l.name.clone(),
                        l.prop_str("description").unwrap_or("").to_owned(),
                    )
                })
                .collect();
            places.truncate(60);
            let (p, c) = g.builder.place(e, &places).await?;
            placement = p;
            call = Some(c);
        }
        let placement = match placement {
            Some(p) => p,
            None => {
                let Some(location) = self
                    .world
                    .locations
                    .iter()
                    .map(|l| EntityId::from(l.id.as_str()))
                    .find(is_place)
                    .or_else(|| {
                        state
                            .entities
                            .values()
                            .find(|l| l.kind == EntityKind::Location)
                            .map(|l| l.id.clone())
                    })
                else {
                    tracing::warn!(character = %who, "nowhere to insert a built character");
                    return Ok(());
                };
                crate::worldbuild::Placement {
                    location,
                    arrival: String::new(),
                    situation: String::new(),
                }
            }
        };
        let mut ops = vec![
            tn_core::StateOp::MoveTo {
                entity: who.clone(),
                container: placement.location.clone(),
            },
            tn_core::StateOp::SetProp {
                entity: who.clone(),
                key: crate::creation::BUILD.into(),
                value: serde_json::Value::Null,
            },
        ];
        if !placement.situation.is_empty() {
            let sheet = e.prop_str("sheet").unwrap_or("").trim();
            ops.push(tn_core::StateOp::SetProp {
                entity: who.clone(),
                key: "sheet".into(),
                value: serde_json::json!(
                    format!("{sheet}\n\nStarting situation: {}", placement.situation)
                        .trim()
                        .to_owned()
                ),
            });
        }
        let source = match call {
            Some(c) => Source::Worldbuilder { call: Some(c) },
            None => Source::Engine,
        };
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(ops.clone()),
                Visibility::System,
            )
            .at(placement.location.clone())
            .by(who.clone())
            .source(source),
            vec![],
        )
        .await?;
        let mut after = state.clone();
        after.apply_all(&ops).map_err(|(_, err)| SimError::Mind {
            character: who.clone(),
            message: err.to_string(),
        })?;
        let perceptions = crate::perceive::entrance(&after, &who, &placement.arrival);
        self.wake(&perceptions, &[&who], &after);
        let summary = if placement.arrival.is_empty() {
            format!(
                "{} enters the story at {}",
                e.name,
                name_of(&after, &placement.location)
            )
        } else {
            format!("{} enters the story: {}", e.name, placement.arrival)
        };
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary,
                    public_text: String::new(),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .at(placement.location)
            .by(who.clone()),
            perceptions,
        )
        .await?;
        if self.minds.contains_key(&who) {
            self.busy.insert(who.clone(), self.now);
        }
        Ok(())
    }

    /// Offer choice `def` to `who`, generating options if it asks for them.
    pub async fn offer_choice(&mut self, who: &EntityId, def: &str) -> Result<(), SimError> {
        let Some(def) = self.world.choices.iter().find(|c| c.id == def).cloned() else {
            return Ok(());
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let Some(e) = state.get(who).cloned() else {
            return Ok(());
        };
        let mut options = crate::choices::eligible(&e, def.all_options(&self.world.catalog));
        if let (Some(n), Some(judge)) = (def.generate, &self.judge) {
            let deeds: Vec<String> = self
                .store
                .events(
                    self.branch,
                    &EventQuery {
                        actor: Some(who.clone()),
                        kind_tag: Some("outcome".into()),
                        ..Default::default()
                    },
                )
                .await?
                .into_iter()
                .filter_map(|ev| match ev.kind {
                    EventKind::Outcome { summary, .. } => Some(format!("- {summary}")),
                    _ => None,
                })
                .collect();
            let deeds = &deeds[deeds.len().saturating_sub(25)..];
            let (more, _) = judge.propose_options(&e, deeds, &def, n).await?;
            options.extend(more);
        }
        if options.is_empty() {
            tracing::warn!(choice = %def.id, "no options to offer");
            return Ok(());
        }
        let chooser = crate::choices::chooser_for(&e, &def, self.world.world.chooser);
        let p = crate::choices::Pending::new(&def, options, chooser).with_quests(&self.world);
        let Some((ops, id)) = crate::choices::offer_pending(&state, who, p) else {
            return Ok(());
        };
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .by(who.clone())
                .source(Source::Engine),
            vec![],
        )
        .await?;
        let text = match chooser {
            tn_world::Chooser::Human => format!(
                "Your author has a choice to make for you: {}",
                def.prompt.trim()
            ),
            _ => format!(
                "You have a choice to make [{id}]: {} Use the choose tool when you're ready; you can act meanwhile.",
                def.prompt.trim()
            ),
        };
        self.whisper(who, text, Source::Engine).await?;
        Ok(())
    }

    /// Tell a character something from outside the story.
    /// Deal with anyone who has died: a time traveller goes back instead, and
    /// anyone else stops acting.
    async fn handle_deaths(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let dead: Vec<EntityId> = self
            .busy
            .keys()
            .filter(|c| state.get(c).is_some_and(timetravel::is_dead))
            .cloned()
            .collect();
        for who in dead {
            if let Some(to) = self.death_target(&state, &who).await? {
                self.travel(&who, to, None, true).await?;
                return Ok(());
            }
            tracing::info!(character = %who, "died");
            self.busy.remove(&who);
            self.waiting.remove(&who);
        }
        Ok(())
    }

    fn may_return(&self, e: &tn_core::Entity) -> bool {
        let Some(tt) = &self.world.world.time_travel else {
            return false;
        };
        timetravel::is_traveller(e)
            && tt
                .max_returns
                .is_none_or(|m| timetravel::returns(e) < u64::from(m))
    }

    /// Where `who`, who has just died, goes instead, if anywhere.
    async fn death_target(
        &self,
        state: &WorldState,
        who: &EntityId,
    ) -> Result<Option<timetravel::SavePoint>, SimError> {
        let Some(tt) = &self.world.world.time_travel else {
            return Ok(None);
        };
        let Some(e) = state.get(who) else {
            return Ok(None);
        };
        if tt.on_death == tn_world::OnDeath::Off || !self.may_return(e) {
            return Ok(None);
        }
        if tt.on_death == tn_world::OnDeath::LastSave
            && let Some(s) = timetravel::saves(e).pop()
        {
            return Ok(Some(s));
        }
        let seq = self.start_seq(who).await?;
        Ok(Some(timetravel::SavePoint {
            id: "start".into(),
            label: "the start".into(),
            branch: self.branch,
            seq,
            time: self.time_at(self.branch, seq).await?,
        }))
    }

    /// The start of the story for `who`: just after the world was imported, or
    /// once they entered the story if they were built.
    async fn start_seq(&self, who: &EntityId) -> Result<u64, SimError> {
        let imported = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    limit: Some(2000),
                    ..Default::default()
                },
            )
            .await?
            .iter()
            .take_while(|e| e.source == Source::Import)
            .map(|e| e.seq)
            .last()
            .unwrap_or(0);
        let building = |s: &WorldState| {
            s.get(who)
                .is_none_or(|e| crate::creation::building(e) || e.container.is_none())
        };
        if !building(&self.store.state_at(self.branch, imported).await?) {
            return Ok(imported);
        }
        // Being built ends once, so find when by bisecting.
        let (mut lo, mut hi) = (imported, self.store.head_seq(self.branch).await?);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if building(&self.store.state_at(self.branch, mid).await?) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        // Up to the entrance itself, so they arrive and are seen arriving.
        let entered = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    after_seq: Some(hi),
                    actor: Some(who.clone()),
                    kind_tag: Some("outcome".into()),
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .await?;
        Ok(entered.first().map(|e| e.seq).unwrap_or(hi))
    }

    async fn time_at(&self, branch: BranchId, seq: u64) -> Result<WorldTime, SimError> {
        Ok(self
            .store
            .events(
                branch,
                &EventQuery {
                    after_seq: Some(seq.saturating_sub(1)),
                    up_to: Some(seq),
                    ..Default::default()
                },
            )
            .await?
            .first()
            .map(|e| e.world_time)
            .unwrap_or_else(|| self.world.start_time())
            .max(self.world.start_time()))
    }

    /// Tell `who` privately how their attempt went.
    async fn tell(
        &self,
        who: &EntityId,
        text: &str,
        cause: Option<EventId>,
    ) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let mut draft = EventDraft::new(
            self.now,
            EventKind::Outcome {
                summary: format!("{}: {text}", name_of(&state, who)),
                public_text: String::new(),
                hidden_truth: None,
                duration: None,
            },
            Visibility::private(who.clone()),
        )
        .by(who.clone());
        if let Some(c) = cause {
            draft = draft.caused_by(c);
        }
        self.write(
            draft,
            vec![PerceptionDraft::full(
                who.clone(),
                tn_core::Sense::Magic,
                text,
            )],
        )
        .await?;
        Ok(())
    }

    /// Make a save point for `who` at this moment.
    async fn save_point(
        &mut self,
        who: &EntityId,
        label: &str,
        cause: EventId,
    ) -> Result<(), SimError> {
        let (head, state) = self.store.head_state(self.branch).await?;
        let Some(e) = state.get(who).filter(|e| timetravel::slots(e) > 0) else {
            return self
                .tell(
                    who,
                    "Nothing happens: you have no power over time.",
                    Some(cause),
                )
                .await;
        };
        let ops = timetravel::add_save(e, label, self.branch, head, self.now);
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .by(who.clone())
                .caused_by(cause),
            vec![],
        )
        .await?;
        let (_, after) = self.store.head_state(self.branch).await?;
        let s = after
            .get(who)
            .and_then(|e| timetravel::saves(e).pop())
            .expect("just saved");
        self.tell(
            who,
            &format!(
                "You fix this moment in your mind: save point [{}] {}.",
                s.id, s.label
            ),
            Some(cause),
        )
        .await
    }

    /// Send `who` back to their save point `save`. False if they can't go.
    async fn return_to(
        &mut self,
        who: &EntityId,
        save: &str,
        cause: EventId,
    ) -> Result<bool, SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let Some(e) = state.get(who) else {
            return Ok(false);
        };
        let Some(to) = timetravel::saves(e).into_iter().find(|s| s.id == save) else {
            self.tell(
                who,
                &format!(
                    "You reach for save point {save}, but there is no such moment to return to."
                ),
                Some(cause),
            )
            .await?;
            return Ok(false);
        };
        if !self.may_return(e) {
            self.tell(
                who,
                "You reach back through time, but it no longer yields to you.",
                Some(cause),
            )
            .await?;
            return Ok(false);
        }
        self.travel(who, to, Some(cause), false).await?;
        Ok(true)
    }

    /// Fork the world at `to` and carry on there, with `who` remembering the
    /// timeline they left. The old branch is paused, with a note saying where
    /// the story went.
    async fn travel(
        &mut self,
        who: &EntityId,
        to: timetravel::SavePoint,
        cause: Option<EventId>,
        died: bool,
    ) -> Result<(), SimError> {
        let tt = self.world.world.time_travel.clone().unwrap_or_default();
        let old = self.branch;
        let (_, old_state) = self.store.head_state(old).await?;
        let me = old_state.get(who).cloned().ok_or_else(|| SimError::Mind {
            character: who.clone(),
            message: "a time traveller who doesn't exist".into(),
        })?;
        let left_at = self.now;
        let label = if died {
            format!("{} wakes at {} after dying", me.name, to.label)
        } else {
            format!("{} returns to {}", me.name, to.label)
        };
        tracing::info!(character = %who, to = %to.label, "time travel");

        // What they remember of the timeline they leave, from their own view.
        let p = self.store.perspective(old, who.clone(), None).await?;
        let (entries, mem) = crate::memory::load(&p).await?;
        let last: Vec<String> = entries
            .iter()
            .rev()
            .take(15)
            .map(|e| e.text.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        let new = self.store.fork(to.branch, to.seq, &label).await?;
        self.branch = new.id;
        self.now = to.time;
        self.meta(MetaEvent::BranchCreated {
            label: label.clone(),
        })
        .await?;

        if tt.keep_places {
            let mut generated = Vec::new();
            for tag in ["state_change", "lore_fact"] {
                generated.extend(
                    self.store
                        .events(
                            old,
                            &EventQuery {
                                kind_tag: Some(tag.into()),
                                ..Default::default()
                            },
                        )
                        .await?
                        .into_iter()
                        .filter(|e| matches!(e.source, Source::Worldbuilder { .. })),
                );
            }
            generated.sort_by_key(|e| e.seq);
            let (_, state) = self.store.head_state(self.branch).await?;
            let (ops, lore) = timetravel::replay_places(&generated, &state);
            if !ops.is_empty() {
                self.write(
                    EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                        .source(Source::Worldbuilder { call: None }),
                    vec![],
                )
                .await?;
            }
            let known: std::collections::BTreeSet<String> = self
                .store
                .events(
                    self.branch,
                    &EventQuery {
                        kind_tag: Some("lore_fact".into()),
                        ..Default::default()
                    },
                )
                .await?
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::LoreFact(f) => Some(f.text),
                    _ => None,
                })
                .collect();
            let (_, state) = self.store.head_state(self.branch).await?;
            for f in lore {
                if known.contains(&f.text)
                    || f.location.as_ref().is_some_and(|l| state.get(l).is_none())
                {
                    continue;
                }
                let mut draft = EventDraft::new(
                    self.now,
                    EventKind::LoreFact(f.clone()),
                    Visibility::Referee,
                )
                .source(Source::Worldbuilder { call: None });
                if let Some(l) = f.location {
                    draft = draft.at(l);
                }
                self.write(draft, vec![]).await?;
            }
        }

        // What carries over: save points, the count of returns, and progress if
        // the world keeps it.
        let (_, state) = self.store.head_state(self.branch).await?;
        let now_me = state.get(who).cloned();
        let mut carry = Vec::new();
        let mut keys = vec![
            timetravel::SAVES,
            timetravel::SAVES_MADE,
            timetravel::TIME_TRAVEL,
        ];
        if tt.keep_progress {
            keys.extend(timetravel::PROGRESS);
        }
        for k in keys {
            let v = me.props.get(k).cloned().unwrap_or(serde_json::Value::Null);
            if now_me
                .as_ref()
                .and_then(|e| e.props.get(k))
                .cloned()
                .unwrap_or(serde_json::Value::Null)
                != v
            {
                carry.push(tn_core::StateOp::SetProp {
                    entity: who.clone(),
                    key: k.into(),
                    value: v,
                });
            }
        }
        carry.push(tn_core::StateOp::SetProp {
            entity: who.clone(),
            key: timetravel::RETURNS.into(),
            value: serde_json::json!(timetravel::returns(&me) + 1),
        });
        if now_me.is_some() {
            self.write(
                EventDraft::new(self.now, EventKind::StateChange(carry), Visibility::System)
                    .by(who.clone()),
                vec![],
            )
            .await?;
        }

        // They remember.
        for m in &mem.durable {
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Memory {
                        text: format!(
                            "From a timeline that never happened: {}",
                            m.text
                                .trim_start_matches("(A memory: ")
                                .trim_end_matches(')')
                        ),
                        through_seq: 0,
                        summary: false,
                    },
                    Visibility::private(who.clone()),
                )
                .by(who.clone()),
                vec![],
            )
            .await?;
        }
        let mut text = if died {
            format!(
                "You died, at {left_at}. And then you are here again, alive, at {} ({}), as if none of it had happened. \
                 Nobody else remembers what you remember.",
                to.label, self.now
            )
        } else {
            format!(
                "The world folds back to your save point, {} ({}). Everything since then is undone for everyone but you: \
                 you remember the timeline you left, at {left_at}, and nobody else does.",
                to.label, self.now
            )
        };
        if let Some(s) = &mem.summary {
            text.push_str(&format!("\n\nWhat you remember of it: {s}"));
        }
        if !last.is_empty() {
            text.push_str(&format!(
                "\n\nThe last things you remember from it:\n{}",
                last.join("\n")
            ));
        }
        let mut draft = EventDraft::new(
            self.now,
            EventKind::Outcome {
                summary: format!("{label} (from {left_at})"),
                public_text: String::new(),
                hidden_truth: None,
                duration: None,
            },
            Visibility::private(who.clone()),
        )
        .by(who.clone());
        if let Some(l) = state.location_of(who) {
            draft = draft.at(l.clone());
        }
        self.write(
            draft,
            vec![PerceptionDraft::full(
                who.clone(),
                tn_core::Sense::Magic,
                text,
            )],
        )
        .await?;

        // The old timeline waits, paused, with a pointer to where it went.
        let mut note = EventDraft::new(
            left_at,
            EventKind::Meta(MetaEvent::Comment {
                text: format!(
                    "Time travel: {label}. The story continues on branch {}.",
                    new.id
                ),
            }),
            Visibility::System,
        );
        if let Some(c) = cause {
            note = note.caused_by(c);
        }
        self.store.append(old, note, vec![]).await?;
        self.store.set_paused(old, true).await?;

        // Everyone starts again from here.
        for h in self.prefetched.values() {
            h.abort();
        }
        self.prefetched.clear();
        self.busy = self
            .minds
            .keys()
            .filter(|k| {
                state
                    .get(k)
                    .is_some_and(|e| !timetravel::is_dead(e) && !crate::creation::building(e))
            })
            .map(|k| (k.clone(), self.now))
            .collect();
        self.last_seen.clear();
        self.waiting.clear();
        self.fired.clear();
        self.deeds.clear();
        self.beats_since_judged = 0;
        self.ended = None;
        self.director_next = None;
        self.director_notes.clear();
        self.branch_tx.send_replace(new.id);
        Ok(())
    }

    async fn whisper(
        &mut self,
        to: &EntityId,
        text: String,
        source: Source,
    ) -> Result<(), SimError> {
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Meta(MetaEvent::Whisper {
                    to: to.clone(),
                    text,
                }),
                Visibility::private(to.clone()),
            )
            .source(source),
            vec![],
        )
        .await?;
        Ok(())
    }
}

fn watcher_holds(w: &tn_world::WatcherDef, state: &WorldState) -> bool {
    conditions_hold(&w.when, state)
}

/// Untimed schedules that have fired, kept on the first thing they watch.
/// Whom a summoned person obeys.
const SERVES: &str = "serves";
/// World time (ms) when a summoned person fades away.
const SUMMONED_UNTIL: &str = "summoned_until";
/// The place a summoned person can't leave.
const BOUND_TO: &str = "bound_to";
const SCHEDULES_DONE: &str = "schedules_done";

fn schedule_done(state: &WorldState, s: &tn_world::ScheduleDef) -> bool {
    s.when
        .first()
        .and_then(|c| state.get(&c.entity.as_str().into()))
        .and_then(|e| e.props.get(SCHEDULES_DONE))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(s.id.as_str())))
}

/// When the next summoned person fades away, if anyone will.
fn next_fading(state: &WorldState) -> Option<WorldTime> {
    state
        .entities
        .values()
        .filter_map(|e| e.props.get(SUMMONED_UNTIL)?.as_i64())
        .min()
        .map(WorldTime)
}

fn conditions_hold(when: &[tn_world::ConditionDef], state: &WorldState) -> bool {
    when.iter().all(|c| {
        let id: EntityId = c.entity.as_str().into();
        let at_ok =
            c.at.as_ref()
                .is_none_or(|at| state.location_of(&id).map(|l| l.as_str()) == Some(at.as_str()));
        let within_ok = c.within.as_ref().is_none_or(|w| {
            let mut cur = state.get(&id).and_then(|e| e.container.clone());
            while let Some(c) = cur {
                if c.as_str() == w {
                    return true;
                }
                cur = state.get(&c).and_then(|e| e.container.clone());
            }
            false
        });
        state.get(&id).is_some() && at_ok && within_ok
    })
}

impl Engine {
    /// Run until a stop condition.
    pub async fn run(&mut self) -> Result<StopReason, SimError> {
        self.run_while(&AtomicBool::new(false)).await
    }

    /// Run until a stop reason, or until `stop` is set; it is checked between
    /// beats, so the beat in progress finishes first.
    pub async fn run_while(&mut self, stop: &AtomicBool) -> Result<StopReason, SimError> {
        if self.minds.is_empty() {
            return Ok(StopReason::NoActors);
        }
        self.first_look().await?;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(StopReason::Stopped);
            }
            if let Some(reason) = self.step().await? {
                // Judge what's left, so deeds near the end still count.
                if !matches!(reason, StopReason::Budget(_)) && !self.deeds.is_empty() {
                    self.judge_deeds().await?;
                }
                return Ok(reason);
            }
        }
    }

    /// Run one beat. Returns a reason when the run should stop.
    pub async fn step(&mut self) -> Result<Option<StopReason>, SimError> {
        self.handle_deaths().await?;
        self.dismiss_summons().await?;
        self.end_conditions().await?;
        self.fire_setters().await?;
        self.fire_schedules().await?;
        self.fire_rewards().await?;
        if let Some(reason) = self.ended.take() {
            self.meta(MetaEvent::ScenarioEnd {
                reason: reason.clone(),
            })
            .await?;
            return Ok(Some(StopReason::ScenarioEnd(reason)));
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        if let Some(reason) = self.watcher_fired(&state) {
            self.meta(MetaEvent::ScenarioEnd {
                reason: reason.clone(),
            })
            .await?;
            return Ok(Some(StopReason::ScenarioEnd(reason)));
        }
        if self.config.max_beats.is_some_and(|m| self.beats >= m) {
            return Ok(Some(StopReason::MaxBeats));
        }
        let awaiting = match self.build_characters().await {
            Ok(a) => a,
            Err(e) => {
                if let Some(reason) = budget_reason(&e) {
                    self.meta(MetaEvent::BudgetPause {
                        scope: "llm".into(),
                        reason: reason.clone(),
                    })
                    .await?;
                    return Ok(Some(StopReason::Budget(reason)));
                }
                return Err(e);
            }
        };
        let off_stage = match self.tick_factions().await {
            Ok(()) => self.direct().await,
            Err(e) => Err(e),
        };
        if let Err(e) = off_stage {
            if let Some(reason) = budget_reason(&e) {
                self.meta(MetaEvent::BudgetPause {
                    scope: "llm".into(),
                    reason: reason.clone(),
                })
                .await?;
                return Ok(Some(StopReason::Budget(reason)));
            }
            return Err(e);
        }
        // Something the referee set to happen comes first if it is due first.
        if let Some(s) = Self::next_scheduled(&state)
            && self.busy.values().min().is_none_or(|t| s <= *t)
            && self.config.until.is_none_or(|u| s <= u)
        {
            self.now = self.now.max(s);
            self.fire_scheduled().await?;
            return Ok(None);
        }
        // So does a condition wearing off.
        if let Some(s) = crate::conditions::next_end(&state)
            && self.busy.values().min().is_some_and(|t| s <= *t)
            && self.config.until.is_none_or(|u| s <= u)
        {
            self.now = self.now.max(s);
            self.end_conditions().await?;
            return Ok(None);
        }
        // So does a summoned person's time running out.
        if let Some(s) = next_fading(&state)
            && self.busy.values().min().is_some_and(|t| s <= *t)
            && self.config.until.is_none_or(|u| s <= u)
        {
            self.now = self.now.max(s);
            self.dismiss_summons().await?;
            return Ok(None);
        }
        // So does something the world itself is set to do.
        if let Some(s) = self.next_schedule_time()
            && self.busy.values().min().is_some_and(|t| s <= *t)
            && self.config.until.is_none_or(|u| s <= u)
        {
            self.now = self.now.max(s);
            self.fire_schedules().await?;
            return Ok(None);
        }
        // So does a change in the sky, if anyone is outdoors to see it.
        if let Some(s) = self.next_sky_change(&state)
            && self.busy.values().min().is_some_and(|t| s <= *t)
            && self.config.until.is_none_or(|u| s <= u)
        {
            self.now = self.now.max(s);
            self.tick_world().await?;
            return Ok(None);
        }
        let Some(t) = self.busy.values().min().copied() else {
            return Ok(Some(if awaiting {
                StopReason::AwaitingChoices
            } else {
                StopReason::NoActors
            }));
        };
        if self.config.until.is_some_and(|u| t > u) {
            return Ok(Some(StopReason::Until));
        }
        self.now = self.now.max(t);
        self.beats += 1;
        let horizon = t + self.config.beat_window;
        let due: Vec<EntityId> = self
            .busy
            .iter()
            .filter(|(_, b)| **b <= horizon)
            .map(|(k, _)| k.clone())
            .collect();

        // Travellers whose journey ends now arrive before deciding anything.
        for who in &due {
            if let Err(e) = self.arrive(who).await {
                if let Some(reason) = budget_reason(&e) {
                    self.meta(MetaEvent::BudgetPause {
                        scope: "llm".into(),
                        reason: reason.clone(),
                    })
                    .await?;
                    return Ok(Some(StopReason::Budget(reason)));
                }
                return Err(e);
            }
        }
        self.tick_world().await?;
        let due = self.sleepers(due).await?;
        if due.is_empty() {
            return Ok(None);
        }
        let (_, state) = self.store.head_state(self.branch).await?;

        // Everyone due decides at once, each from their own perspective.
        let seen_state = &state;
        let turns = join_all(due.iter().map(|who| {
            let mind = self.minds[who].clone();
            let store = self.store.clone();
            let branch = self.branch;
            let now = self.now;
            let last_seen = self.last_seen.get(who).copied().unwrap_or(0);
            let who = who.clone();
            async move {
                let p = store.perspective(branch, who.clone(), None).await?;
                let up_to = p.up_to();
                let been = p.places_been().await?;
                let map = crate::describe::known_map(seen_state, &who, &been);
                let mut scene = crate::describe::surroundings(seen_state, &who);
                let feel = crate::relations::lines(seen_state, &who);
                if !feel.is_empty() {
                    scene.push_str("\n\n");
                    scene.push_str(&feel);
                }
                if !map.is_empty() {
                    scene.push_str("\n\n");
                    scene.push_str(&map);
                }
                let out = mind
                    .take_turn(TurnContext {
                        perspective: &p,
                        now,
                        last_seen,
                        scene,
                    })
                    .await;
                Ok::<_, SimError>((who, up_to, out))
            }
        }))
        .await;

        let mut by_location: BTreeMap<EntityId, Vec<(Submitted, EventId)>> = BTreeMap::new();
        let mut budget_stop = None;
        let mut going_back = None;
        for turn in turns {
            let (who, up_to, out) = turn?;
            self.last_seen.insert(who.clone(), up_to);
            let out = match out {
                Ok(o) => o,
                Err(e) => {
                    if let Some(r) = budget_reason(&e) {
                        budget_stop = Some(r);
                    } else if matches!(e, SimError::Llm(_)) {
                        // The model backend is failing after retries; stop rather
                        // than let the world tick on with nobody deciding.
                        return Err(e);
                    } else {
                        tracing::warn!(character = %who, error = %e, "mind failed; character waits");
                    }
                    self.busy.insert(who, self.now + WorldDuration::minutes(1));
                    continue;
                }
            };
            let loc = state.location_of(&who).cloned();
            let intent_ev = self.write_turn(&who, loc.as_ref(), out.clone()).await?;
            match &out.intent {
                tn_core::Intent::SavePoint { label } => {
                    self.save_point(&who, label, intent_ev).await?;
                    self.busy.insert(who, self.now + WorldDuration::secs(5));
                    continue;
                }
                tn_core::Intent::Return { save } => {
                    going_back = Some((who.clone(), save.clone(), intent_ev));
                    self.busy.insert(who, self.now + WorldDuration::secs(5));
                    continue;
                }
                _ => {}
            }
            match loc {
                Some(l) => by_location.entry(l).or_default().push((
                    Submitted {
                        actor: who,
                        intent: out.intent,
                    },
                    intent_ev,
                )),
                None => {
                    self.busy.insert(who, self.now + WorldDuration::minutes(10));
                }
            }
        }
        if let Some(reason) = budget_stop {
            self.meta(MetaEvent::BudgetPause {
                scope: "llm".into(),
                reason: reason.clone(),
            })
            .await?;
            return Ok(Some(StopReason::Budget(reason)));
        }
        // Going back undoes this beat for everyone else.
        if let Some((who, save, cause)) = going_back
            && self.return_to(&who, &save, cause).await?
        {
            return Ok(None);
        }

        for (loc, group) in by_location {
            if let Err(e) = self.resolve_group(&loc, &group).await {
                if let Some(reason) = budget_reason(&e) {
                    self.meta(MetaEvent::BudgetPause {
                        scope: "llm".into(),
                        reason: reason.clone(),
                    })
                    .await?;
                    return Ok(Some(StopReason::Budget(reason)));
                }
                return Err(e);
            }
        }
        self.prefetch().await?;
        self.beats_since_judged += 1;
        if self.beats_since_judged >= self.config.judge_every.max(1)
            && let Err(e) = self.judge_deeds().await
        {
            if let Some(reason) = budget_reason(&e) {
                self.meta(MetaEvent::BudgetPause {
                    scope: "llm".into(),
                    reason: reason.clone(),
                })
                .await?;
                return Ok(Some(StopReason::Budget(reason)));
            }
            return Err(e);
        }
        Ok(None)
    }

    /// The first time a time-based schedule fires after `after`, if it ever
    /// does.
    fn schedule_next(s: &tn_world::ScheduleDef, after: WorldTime) -> Option<WorldTime> {
        let ms = |secs: i64| WorldTime::EPOCH + WorldDuration::secs(secs);
        if let Some(at) = s.at.as_deref().and_then(tn_world::parse_when) {
            let t = ms(at);
            return (t > after).then_some(t);
        }
        let clock = s.daily.as_deref().and_then(tn_world::parse_clock)?;
        let day = 86_400_000;
        let first = clock * 1000;
        // The first day whose firing is after `after`.
        let k = (after.millis() - first).div_euclid(day) + 1;
        Some(WorldTime(first + k.max(0) * day))
    }

    /// When the next timed schedule fires.
    fn next_schedule_time(&self) -> Option<WorldTime> {
        self.world
            .schedules
            .iter()
            .filter_map(|s| Self::schedule_next(s, self.schedule_checked))
            .min()
    }

    /// Carry out every schedule now due: timed ones whose time has come since
    /// the last look (if their conditions hold), and untimed ones whose
    /// conditions have just come to hold (once each).
    async fn fire_schedules(&mut self) -> Result<(), SimError> {
        if self.world.schedules.is_empty() {
            return Ok(());
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        let checked = self.schedule_checked;
        self.schedule_checked = self.now;
        let due: Vec<tn_world::ScheduleDef> = self
            .world
            .schedules
            .iter()
            .filter(|s| {
                let timed = s.at.is_some() || s.daily.is_some();
                if timed {
                    Self::schedule_next(s, checked).is_some_and(|t| t <= self.now)
                        && conditions_hold(&s.when, &state)
                } else {
                    conditions_hold(&s.when, &state) && !schedule_done(&state, s)
                }
            })
            .cloned()
            .collect();
        for s in due {
            self.fire_schedule(&s).await?;
        }
        Ok(())
    }

    async fn fire_schedule(&mut self, s: &tn_world::ScheduleDef) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let mut ops: Vec<tn_core::StateOp> = s.set.iter().map(|x| x.op()).collect();
        for l in &s.link {
            let exit = EntityId::from(l.exit.as_str());
            let Some(from) = state.get(&exit).and_then(|e| e.container.clone()) else {
                continue;
            };
            let to = match (&l.to, &l.hint) {
                (Some(to), _) => tn_core::ExitTarget::Location {
                    id: to.as_str().into(),
                },
                (None, Some(h)) => tn_core::ExitTarget::Stub { hint: h.clone() },
                _ => continue,
            };
            ops.push(tn_core::StateOp::Link { exit, from, to });
        }
        for m in &s.moves {
            ops.push(tn_core::StateOp::MoveTo {
                entity: m.entity.as_str().into(),
                container: m.to.as_str().into(),
            });
        }
        // An untimed schedule fires once: mark it on what it watches.
        if s.at.is_none()
            && s.daily.is_none()
            && let Some(c) = s.when.first()
            && let Some(e) = state.get(&c.entity.as_str().into())
        {
            let mut done: Vec<serde_json::Value> = e
                .props
                .get(SCHEDULES_DONE)
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            done.push(serde_json::json!(s.id));
            ops.push(tn_core::StateOp::SetProp {
                entity: e.id.clone(),
                key: SCHEDULES_DONE.into(),
                value: serde_json::json!(done),
            });
        }
        tracing::info!(schedule = %s.id, "scheduled change");
        if !ops.is_empty() {
            let mut after = state.clone();
            if let Err((i, e)) = after.apply_all(&ops) {
                tracing::warn!(schedule = %s.id, op = i, %e, "scheduled change does not apply");
                return Ok(());
            }
            self.write(
                EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                    .source(Source::Engine),
                vec![],
            )
            .await?;
        }
        let (_, after) = self.store.head_state(self.branch).await?;
        let mut perceptions = Vec::new();
        let mut at = None;
        for a in &s.announce {
            let place = EntityId::from(a.at.as_str());
            at.get_or_insert_with(|| place.clone());
            for c in crate::describe::characters_at(&after, &place) {
                perceptions.push(PerceptionDraft::full(
                    c.id.clone(),
                    tn_core::Sense::Sight,
                    a.text.trim().to_owned(),
                ));
            }
        }
        for t in &s.tell {
            let who = EntityId::from(t.who.as_str());
            perceptions.push(PerceptionDraft::full(
                who.clone(),
                tn_core::Sense::Proprioception,
                t.text.trim().to_owned(),
            ));
            // A nudge gets their attention.
            if let Some(b) = self.busy.get_mut(&who)
                && *b > self.now + WorldDuration::secs(1)
            {
                *b = self.now + WorldDuration::secs(1);
                self.waiting.remove(&who);
            }
        }
        if perceptions.is_empty() && s.description.trim().is_empty() {
            return Ok(());
        }
        self.wake(&perceptions, &[], &after);
        let mut d = EventDraft::new(
            self.now,
            EventKind::Outcome {
                summary: format!(
                    "Scheduled: {}",
                    if s.description.trim().is_empty() {
                        s.id.as_str()
                    } else {
                        s.description.trim()
                    }
                ),
                public_text: String::new(),
                hidden_truth: None,
                duration: None,
            },
            Visibility::Perceivable,
        )
        .source(Source::Engine);
        if let Some(l) = at {
            d = d.at(l);
        }
        self.write(d, perceptions).await?;
        Ok(())
    }

    /// When the light or the weather next changes over an outdoor place with
    /// someone in it, if ever.
    fn next_sky_change(&self, state: &WorldState) -> Option<WorldTime> {
        let watched = state.entities.values().any(|e| {
            e.kind == EntityKind::Character
                && self.minds.contains_key(&e.id)
                && state
                    .location_of(&e.id)
                    .and_then(|l| state.get(l))
                    .is_some_and(crate::light::is_outdoors)
        });
        if !watched {
            return None;
        }
        let kinds = &self.world.world.weather;
        let now = crate::light::sky_at(self.now, kinds);
        let hour = 3_600_000;
        let mut t = WorldTime((self.now.millis().div_euclid(hour) + 1) * hour);
        for _ in 0..48 {
            if crate::light::sky_at(t, kinds) != now {
                return Some(t);
            }
            t = WorldTime(t.millis() + hour);
        }
        None
    }

    /// Let time act on the world: the sky over outdoor places, and the
    /// bodies of the people in it. Whoever notices a change is told.
    async fn tick_world(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let mut ops = Vec::new();
        let mut told: Vec<PerceptionDraft> = Vec::new();
        let sky = crate::light::sky_at(self.now, &self.world.world.weather);
        if self.sky.as_ref() != Some(&sky) {
            let first = self.sky.is_none();
            for place in state
                .entities
                .values()
                .filter(|e| e.kind == EntityKind::Location && crate::light::is_outdoors(e))
            {
                let mut changed = Vec::new();
                if place.prop_str(crate::light::DAYLIGHT) != Some(sky.0) {
                    ops.push(tn_core::StateOp::SetProp {
                        entity: place.id.clone(),
                        key: crate::light::DAYLIGHT.into(),
                        value: serde_json::json!(sky.0),
                    });
                    if !first {
                        changed.push(match (place.prop_str(crate::light::DAYLIGHT), sky.0) {
                            (Some("night"), "twilight") => "The sky begins to lighten.".to_owned(),
                            (_, "day") => "Full daylight comes.".to_owned(),
                            (_, "twilight") => "The light begins to fail.".to_owned(),
                            _ => "Night falls.".to_owned(),
                        });
                    }
                }
                if let Some(w) = &sky.1
                    && place.prop_str(crate::light::WEATHER) != Some(w.as_str())
                {
                    ops.push(tn_core::StateOp::SetProp {
                        entity: place.id.clone(),
                        key: crate::light::WEATHER.into(),
                        value: serde_json::json!(w),
                    });
                    if !first {
                        changed.push(format!("The weather turns: {w}."));
                    }
                }
                if !changed.is_empty() {
                    let text = changed.join(" ");
                    for c in crate::describe::characters_at(&state, &place.id) {
                        told.push(PerceptionDraft::full(
                            c.id.clone(),
                            tn_core::Sense::Sight,
                            text.clone(),
                        ));
                    }
                }
            }
            self.sky = Some(sky);
        }
        let needs = self.world.world.needs;
        for e in state.entities.values().filter(|e| {
            e.kind == EntityKind::Character
                && !crate::timetravel::is_dead(e)
                && (self.minds.contains_key(&e.id)
                    || crate::body::level(e, crate::body::INJURY) > 0)
        }) {
            let mind = self.minds.contains_key(&e.id);
            let body = crate::body::advance(e, self.now, needs && mind);
            for op in &body {
                if let tn_core::StateOp::SetProp { key, value, .. } = op
                    && mind
                {
                    let was = crate::body::level(e, key);
                    let now = value.as_i64().unwrap_or(0);
                    let text = match (key.as_str(), now > was, now) {
                        (crate::body::HUNGER, true, 1) => "You are getting peckish.",
                        (crate::body::HUNGER, true, 2) => "You are hungry.",
                        (crate::body::HUNGER, true, _) => "You are starving.",
                        (crate::body::FATIGUE, true, 1) => "You are getting tired.",
                        (crate::body::FATIGUE, true, 2) => "You are exhausted.",
                        (crate::body::FATIGUE, true, _) => "You can barely stay on your feet.",
                        (crate::body::INJURY, false, 0) => "Your injuries have healed.",
                        (crate::body::INJURY, false, _) => "Your injuries are healing.",
                        _ => continue,
                    };
                    told.push(PerceptionDraft::full(
                        e.id.clone(),
                        tn_core::Sense::Proprioception,
                        text.to_owned(),
                    ));
                }
            }
            ops.extend(body);
        }
        if ops.is_empty() {
            return Ok(());
        }
        // Sleepers don't notice the sky or a rumbling stomach.
        told.retain(|p| !state.get(&p.observer).is_some_and(crate::body::is_asleep));
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .source(Source::Engine),
            vec![],
        )
        .await?;
        if !told.is_empty() {
            self.wake(&told, &[], &state);
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Outcome {
                        summary: "Time passes".into(),
                        public_text: String::new(),
                        hidden_truth: None,
                        duration: None,
                    },
                    Visibility::Perceivable,
                )
                .source(Source::Engine),
                told,
            )
            .await?;
        }
        Ok(())
    }

    /// Sleepers among those due: one who was disturbed wakes and acts; one
    /// rested wakes and acts; anyone else sleeps on.
    async fn sleepers(&mut self, due: Vec<EntityId>) -> Result<Vec<EntityId>, SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let mut out = Vec::new();
        for who in due {
            let Some(e) = state.get(&who).filter(|e| crate::body::is_asleep(e)) else {
                self.sleep_until.remove(&who);
                out.push(who);
                continue;
            };
            let until = self.sleep_until.get(&who).copied();
            let woken = until.is_some_and(|u| self.now < u);
            let rested = until.is_some() && crate::body::level(e, crate::body::FATIGUE) == 0;
            if !woken && !rested {
                let u = match until {
                    Some(u) if u > self.now => u,
                    _ => self.now + crate::body::sleep_for(e),
                };
                self.sleep_until.insert(who.clone(), u);
                self.waiting.remove(&who);
                self.busy.insert(who, u);
                continue;
            }
            self.sleep_until.remove(&who);
            let text = if woken {
                "You wake with a start."
            } else {
                "You wake, rested."
            };
            let loc = state.location_of(&who).cloned();
            let mut d = EventDraft::new(
                self.now,
                EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                    entity: who.clone(),
                    key: crate::body::ASLEEP.into(),
                    value: serde_json::Value::Null,
                }]),
                Visibility::System,
            )
            .by(who.clone())
            .source(Source::Engine);
            if let Some(l) = &loc {
                d = d.at(l.clone());
            }
            self.write(d, vec![]).await?;
            let name = name_of(&state, &who);
            let mut perceptions = vec![PerceptionDraft::full(
                who.clone(),
                tn_core::Sense::Proprioception,
                text.to_owned(),
            )];
            for b in crate::perceive::bystanders(&state, &who) {
                if crate::visibility::sees(&state, &b, &who) {
                    perceptions.push(PerceptionDraft::full(
                        b,
                        tn_core::Sense::Sight,
                        format!("{name} wakes up."),
                    ));
                }
            }
            let mut d = EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary: format!("{name} wakes"),
                    public_text: format!("{name} wakes up."),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .by(who.clone())
            .source(Source::Engine);
            if let Some(l) = loc {
                d = d.at(l);
            }
            self.write(d, perceptions).await?;
            out.push(who);
        }
        Ok(out)
    }

    /// If `who` is on the way through an exit, bring them to its far end.
    async fn arrive(&mut self, who: &EntityId) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let Some(exit) = state
            .get(who)
            .and_then(|e| e.container.as_ref())
            .and_then(|c| state.get(c))
            .filter(|c| c.kind == EntityKind::Exit)
            .cloned()
        else {
            return Ok(());
        };
        let dest = match exit.target.clone() {
            Some(tn_core::ExitTarget::Location { id }) => id,
            Some(tn_core::ExitTarget::Stub { .. }) => match self.grow(&state, &exit).await? {
                Some(id) => id,
                None => return self.turn_back(who, &exit).await,
            },
            None => return Ok(()),
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let from = exit
            .container
            .as_ref()
            .map(|c| name_of(&state, c))
            .unwrap_or_default();
        let mut ops = vec![tn_core::StateOp::MoveTo {
            entity: who.clone(),
            container: dest.clone(),
        }];
        // They come in where the way opens, if it says.
        if let Some(spot) = crate::positions::arrival_spot(&state, &dest, exit.container.as_ref()) {
            ops.push(crate::positions::put(who, Some(&spot)));
        }
        // Coming out of a hidden way shows it, from this side, to the
        // traveller and to whoever sees them emerge.
        if let Some(origin) = exit.container.as_ref() {
            let mut saw: Vec<EntityId> = crate::describe::characters_at(&state, &dest)
                .into_iter()
                .map(|c| c.id.clone())
                .filter(|c| c != who && crate::visibility::sees(&state, c, who))
                .collect();
            saw.push(who.clone());
            for back in crate::describe::exits_at(&state, &dest) {
                if matches!(&back.target, Some(tn_core::ExitTarget::Location { id }) if id == origin)
                {
                    ops.extend(crate::describe::reveal_exit(back, &saw));
                }
            }
        }
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(ops.clone()),
                Visibility::System,
            )
            .at(dest.clone())
            .by(who.clone()),
            vec![],
        )
        .await?;
        let mut after = state.clone();
        after.apply_all(&ops).map_err(|(_, e)| SimError::Mind {
            character: who.clone(),
            message: e.to_string(),
        })?;
        let perceptions = crate::perceive::arrival(&after, who, &from);
        self.wake(&perceptions, &[who], &after);
        let summary = format!(
            "{} arrives at {} from {from}",
            name_of(&after, who),
            name_of(&after, &dest)
        );
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary,
                    public_text: String::new(),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .at(dest)
            .by(who.clone()),
            perceptions,
        )
        .await?;
        Ok(())
    }

    /// The lore the worldbuilder gets for the place beyond `exit`.
    async fn lore_for(
        &self,
        state: &WorldState,
        exit: &tn_core::Entity,
    ) -> Result<Vec<String>, SimError> {
        let Some(growth) = &self.growth else {
            return Ok(vec![]);
        };
        let facts: Vec<tn_core::LoreFact> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    kind_tag: Some("lore_fact".into()),
                    ..Default::default()
                },
            )
            .await?
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::LoreFact(f) => Some(f),
                _ => None,
            })
            .collect();
        growth
            .builder
            .lore_for(&self.store, state, exit, &facts)
            .await
    }

    /// Start building the place beyond any unexplored exit someone has just set
    /// off along, so it is ready (or nearly) when they arrive, while everyone
    /// else carries on. Builds for exits that have since been explored are
    /// dropped.
    async fn prefetch(&mut self) -> Result<(), SimError> {
        if !self.config.prefetch || self.growth.is_none() {
            return Ok(());
        }
        let (_, state) = self.store.head_state(self.branch).await?;
        let is_stub = |id: &EntityId| {
            state
                .get(id)
                .is_some_and(|e| matches!(e.target, Some(tn_core::ExitTarget::Stub { .. })))
        };
        self.prefetched.retain(|exit, h| {
            let keep = is_stub(exit);
            if !keep {
                h.abort();
            }
            keep
        });
        let setting_off: Vec<tn_core::Entity> = state
            .entities
            .values()
            .filter(|c| c.kind == EntityKind::Character)
            .filter_map(|c| c.container.as_ref())
            .filter(|x| is_stub(x) && !self.prefetched.contains_key(*x))
            .filter_map(|x| state.get(x).cloned())
            .collect();
        for exit in setting_off {
            if self.prefetched.contains_key(&exit.id) {
                continue;
            }
            let lore = self.lore_for(&state, &exit).await?;
            let builder = self.growth.as_ref().expect("checked above").builder.clone();
            let at = state.clone();
            let id = exit.id.clone();
            tracing::info!(exit = %id, "prefetching the place beyond");
            self.prefetched.insert(
                exit.id.clone(),
                tokio::spawn(async move { builder.build(&at, &id, &lore).await }),
            );
        }
        Ok(())
    }

    /// Make the place an unexplored exit leads to. None if it can't be made.
    async fn grow(
        &mut self,
        state: &WorldState,
        exit: &tn_core::Entity,
    ) -> Result<Option<EntityId>, SimError> {
        if self.growth.is_none() {
            return Ok(None);
        }
        // A build started when the traveller set off, if it still fits.
        let mut built = None;
        if let Some(handle) = self.prefetched.remove(&exit.id) {
            match handle.await {
                Ok(Ok(Ok(b))) => {
                    let mut trial = state.clone();
                    if trial.apply_all(&b.ops).is_ok() {
                        built = Some(b);
                    } else {
                        tracing::info!(exit = %exit.id, "prefetched place no longer fits; building again");
                    }
                }
                Ok(Err(e)) => return Err(e.into()),
                Ok(Ok(Err(problem))) => {
                    tracing::warn!(exit = %exit.id, %problem, "could not build the place beyond");
                    return Ok(None);
                }
                Err(e) => tracing::warn!(exit = %exit.id, error = %e, "prefetch task failed"),
            }
        }
        let built = match built {
            Some(b) => b,
            None => {
                let lore = self.lore_for(state, exit).await?;
                let growth = self.growth.as_ref().expect("checked above");
                match growth.builder.build(state, &exit.id, &lore).await? {
                    Ok(b) => b,
                    Err(problem) => {
                        tracing::warn!(exit = %exit.id, %problem, "could not build the place beyond");
                        return Ok(None);
                    }
                }
            }
        };
        let Some(growth) = &self.growth else {
            return Ok(None);
        };
        let call = built.calls.last().copied();
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(built.ops.clone()),
                Visibility::System,
            )
            .at(built.location.clone())
            .source(Source::Worldbuilder { call }),
            vec![],
        )
        .await?;
        let (_, after) = self.store.head_state(self.branch).await?;
        let region = after
            .get(&built.location)
            .and_then(|l| l.prop_str("region"))
            .map(EntityId::from);
        for text in built.facts {
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::LoreFact(tn_core::LoreFact {
                        text,
                        subjects: vec![],
                        location: Some(built.location.clone()),
                        region: region.clone(),
                        tags: vec!["worldbuilder".into()],
                    }),
                    Visibility::Referee,
                )
                .at(built.location.clone())
                .source(Source::Worldbuilder { call }),
                vec![],
            )
            .await?;
        }
        for p in &built.people {
            if let Some(e) = after.get(p) {
                let mind = (growth.mind_for)(e);
                self.minds.insert(p.clone(), mind);
                self.busy
                    .insert(p.clone(), self.now + WorldDuration::secs(5));
            }
        }
        // Ways that now lead here from places that already existed.
        let created: Vec<&EntityId> = built
            .ops
            .iter()
            .filter_map(|op| match op {
                tn_core::StateOp::Create {
                    id,
                    kind: EntityKind::Exit,
                    ..
                } => Some(id),
                _ => None,
            })
            .collect();
        let ways: Vec<(EntityId, Option<String>)> = built
            .ops
            .iter()
            .filter_map(|op| match op {
                tn_core::StateOp::Link { exit, from, .. }
                    if created.contains(&exit) && state.get(from).is_some() =>
                {
                    Some((exit.clone(), None))
                }
                _ => None,
            })
            .collect();
        self.announce(
            &after,
            &ways,
            Source::Worldbuilder { call },
            &Default::default(),
        )
        .await?;
        tracing::info!(place = %built.location, "built a new place");
        self.grown += 1;
        let every = self
            .growth
            .as_ref()
            .and_then(|g| g.cartographer.as_ref())
            .map(|c| c.every);
        if every.is_some_and(|n| self.grown.is_multiple_of(n)) {
            self.survey().await?;
        }
        self.fold_regions().await?;
        Ok(Some(built.location))
    }

    /// Rewrite the summary of any region with enough new facts about it, so the
    /// summaries the worldbuilder reads stay current.
    pub async fn fold_regions(&mut self) -> Result<(), SimError> {
        let Some(growth) = &self.growth else {
            return Ok(());
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let facts: Vec<(u64, tn_core::LoreFact)> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    kind_tag: Some("lore_fact".into()),
                    ..Default::default()
                },
            )
            .await?
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::LoreFact(f) => Some((e.seq, f)),
                _ => None,
            })
            .collect();
        let mut changes = Vec::new();
        for region in state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Region)
        {
            let folded = region
                .props
                .get(crate::worldbuild::FOLDED_SEQ)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let new: Vec<&(u64, tn_core::LoreFact)> = facts
                .iter()
                .filter(|(seq, f)| *seq > folded && f.region.as_ref() == Some(&region.id))
                .collect();
            if new.len() < crate::worldbuild::FOLD_AFTER {
                continue;
            }
            let texts: Vec<String> = new.iter().map(|(_, f)| f.text.clone()).collect();
            let last = new.last().map(|(seq, _)| *seq).unwrap_or(folded);
            if let Some((summary, call)) = growth.builder.fold_region(region, &texts).await? {
                changes.push((region.id.clone(), summary, last, call));
            }
        }
        for (region, summary, last, call) in changes {
            tracing::info!(%region, "folded new facts into the region summary");
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::StateChange(vec![
                        tn_core::StateOp::SetProp {
                            entity: region.clone(),
                            key: "summary".into(),
                            value: serde_json::json!(summary),
                        },
                        tn_core::StateOp::SetProp {
                            entity: region,
                            key: crate::worldbuild::FOLDED_SEQ.into(),
                            value: serde_json::json!(last),
                        },
                    ]),
                    Visibility::System,
                )
                .source(Source::Worldbuilder { call: Some(call) }),
                vec![],
            )
            .await?;
        }
        Ok(())
    }

    /// Run the cartographer: link nearby places with no short way between
    /// them. Returns how many ways were added (each direction counts).
    pub async fn survey(&mut self) -> Result<usize, SimError> {
        let Some(carto) = self.growth.as_ref().and_then(|g| g.cartographer.as_ref()) else {
            return Ok(0);
        };
        let (_, state) = self.store.head_state(self.branch).await?;
        let survey = match carto.survey(&state).await? {
            None => return Ok(0),
            Some(Ok(s)) => s,
            Some(Err(problem)) => {
                tracing::warn!(%problem, "the cartographer's answer didn't fit");
                return Ok(0);
            }
        };
        let call = survey.calls.last().copied();
        let source = Source::Worldbuilder { call };
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(survey.ops.clone()),
                Visibility::System,
            )
            .source(source.clone()),
            vec![],
        )
        .await?;
        let (_, after) = self.store.head_state(self.branch).await?;
        for (place, text) in &survey.facts {
            let region = after
                .get(place)
                .and_then(|l| l.prop_str("region"))
                .map(EntityId::from);
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::LoreFact(tn_core::LoreFact {
                        text: text.clone(),
                        subjects: vec![],
                        location: Some(place.clone()),
                        region,
                        tags: vec!["cartographer".into()],
                    }),
                    Visibility::Referee,
                )
                .at(place.clone())
                .source(source.clone()),
                vec![],
            )
            .await?;
        }
        let ways: Vec<(EntityId, Option<String>)> = survey
            .ways
            .iter()
            .map(|w| (w.exit.clone(), w.notice.clone()))
            .collect();
        self.announce(&after, &ways, source, &Default::default())
            .await?;
        tracing::info!(ways = ways.len(), "the cartographer linked places");
        Ok(ways.len())
    }

    /// Tell people standing where a new way appeared that they notice it.
    async fn announce(
        &mut self,
        state: &WorldState,
        ways: &[(EntityId, Option<String>)],
        source: Source,
        except: &std::collections::BTreeSet<EntityId>,
    ) -> Result<(), SimError> {
        for (exit, notice) in ways {
            let Some(e) = state.get(exit) else {
                continue;
            };
            let Some(place) = e.container.clone() else {
                continue;
            };
            let label = crate::describe::exit_label(state, e);
            let text = match notice {
                Some(n) => format!("{} ({label})", n.trim()),
                None => format!("You notice a way you hadn't noticed before: {label}."),
            };
            let perceptions: Vec<PerceptionDraft> = state
                .contents(&place)
                .filter(|c| c.kind == EntityKind::Character)
                // A hidden way goes unnoticed until it is found.
                .filter(|c| crate::describe::exit_seen(e, &c.id) && !except.contains(&c.id))
                .map(|c| PerceptionDraft::full(c.id.clone(), tn_core::Sense::Sight, text.clone()))
                .collect();
            if perceptions.is_empty() {
                continue;
            }
            self.wake(&perceptions, &[], state);
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Outcome {
                        summary: format!(
                            "A new way appears at {}: {label}",
                            name_of(state, &place)
                        ),
                        public_text: String::new(),
                        hidden_truth: None,
                        duration: None,
                    },
                    Visibility::Perceivable,
                )
                .at(place)
                .source(source.clone()),
                perceptions,
            )
            .await?;
        }
        Ok(())
    }

    /// The way couldn't be made: the traveller ends up back where they started.
    async fn turn_back(&mut self, who: &EntityId, exit: &tn_core::Entity) -> Result<(), SimError> {
        let Some(origin) = exit.container.clone() else {
            return Ok(());
        };
        self.write(
            EventDraft::new(
                self.now,
                EventKind::StateChange(vec![tn_core::StateOp::MoveTo {
                    entity: who.clone(),
                    container: origin.clone(),
                }]),
                Visibility::System,
            )
            .at(origin.clone())
            .by(who.clone()),
            vec![],
        )
        .await?;
        self.write(
            EventDraft::new(
                self.now,
                EventKind::Outcome {
                    summary: format!(
                        "{} turns back from {}",
                        self.store
                            .head_state(self.branch)
                            .await
                            .map(|(_, s)| name_of(&s, who))
                            .unwrap_or_else(|_| who.to_string()),
                        exit.name
                    ),
                    public_text: String::new(),
                    hidden_truth: None,
                    duration: None,
                },
                Visibility::Perceivable,
            )
            .at(origin)
            .by(who.clone()),
            vec![PerceptionDraft::full(
                who.clone(),
                tn_core::Sense::Sight,
                format!(
                    "{} peters out before it leads anywhere, and you turn back.",
                    exit.name
                ),
            )],
        )
        .await?;
        Ok(())
    }

    async fn write_turn(
        &self,
        who: &EntityId,
        loc: Option<&EntityId>,
        out: TurnOutput,
    ) -> Result<EventId, SimError> {
        let draft = |kind: EventKind, call| {
            let mut d = EventDraft::new(self.now, kind, Visibility::private(who.clone()))
                .by(who.clone())
                .source(Source::Mind {
                    actor: who.clone(),
                    call,
                });
            if let Some(l) = loc {
                d = d.at(l.clone());
            }
            d
        };
        for (kind, call) in out.records {
            // A change of heart is kept on the character, for them and the
            // referee.
            let regard = match &kind {
                EventKind::Note { title, body } if title == crate::relations::REGARD => {
                    serde_json::from_str::<serde_json::Value>(body).ok()
                }
                _ => None,
            };
            self.write(draft(kind, call), vec![]).await?;
            if let Some(r) = regard {
                let (_, state) = self.store.head_state(self.branch).await?;
                match crate::relations::regard(
                    &state,
                    who,
                    r["who"].as_str().unwrap_or(""),
                    r["score"].as_i64().unwrap_or(0),
                    r["why"].as_str().unwrap_or(""),
                ) {
                    Ok(op) => {
                        self.write(draft(EventKind::StateChange(vec![op]), call), vec![])
                            .await?;
                    }
                    Err(e) => tracing::info!(character = %who, error = %e, "regard ignored"),
                }
            }
        }
        Ok(self
            .write(draft(EventKind::Intent(out.intent), out.call), vec![])
            .await?
            .id)
    }

    async fn resolve_group(
        &mut self,
        loc: &EntityId,
        group: &[(Submitted, EventId)],
    ) -> Result<(), SimError> {
        let (head, state) = self.store.head_state(self.branch).await?;
        // Only those still here are resolved together; anyone who moved has already
        // been resolved elsewhere this beat.
        let intents: Vec<Submitted> = group
            .iter()
            .map(|(s, _)| s.clone())
            .filter(|s| state.location_of(&s.actor) == Some(loc))
            .collect();
        let cause: BTreeMap<EntityId, EventId> =
            group.iter().map(|(s, id)| (s.actor.clone(), *id)).collect();
        let recent: Vec<String> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    after_seq: Some(head.saturating_sub(60)),
                    location: Some(loc.clone()),
                    ..Default::default()
                },
            )
            .await?
            .iter()
            .filter_map(|e| recent_line(&e.kind, &state))
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        let lore: Vec<String> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    location: Some(loc.clone()),
                    kind_tag: Some("lore_fact".into()),
                    ..Default::default()
                },
            )
            .await?
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::LoreFact(f) => Some(f.text),
                _ => None,
            })
            .collect();
        let lore = &lore[lore.len().saturating_sub(30)..];
        let precedents: Vec<String> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    kind_tag: Some("ruling".into()),
                    ..Default::default()
                },
            )
            .await?
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Ruling {
                    question, answer, ..
                } => Some(format!("Q: {question} A: {answer}")),
                _ => None,
            })
            .collect();

        let res = self
            .resolver
            .resolve(&state, loc, self.now, &intents, &recent, lore, &precedents)
            .await?;
        // Busy times first, so a perception below can still interrupt someone who
        // chose to wait this beat.
        for (s, _) in group {
            let d = res
                .durations
                .get(&s.actor)
                .copied()
                .unwrap_or(WorldDuration::minutes(1));
            match s.intent {
                tn_core::Intent::Wait { until, .. } => {
                    self.waiting.insert(s.actor.clone(), until);
                }
                _ => {
                    self.waiting.remove(&s.actor);
                }
            }
            self.busy
                .insert(s.actor.clone(), self.now + d.max(WorldDuration::secs(1)));
        }
        let acting: Vec<&EntityId> = intents
            .iter()
            .filter(|s| !matches!(s.intent, tn_core::Intent::Wait { .. }))
            .map(|s| &s.actor)
            .collect();
        for (roll, reason, call) in res.rolls {
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::DiceRoll {
                        expr: roll.detail,
                        result: roll.total,
                        reason,
                    },
                    Visibility::Referee,
                )
                .at(loc.clone())
                .source(Source::Resolver { call }),
                vec![],
            )
            .await?;
        }
        // New ways the referee opened elsewhere (the far side of a smashed
        // wall), to tell whoever is there and didn't already perceive it.
        let mut far_ways: Vec<(EntityId, Option<String>, Option<tn_core::LlmCallId>)> = Vec::new();
        let mut told: std::collections::BTreeSet<EntityId> = Default::default();
        for effect in res.effects {
            for op in &effect.ops {
                if let tn_core::StateOp::Link { exit, from, .. } = op
                    && from != loc
                    && effect.ops.iter().any(|o| {
                        matches!(o, tn_core::StateOp::Create { id, kind: EntityKind::Exit, .. } if id == exit)
                    })
                {
                    far_ways.push((
                        exit.clone(),
                        Some("A new way has opened here".into()),
                        effect.call,
                    ));
                }
            }
            told.extend(effect.perceptions.iter().map(|p| p.observer.clone()));
            let caused = cause.get(&effect.actor).copied();
            let mut effect = effect;
            if !effect.ops.is_empty() {
                let mut d = EventDraft::new(
                    self.now,
                    EventKind::StateChange(effect.ops.clone()),
                    Visibility::System,
                )
                .at(loc.clone())
                .by(effect.actor.clone())
                .source(Source::Resolver { call: effect.call });
                if let Some(c) = caused {
                    d = d.caused_by(c);
                }
                match self.write(d, vec![]).await {
                    Ok(_) => {}
                    Err(StoreError::InvalidState { error, .. }) => {
                        tracing::warn!(actor = %effect.actor, %error, "ruled state change no longer applies");
                        effect = failure(
                            &effect.actor,
                            "You try, but it doesn't work out.",
                            format!("ruling no longer applies: {error}"),
                        );
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let source = match effect.call {
                Some(call) => Source::Resolver { call: Some(call) },
                None => Source::Engine,
            };
            let mut d = EventDraft::new(self.now, effect.kind.clone(), effect.visibility)
                .at(loc.clone())
                .by(effect.actor.clone())
                .source(source);
            if let Some(c) = caused {
                d = d.caused_by(c);
            }
            // Kept for the judge, if any watcher might care.
            let line = match &effect.kind {
                EventKind::Outcome { summary, .. } => Some(summary.clone()),
                EventKind::Speech { text, .. } => Some(format!(
                    "{} says: \"{text}\"",
                    name_of(&state, &effect.actor)
                )),
                _ => None,
            };
            if let Some(line) = line
                && self.judge.is_some()
                && self.world.watchers.iter().any(|w| w.judge.is_some())
            {
                self.deeds.push(crate::watchers::Deed {
                    actor: effect.actor.clone(),
                    location: Some(loc.clone()),
                    line: format!("[{}] at {}: {line}", self.now, name_of(&state, loc)),
                });
            }
            self.wake(&effect.perceptions, &acting, &state);
            self.write(d, effect.perceptions).await?;
        }
        if !far_ways.is_empty() {
            let (_, after) = self.store.head_state(self.branch).await?;
            for (exit, notice, call) in far_ways {
                self.announce(&after, &[(exit, notice)], Source::Resolver { call }, &told)
                    .await?;
            }
        }
        if let Some((why, call)) = res.reviewed {
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Meta(MetaEvent::Comment {
                        text: format!("Ruling escalated for review: {why}"),
                    }),
                    Visibility::Referee,
                )
                .at(loc.clone())
                .source(Source::Resolver { call }),
                vec![],
            )
            .await?;
        }
        for (question, answer, sources, call) in res.rulings {
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::Ruling {
                        question,
                        answer,
                        sources,
                    },
                    Visibility::Referee,
                )
                .at(loc.clone())
                .source(Source::Resolver { call }),
                vec![],
            )
            .await?;
        }
        for (fact, call) in res.facts {
            self.write(
                EventDraft::new(self.now, EventKind::LoreFact(fact), Visibility::Referee)
                    .at(loc.clone())
                    .source(Source::Resolver { call }),
                vec![],
            )
            .await?;
        }
        for (place, after, text, changes, call) in res.later {
            let (_, state) = self.store.head_state(self.branch).await?;
            let Some(p) = state.get(&place) else { continue };
            let mut list = scheduled(p);
            list.push(Scheduled {
                at: self.now + after,
                text,
                changes,
            });
            list.sort_by_key(|s| s.at);
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                        entity: place.clone(),
                        key: SCHEDULED.into(),
                        value: serde_json::json!(list),
                    }]),
                    Visibility::Referee,
                )
                .at(place)
                .source(Source::Resolver { call }),
                vec![],
            )
            .await?;
        }
        for (who, n, change, _call) in res.redescribe {
            self.redescribe(&who, n, &change).await?;
        }
        for s in res.summons {
            self.summon(s).await?;
        }
        Ok(())
    }

    /// Bring someone a ruling summoned into the world, with a mind of their
    /// own.
    async fn summon(&mut self, s: crate::resolver::Summoned) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let name_of = |id: &EntityId| crate::describe::name_of(&state, id);
        let mut sheet = s.sheet.clone();
        let mut add = |line: String| {
            if !sheet.is_empty() {
                sheet.push_str("\n\n");
            }
            sheet.push_str(&line);
        };
        add(format!("You were summoned by {}.", name_of(&s.by)));
        if let Some(m) = &s.serves {
            add(format!(
                "You serve {} [{m}]: you obey their commands as best you can.",
                name_of(m)
            ));
        }
        if let Some(d) = s.lasts {
            add(format!(
                "You will fade away in about {} minutes.",
                (d.0 / 60_000).max(1)
            ));
        }
        if let Some(b) = &s.bound_to {
            add(format!("You cannot exist outside {}.", name_of(b)));
        }
        let mut extra = tn_core::Props::new();
        extra.insert(
            crate::resolver::SUMMONED_BY.into(),
            serde_json::json!(s.by.as_str()),
        );
        if let Some(m) = &s.serves {
            extra.insert(SERVES.into(), serde_json::json!(m.as_str()));
        }
        if let Some(d) = s.lasts {
            extra.insert(
                SUMMONED_UNTIL.into(),
                serde_json::json!((self.now + d).millis()),
            );
        }
        if let Some(b) = &s.bound_to {
            extra.insert(BOUND_TO.into(), serde_json::json!(b.as_str()));
        }
        if self.growth.is_none() {
            tracing::warn!(name = %s.name, "summoned without a mind: no worldbuilder setup");
        }
        let id = self
            .add_person(
                &s.name,
                &s.description,
                &sheet,
                &s.goals,
                &s.location,
                extra,
                &format!("{} is summoned by {}", s.name, name_of(&s.by)),
                Source::Resolver { call: s.call },
                false,
            )
            .await?;
        // They know who called them, and the summoner knows them.
        let (_, after) = self.store.head_state(self.branch).await?;
        let mut pairs = vec![(s.by.clone(), id.clone()), (id.clone(), s.by.clone())];
        if let Some(m) = &s.serves {
            pairs.push((id.clone(), m.clone()));
        }
        let ops = crate::recognize::introduce_all(&after, &pairs);
        if !ops.is_empty() {
            self.write(
                EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System),
                vec![],
            )
            .await?;
        }
        Ok(())
    }

    /// Lift conditions whose time is up or whose end has come, and tell those
    /// they lifted from.
    async fn end_conditions(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        for (who, op, texts) in crate::conditions::expired(&state, self.now) {
            let perceptions: Vec<PerceptionDraft> = texts
                .into_iter()
                .map(|t| PerceptionDraft::full(who.clone(), tn_core::Sense::Proprioception, t))
                .collect();
            let mut draft = EventDraft::new(
                self.now,
                EventKind::StateChange(vec![op]),
                Visibility::System,
            );
            if let Some(l) = state.location_of(&who) {
                draft = draft.at(l.clone());
            }
            self.write(draft, perceptions.clone()).await?;
            let (_, after) = self.store.head_state(self.branch).await?;
            self.wake(&perceptions, &[], &after);
        }
        Ok(())
    }

    /// Summoned people whose time is up, or who have left the place they are
    /// bound to, fade away; what they carried falls where they stood.
    async fn dismiss_summons(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        let now = self.now.millis();
        let gone: Vec<EntityId> = state
            .entities
            .values()
            .filter(|e| {
                e.kind == EntityKind::Character
                    && e.props.contains_key(crate::resolver::SUMMONED_BY)
            })
            .filter(|e| {
                let expired = e
                    .props
                    .get(SUMMONED_UNTIL)
                    .and_then(serde_json::Value::as_i64)
                    .is_some_and(|t| t <= now);
                let strayed = e
                    .prop_str(BOUND_TO)
                    .is_some_and(|b| state.location_of(&e.id).map(|l| l.as_str()) != Some(b));
                expired || strayed
            })
            .map(|e| e.id.clone())
            .collect();
        for who in gone {
            let (_, state) = self.store.head_state(self.branch).await?;
            let Some(e) = state.get(&who) else { continue };
            let perceptions: Vec<PerceptionDraft> = crate::perceive::bystanders(&state, &who)
                .into_iter()
                .filter(|o| crate::visibility::sees(&state, o, &who))
                .map(|o| {
                    let shown = if crate::recognize::knows(&state, &o, &who) {
                        e.name.clone()
                    } else {
                        crate::recognize::looks(&state, e)
                    };
                    PerceptionDraft::full(
                        o,
                        tn_core::Sense::Sight,
                        format!("{} fades away.", crate::recognize::capitalize(&shown)),
                    )
                })
                .collect();
            let loc = state.location_of(&who).cloned();
            let mut draft = EventDraft::new(
                self.now,
                EventKind::StateChange(vec![tn_core::StateOp::Destroy {
                    entity: who.clone(),
                }]),
                Visibility::Perceivable,
            );
            if let Some(l) = loc {
                draft = draft.at(l);
            }
            self.write(draft, perceptions).await?;
            tracing::info!(character = %who, "summon faded");
            self.busy.remove(&who);
            self.waiting.remove(&who);
            self.minds.remove(&who);
        }
        Ok(())
    }

    /// Have the worldbuilder rewrite the description of a place, thing or
    /// person the referee ruled has changed, from its old description and the
    /// last `n` events where it is. The old text stays in the history.
    async fn redescribe(&mut self, who: &EntityId, n: usize, change: &str) -> Result<(), SimError> {
        let Some(growth) = &self.growth else {
            tracing::warn!(entity = %who, "no worldbuilder to redescribe with");
            return Ok(());
        };
        let builder = growth.builder.clone();
        let (head, state) = self.store.head_state(self.branch).await?;
        let Some(place) = state.location_of(who).cloned() else {
            return Ok(());
        };
        let recent: Vec<String> = self
            .store
            .events(
                self.branch,
                &EventQuery {
                    after_seq: Some(head.saturating_sub(40 + 4 * n as u64)),
                    location: Some(place.clone()),
                    ..Default::default()
                },
            )
            .await?
            .iter()
            .filter_map(|e| recent_line(&e.kind, &state))
            .rev()
            .take(n)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let revised = match builder.revise(&state, who, change, &recent).await? {
            Ok(r) => r,
            Err(problem) => {
                tracing::warn!(entity = %who, %problem, "could not redescribe");
                return Ok(());
            }
        };
        let mut ops = vec![tn_core::StateOp::SetProp {
            entity: who.clone(),
            key: "description".into(),
            value: serde_json::json!(revised.description),
        }];
        if let Some(l) = revised.looks {
            ops.push(tn_core::StateOp::SetProp {
                entity: who.clone(),
                key: "looks".into(),
                value: serde_json::json!(l),
            });
        }
        if let Some(n) = revised.name {
            ops.push(tn_core::StateOp::Rename {
                entity: who.clone(),
                name: n,
            });
        }
        if let Some(spots) = revised.spots {
            // Whoever stood at a spot that's gone is now just somewhere here.
            for e in state.contents(who) {
                if let Some(s) = crate::positions::spot_of(e)
                    && !spots.iter().any(|x| crate::positions::same_spot(x, s))
                {
                    ops.push(crate::positions::put(&e.id, None));
                }
            }
            ops.push(tn_core::StateOp::SetProp {
                entity: who.clone(),
                key: crate::positions::SPOTS.into(),
                value: serde_json::json!(spots),
            });
        }
        self.write(
            EventDraft::new(self.now, EventKind::StateChange(ops), Visibility::System)
                .at(place)
                .source(Source::Worldbuilder { call: revised.call }),
            vec![],
        )
        .await?;
        tracing::info!(entity = %who, "redescribed");
        Ok(())
    }

    /// When the next thing the referee set to happen later is due.
    fn next_scheduled(state: &WorldState) -> Option<WorldTime> {
        state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Location)
            .flat_map(scheduled)
            .map(|s| s.at)
            .min()
    }

    /// Make happen everything set for now or earlier: told to whoever is
    /// there, waking them.
    async fn fire_scheduled(&mut self) -> Result<(), SimError> {
        let (_, state) = self.store.head_state(self.branch).await?;
        for place in state
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Location)
        {
            let (due, rest): (Vec<Scheduled>, Vec<Scheduled>) =
                scheduled(place).into_iter().partition(|s| s.at <= self.now);
            if due.is_empty() {
                continue;
            }
            self.write(
                EventDraft::new(
                    self.now,
                    EventKind::StateChange(vec![tn_core::StateOp::SetProp {
                        entity: place.id.clone(),
                        key: SCHEDULED.into(),
                        value: if rest.is_empty() {
                            serde_json::Value::Null
                        } else {
                            serde_json::json!(rest)
                        },
                    }]),
                    Visibility::System,
                )
                .at(place.id.clone())
                .source(Source::Resolver { call: None }),
                vec![],
            )
            .await?;
            for s in due {
                if !s.changes.is_empty() {
                    let (_, now_state) = self.store.head_state(self.branch).await?;
                    let mut trial = now_state.clone();
                    match trial.apply_all(&s.changes) {
                        Ok(()) => {
                            self.write(
                                EventDraft::new(
                                    self.now,
                                    EventKind::StateChange(s.changes.clone()),
                                    Visibility::System,
                                )
                                .at(place.id.clone())
                                .source(Source::Resolver { call: None }),
                                vec![],
                            )
                            .await?;
                        }
                        Err((i, e)) => {
                            tracing::warn!(op = i, %e, "a later change no longer applies")
                        }
                    }
                }
                let perceptions: Vec<PerceptionDraft> = state
                    .contents(&place.id)
                    .filter(|e| e.kind == EntityKind::Character)
                    .map(|c| {
                        PerceptionDraft::full(c.id.clone(), tn_core::Sense::Sight, s.text.clone())
                    })
                    .collect();
                self.wake(&perceptions, &[], &state);
                self.write(
                    EventDraft::new(
                        self.now,
                        EventKind::Outcome {
                            summary: s.text.clone(),
                            public_text: s.text.clone(),
                            hidden_truth: None,
                            duration: None,
                        },
                        Visibility::Perceivable,
                    )
                    .at(place.id.clone())
                    .source(Source::Resolver { call: None }),
                    perceptions,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Interrupt busy characters who perceive something that demands attention.
    fn wake(&mut self, perceptions: &[PerceptionDraft], acting: &[&EntityId], state: &WorldState) {
        for p in perceptions {
            if acting.contains(&&p.observer) {
                continue;
            }
            let travelling = state
                .get(&p.observer)
                .and_then(|e| e.container.as_ref())
                .and_then(|c| state.get(c))
                .is_some_and(|c| c.kind == EntityKind::Exit);
            if travelling {
                continue;
            }
            let Some(busy) = self.busy.get(&p.observer).copied() else {
                continue;
            };
            if busy <= self.now + self.config.beat_window {
                continue;
            }
            let first = state
                .get(&p.observer)
                .filter(|e| e.kind == EntityKind::Character)
                .and_then(|e| e.name.split_whitespace().next())
                .unwrap_or("");
            let text = &p.text;
            let disturbed = (!first.is_empty() && text.contains(first))
                || p.channel == tn_core::Sense::Message
                || text.contains(" to you")
                || text.contains("shout");
            let noticed = p.channel != tn_core::Sense::Proprioception
                && self.waiting.get(&p.observer) == Some(&tn_core::WaitUntil::Anything);
            if disturbed || noticed {
                tracing::debug!(character = %p.observer, "interrupted");
                self.busy
                    .insert(p.observer.clone(), self.now + WorldDuration::secs(1));
            }
        }
    }
}
