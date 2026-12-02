# Torment Nexus: System Design

Status: draft for discussion. Design only; nothing here is implemented yet.
Companion docs: [roadmap.md](roadmap.md) (phases and the first milestone).

## 1. What we are building

A recreational storytelling engine. Many LLM-driven characters live in a shared,
MUD-like world of locations joined by exits. The world grows as characters
explore it. Every speech, action, ruling and invented fact is recorded. A reader
browses the result as prose written from any one character's point of view, can
jump between characters, can look behind the curtain at any agent's reasoning,
and can fork the timeline to see what would have happened otherwise.

The design rests on six ideas. Everything else in this document elaborates one
of them.

1. **One append-only event log is the source of truth.** We call it the
   *akashic record*. World state, character memory, prose, watchers, branches
   and the browsing UI are all derived from it.
2. **Characters intend; the world decides.** An agent's tools never change the
   world directly. They submit an *intent*. A *resolver* checks it against the
   character sheet, the scene and the rules, and writes the actual outcome.
3. **Perception is materialized, and prompts are built only from perception.**
   When an event happens, the engine records who perceived it and how. A
   character's prompt is assembled only from its own perceptions and private
   records, so it cannot see another agent's thoughts, goals or lies.
4. **Time is a shared world clock.** Every action takes simulated time. The
   scheduler always advances to the next moment someone needs to act.
5. **Minds and worlds are separate.** A character's agent loop (the mind) talks
   to the world only by sending intents and receiving perceptions. That
   boundary is what makes model backends swappable, lets a human take over a
   character, and later lets characters visit other servers.
6. **Every LLM call goes through one metered gateway.** Hard compute caps are
   enforced in one place, and every call is logged so it can be browsed.

### Goals

- Interesting emergent stories from agents with their own goals.
- Strict information hiding between agents.
- Browsable by character, location, time and branch, down to the raw LLM call.
- Mixed fidelity: important characters get their own loop, background ones are
  cheap.
- Mixed models: each character or role can use a different backend.
- Pluggable rules: narrative-only by default, dice and magic systems as add-ons.
- Bounded cost: nothing can spend past a configured cap.

### Non-goals for now

- Multi-user hosting and accounts. It is a single-owner app at first, readable
  by anyone you let in, with a password for anything that changes the world
  (§16.1).
- Real-time pacing tied to the wall clock. The simulation runs as fast as the
  budget allows; the UI streams what happens.
- Model training. The log is designed to be exportable as training data later,
  and that is all.

## 2. Glossary

| Term | Meaning |
| --- | --- |
| **World** | A setting: its rules documents, its location graph, its entities. |
| **Branch** | One timeline of a world. Branches fork from a point in a parent branch. |
| **Event** | One immutable record in the akashic record. |
| **Entity** | Anything with state: a character, item, location, exit, faction, channel. |
| **Location** | A place. Events at a location are perceived by entities present. |
| **Exit** | A directed link from one location to another (or to an unexplored stub). |
| **Player character (PC)** | A character with its own agent loop, memory and notes. "Player" here never means a human. |
| **NPC** | A character voiced by its location's shared agent loop. |
| **Mind** | Whatever produces a character's intents: an LLM agent loop, a location agent, or a human. |
| **Intent** | What a mind wants its character to do. Not yet true. |
| **Resolver** | The referee that turns intents into outcomes. |
| **Perception** | A record that a given observer perceived a given event, with the text they perceived. |
| **Perspective** | Everything one character can know: its perceptions plus its private events. |
| **Render** | Prose generated from a perspective over a span of events. |
| **Watcher** | A standing query over events that fires effects (XP, quest progress, alerts). |
| **Gateway** | The single path for every LLM call. Enforces budgets and logs calls. |

## 3. Architecture overview

```mermaid
flowchart LR
    subgraph Minds
        PC1[Player agent loop]
        PC2[Player agent loop]
        LOC[Location agent<br/>voices NPCs]
        HUM[Human via UI]
    end

    subgraph Engine
        SCHED[Scheduler<br/>world clock]
        RES[Resolver]
        PERC[Perception]
        WATCH[Watchers]
        WB[Worldbuilder]
        FAC[Factions / Director]
    end

    LOG[(Akashic record<br/>events + perceptions)]
    STATE[(Derived state<br/>entities, snapshots)]
    GW[LLM gateway<br/>budgets, logging]
    NARR[Narrator]
    UI[Web UI]

    SCHED -- "your turn + perspective" --> PC1 & PC2 & LOC & HUM
    PC1 & PC2 & LOC & HUM -- intents --> RES
    RES -- outcome events --> LOG
    LOG --> PERC --> LOG
    LOG --> STATE
    LOG --> WATCH --> LOG
    RES -. unexplored exit .-> WB --> LOG
    FAC --> LOG
    LOG --> NARR --> UI
    LOG --> UI

    PC1 & PC2 & LOC & RES & WB & NARR & FAC & WATCH -. every LLM call .-> GW
```

A single Rust binary (`tn`) runs the engine and serves the web UI. Storage is
SQLite. The engine is a discrete-event simulation: the scheduler pops the next
due actor, asks its mind for an intent, the resolver writes outcomes, perception
fans them out, watchers react, and the clock advances.

## 4. The akashic record

### 4.1 Events

Every fact the system knows is an event. Events are never edited or deleted.
Changing history means making a branch (section 4.4).

```rust
pub struct Event {
    pub id: EventId,              // ULID, globally unique
    pub branch: BranchId,
    pub seq: u64,                 // order within the branch, gapless
    pub world_time: WorldTime,    // simulated ms since world epoch
    pub location: Option<EntityId>,
    pub actor: Option<EntityId>,
    pub kind: EventKind,
    pub visibility: Visibility,
    pub caused_by: Option<EventId>, // the intent or event this answers
    pub source: Source,           // which mind/engine part wrote it, and its LLM call id
}

pub enum EventKind {
    // Mind output
    Intent(Intent),               // what a character tried to do
    Thought { text: String },     // reasoning the agent emitted
    Note { title: String, body: String },
    Message { channel: EntityId, text: String },

    // World output
    Outcome { summary: String, public_text: String, hidden_truth: Option<String> },
    Speech { speaker: EntityId, text: String, volume: Volume, to: Option<EntityId> },
    StateChange(Vec<StateOp>),    // the only way entity state changes
    DiceRoll { expr: String, result: i64, reason: String },
    Ruling { question: String, answer: String, sources: Vec<String> }, // precedent
    LoreFact(LoreFact),           // canon established during play or worldgen

    // Out-of-world
    Meta(MetaEvent),              // branch created, human edit, whisper, budget pause...
}

pub enum Visibility {
    Perceivable,                  // perceived by whoever perception says (section 6)
    Private(EntityId),            // only the author: thoughts, notes, memory
    Targeted(Vec<EntityId>),      // direct messages, telepathy
    Referee,                      // resolver and the human reader only: hidden truths, secret rolls
    System,                       // engine bookkeeping
}
```

Nothing in this enum is "hidden from the reader". The human can always see
everything; visibility only controls what goes into *agent* prompts.

### 4.2 State is derived

Entity state (where things are, who holds what, sheets, exits) changes only via
`StateChange` events carrying typed operations:

```rust
pub enum StateOp {
    Create { id: EntityId, kind: EntityKind, props: Props },
    MoveTo { entity: EntityId, container: EntityId }, // into a location, inventory, chest
    SetProp { entity: EntityId, key: String, value: Value },
    Equip { character: EntityId, item: EntityId, slot: String },
    Unequip { character: EntityId, item: EntityId },
    Link { exit: EntityId, from: EntityId, to: ExitTarget },
    Destroy { entity: EntityId },
}
```

Current state is a fold over the events. To keep reads fast we store periodic
snapshots per branch (`snapshots(branch, seq, blob)`) and replay from the
nearest one. This is plain event sourcing, and it is what makes branching cheap.

### 4.3 Everything a mind knows is also in the log

Agent memory, notes, summaries and reflections are events (`Private`
visibility). No mind keeps state outside the log. That rule means a fork at any
point automatically gives every character exactly the memories it had at that
point, with no separate memory store to roll back.

### 4.4 Branches, retcons and time travel

```rust
pub struct Branch {
    pub id: BranchId,
    pub world: WorldId,
    pub parent: Option<BranchId>,
    pub fork_seq: u64,      // parent events with seq <= fork_seq are inherited
    pub created_by: Source, // human edit, director, in-world power...
    pub label: String,
}
```

Reading a branch means reading its ancestors' events up to each fork point,
then its own. Branches share storage for everything before the fork.

Ways to branch:

- **Rewind and resume.** Fork at event N and let the simulation run again.
  LLM calls are not replayed, so the new branch diverges naturally.
- **Edit.** Fork at N-1, append an edited copy of event N (a different speech,
  outcome or roll), then resume. A `Meta` event records what changed and who
  changed it. This is how the human or a story-planning agent retcons.
- **Inject.** Fork at N and append something new: an event in a room, a whisper,
  a new character.
- **In-world time travel.** A character with that power submits an intent such
  as "return to the morning of the fire". The resolver decides whether it is
  allowed. If so, the engine forks at the target time and writes a `Private`
  "memories of the abandoned timeline" event for that character at the fork
  point. The old branch stays as it was; the reader sees both.

  The first version gives this power to one character at a time, and the
  story follows that traveller. When they leave a timeline, its branch
  **pauses** at the fork rather than running on without them. A paused branch
  is still readable and can be resumed by hand.

Because derived things (state, prose renders, embeddings) are keyed by branch
and seq, a fork only invalidates what comes after the fork point.

### 4.5 LLM call records

Every LLM call is stored: role, mind, model, full request, full response,
tokens, cost, latency, and the events it produced. Each event's `source` points
at its call. This powers "show me the thinking behind this sentence" in the UI.

### 4.6 Storage

SQLite in WAL mode through `sqlx`. A single owner on one machine will not
outgrow it for a long time, and the file is easy to copy or back up. Core tables:

```
worlds, branches, events, perceptions, snapshots, entities_current (cache),
llm_calls, renders, lore_facts, embeddings, watchers, budgets, readers
```

Postgres can come later behind the same store trait if hosting ever matters.

## 5. Time: a shared world clock

### 5.1 The two options in plain terms

**Lockstep rounds** work like a board game. Everyone in a location takes one
turn, the round resolves, then everyone takes another. It is simple and fair,
but every action is the same size: "say hello" and "walk to the next town" both
cost one round. Everyone also waits for the slowest model each round.

**A shared world clock** works like a calendar. Every action has a duration
in simulated time. Saying a sentence takes a few seconds; searching a room takes
minutes; crossing a forest takes hours. The simulator always jumps to the next
moment when someone finishes what they were doing, and asks only that character
what it does next. A traveller crossing a forest is simply not asked anything
until they arrive (unless something interrupts them).

### 5.2 Recommendation: the world clock

We use the world clock, implemented as a discrete-event simulation. It handles
travel, long tasks and characters in different places without special cases,
and rounds still emerge naturally where they matter: in a conversation, several
characters finish their actions at nearly the same moment, so they are asked
together.

How it works:

1. Each actor (PC, location agent, faction) has `busy_until: WorldTime`.
2. The scheduler keeps a priority queue keyed on `busy_until`. It pops the
   earliest time `t` and takes every actor due within a small window of `t`
   (default 2 simulated seconds) at the same location. That group is a *beat*.
3. All minds in the beat are asked for an intent in parallel, each given only
   its own perspective. Their intents are resolved together in one resolver
   call, so simultaneous actions (two people grabbing the same knife) are
   handled explicitly.
4. The resolver assigns each action a duration. Each actor's `busy_until`
   moves forward.
5. Beats at different locations that share the same `t` run concurrently,
   because nothing at one location can affect another until a later time.
   Cross-location effects (shouts, messages, someone walking through an exit)
   are timestamped at or after `t`, so ordering stays correct.

**Interrupts.** When a busy character perceives something, a cheap salience
check decides whether to wake it early: being addressed by name, being attacked,
something it is watching for, or anything the resolver flags as urgent. A woken
character may continue or abandon its current action; abandoning asks the
resolver for a partial outcome. Low-salience perceptions just wait in the inbox
for its next turn. This keeps long actions cheap without making characters
oblivious.

**Waiting.** `wait(duration)` and `wait_until(condition)` are ordinary intents.
A character waiting for a friend is woken by the friend's arrival.

**Empty locations do not run.** A location with no characters present has no
actors in the queue. Its world moves on only through factions and the
worldbuilder (section 12).

**Wall clock.** World time is independent of real time. "Realtime broadcast"
means every event is pushed to the UI over a WebSocket as it is written. A later
option is a pacing mode that holds the world clock to a fixed ratio of real time
for watching live.

## 6. Perception and perspective

### 6.1 Perception is written, not computed on the fly

When an event is written, the perception stage decides who perceived it and
writes one row per observer:

```rust
pub struct Perception {
    pub event: EventId,
    pub observer: EntityId,
    pub world_time: WorldTime,
    pub channel: Sense,       // Sight, Sound, Touch, Message, Magic...
    pub fidelity: Fidelity,   // Full, Partial, Muffled
    pub text: String,         // what this observer perceived, in their terms
}
```

Default rules, in code, cover most events: everyone present sees public actions
and hears normal speech; a whisper reaches only its target and maybe someone
very close; a shout is perceived, muffled, in adjacent locations; a message
reaches channel members. When the resolver writes an outcome it can override
this, for example to say that the guard failed to notice the pickpocket while
the merchant did, or that the disguised character appears to everyone as "a
hooded stranger".

Writing perceptions instead of computing them has three benefits. Prompt
building is a simple query. The UI can show exactly what each character knew at
any moment. And it is auditable: if an agent somehow knows a secret, we can see
whether a perception gave it to them.

**Names and recognition.** Observers see entities by how they know them. Until
two characters are introduced, each sees the other by appearance ("a tall woman
in a green cloak"). Who-knows-whom is state, updated by introductions and
recognition outcomes. This is cheap to build and does a lot for mystery and
deception stories.

### 6.2 Truth versus belief

The log records what really happened (`Outcome`, `hidden_truth`, `Referee`
events). Characters only ever get perceptions. A lie is just speech; the liar's
reasoning is a `Private` thought; the listener's belief exists only in the
listener's own notes and memory. The world never stores "what X believes" as
fact.

### 6.3 Enforcing the boundary in Rust

Prompt builders for character minds accept only a `Perspective` value:

```rust
/// Everything one character may know. The only input to character prompt builders.
pub struct Perspective<'a> {
    character: EntityId,
    branch: BranchId,
    up_to: u64,
    store: &'a dyn PerspectiveStore, // exposes only perceptions + own private events
}
```

`PerspectiveStore` is a narrow trait implemented over the database that can only
return the character's perceptions, its own private events, and its own sheet
and inventory. Character minds never receive a general store handle, so leaking
other agents' thoughts takes a deliberate type-level change, not an accident.

## 7. Characters and fidelity tiers

### 7.1 Tiers

| Tier | Who | Mind | Cost |
| --- | --- | --- | --- |
| 2: Player | Protagonists, important antagonists | Own agent loop, memory, notes, messaging | Highest |
| 1: Local NPC | Shopkeepers, guards, crowds | Their location's shared agent | Low |
| 0: Background | Faction members, offscreen people | Faction planner, as abstract events | Lowest |

Characters move between tiers. **Promotion** (by the human, the director, or
attention rules) gives an NPC its own loop, seeded with a memory summary built
from its perceptions so far. Since NPC perceptions are recorded like anyone
else's, a promoted NPC remembers what it saw. **Demotion** hands a character
back to its location agent with a short summary of its goals.

### 7.2 Sheets, inventory and appearance

A character entity has:

- **Sheet.** Mostly freeform markdown (background, personality, abilities,
  limits), plus optional structured fields a ruleset may define (stats, XP,
  conditions). Goals live in a separate private field.
- **Inventory and equipment.** Items are entities held by the character, with
  equip slots. Each item has a short visible description and an optional hidden
  one.
- **Appearance.** A rendered description composed from the base description
  and visible equipped items. It is cached, and regenerated by a cheap model
  only when equipment or condition changes. Looking at someone returns their
  appearance, filtered by what the observer could plausibly notice.

### 7.3 The player agent loop

Each turn is one short agentic loop:

1. The scheduler hands the mind its perspective and a "your turn" signal.
2. The context builder assembles the prompt (order chosen for prompt caching,
   stable parts first):
   - identity, sheet, goals, a summary of the world rules relevant to them;
   - long-term memory: a rolling summary plus memories retrieved by semantic
     search over its own perceptions and notes;
   - recent perceptions since its last turn, and its inbox (messages, feeds).
3. The agent may call **private tools** as many times as it likes, within a
   per-turn cap. These take no world time: `think`, `note_write`,
   `note_search`, `memory_search`, `read_channel`, `inspect_inventory`.
4. The turn ends when the agent calls one **world tool**: `say`, `act`
   (freeform), `move(exit)`, `take`, `drop`, `give`, `use`, `equip`, `wait`,
   `message`, `post`. That call becomes the intent.

The agent's free text and `think` output are stored as `Private` thoughts.

**The agent knows; the character may not.** The agent's system prompt says
plainly that it is playing a character and gives it the sheet. The character
itself knows only what the sheet says, so a character is "aware it is simulated"
only if its description says so. Tools are described as in-world abilities
(speaking, moving, a guild's sending stone), never as game mechanics. The one
exception is out-of-character choices such as character creation (§11.2), where
the agent is asked to decide as the character's author.

**Memory consolidation.** Every so often (end of scene, or every N turns) a
reflection pass writes a new rolling summary and a few durable memories. Both
are private events, so they branch correctly.

**Messaging and social media.** In-world channels are entities that behave like
locations without bodies: a direct-message thread, a guild's sending stones, a
city's gossip board. Members perceive posts. This reuses the broadcast machinery
instead of adding a separate system.

**External tools.** A character can be granted extra tools, including MCP
servers, in its config. Calls and results are recorded as events. These are
off by default and listed per character, since they reach outside the
simulation.

### 7.4 The location agent loop

A location agent voices every tier-1 NPC present, plus ambient life (weather,
crowds, a dog barking). It is an actor in the scheduler: it becomes due when any
of its NPCs is due. It produces intents for its NPCs, which go through the same
resolver as everyone else.

A shared mind means the location agent knows every NPC's secrets at once. That
is the deliberate price of being cheap. Two mitigations:

- NPCs marked `secretive` get a separate, perspective-filtered call each.
- If deception between two characters matters to the story, promote one or both
  to tier 2.

## 8. Resolution: characters intend, the world decides

### 8.1 Pipeline

```mermaid
flowchart LR
    I[Intents in a beat] --> F{Fast path?}
    F -- "move via known exit, say,<br/>take/drop/give present item" --> D[Deterministic resolver]
    F -- "freeform act, conflict,<br/>anything uncertain" --> L[LLM resolver]
    L <--> T[Tools: dice, rules search,<br/>wiki, precedents, world query]
    D & L --> O[Outcome events + StateOps + durations]
    O --> V[Validation]
    V --> P[Perception]
```

The **deterministic fast path** handles the common, unambiguous cases in plain
Rust: walking through a known exit, speaking, picking up an item that is really
there. No LLM call, no cost, no drift. Anything else goes to the LLM resolver.

The **LLM resolver** receives the beat's intents, the acting characters' full
sheets, the location's true state (including hidden things), recent events at
the location, and relevant rules and precedents. It returns structured output:

```rust
pub struct Resolution {
    pub outcomes: Vec<OutcomeSpec>,   // public text, hidden truth, per-observer overrides
    pub state_ops: Vec<StateOp>,
    pub durations: Vec<(EntityId, Duration)>,
    pub rolls: Vec<DiceRoll>,         // any dice it chose to roll
    pub rulings: Vec<Ruling>,         // new precedents it established
    pub facts: Vec<LoreFact>,         // new canon (the drawer holds three candles)
}
```

**Validation** is code: state ops must refer to real entities, items cannot be
in two places, a character cannot move through an exit that does not exist.
Invalid resolutions are retried once with the errors, then fall back to a
"nothing happens" outcome so the simulation never stalls.

### 8.2 Mechanics: narrative first, dice as a tool

Recommendation:

- **Default ruleset: narrative.** The resolver rules in prose against the sheet
  and the situation, with an instruction to prefer "yes, but" and "no, and"
  outcomes that keep the story moving.
- **Dice are a resolver tool, `roll(expr, reason)`.** The resolver decides when
  something is uncertain and contested, chooses the difficulty, rolls, and must
  honour the result. Rolls are recorded as events, so a replay or the reader
  sees them. The world config sets a dice policy: `never`, `resolver_discretion`
  (default), or `always_for_contested`.
- **Why dice help stories.** LLM referees lean toward letting the actor
  succeed, and toward whatever the prompt makes sound dramatic. A real roll
  injects surprise and failure that the model would rarely choose on its own.
- **Rulesets are pluggable.** A `Ruleset` is a markdown document plus optional
  structured sheet fields and a few hooks (a rule summary for prompts, extra
  resolver tools, sheet validation). Narrative, a light d20 system, or a
  PbtA-style "2d6 + stat" system are all just different rulesets.

### 8.3 Capability checks and magic systems

The resolver is also where "can this character actually do that?" is enforced.
If an intent exceeds the character's abilities, the outcome is a failure,
rendered in the world as such (the spell fizzles, the lock holds).

Magic systems come from three sources, layered world → region → character:

- **Rules documents.** Freeform markdown attached to the world ("Allomancy:
  burning metals grants..."). Split into chunks and indexed for search.
- **Reference wikis.** A world can declare allowed wiki sources, such as a
  MediaWiki site like the Coppermind. The resolver gets `wiki_search` and
  `wiki_page` tools restricted to those sites. Fetched pages are cached.
- **Precedents.** Every non-obvious ruling is saved as a `Ruling` event with
  its sources. Before ruling, the resolver retrieves similar past rulings. This
  is what keeps the magic system consistent over hundreds of turns instead of
  being re-decided from scratch each time.

For expensive or contentious rulings, the resolver can escalate to a slower
**review** step: a stronger model with the same tools and more research budget.
The world config decides which intents count (any magic use, anything granting
power, anything touching a watcher).

## 9. Worldbuilding and long-distance consistency

The core problem: a new location must be consistent with places far away, but
the worldbuilder cannot hold the whole world in context, and cannot search for
what it does not know exists. The answer is to give every location a **place**
in space and in a hierarchy, so "what is relevant" becomes a query instead of a
guess.

### 9.1 Spatial layout

- Every location has approximate **coordinates** (2D plus an optional
  elevation or layer) and a **scale** (room, building, district, region).
- Every location belongs to a chain of **regions**: world → continent → region
  → town → building. Each region has a living summary document (geography,
  climate, cultures, factions, notable places, tone).
- Exits have a direction and a rough length, so coordinates of new places
  follow from where you walked.

### 9.2 Stubs

An exit whose far side has not been generated is a **stub**. It has a name, a
direction, a hint ("a muddy track toward the hills"), and an implied position.
Stubs are created freely when locations are described, and resolved lazily.

### 9.3 Generating a location

When a character walks into a stub (or the scheduler prefetches one near an
active character), the worldbuilder gets a context bundle built by queries, not
by guesses:

1. The region chain's summaries, top down.
2. All existing locations within a radius of the implied position, with short
   descriptions and their exits.
3. Other unresolved stubs nearby that point toward the same area.
4. Lore facts retrieved by semantic search, using the hint, the region names and
   entity names mentioned nearby as queries.
5. The world bible and rules summary.

Generation is two-pass:

- **Plan** (cheap model): name, gist, coordinates, which nearby locations it
  should connect to, which nearby stubs it satisfies, and which new stubs it
  opens.
- **Detail**: description, items, NPCs, and new lore facts.

Step 3 is what produces a dense graph. If a stub from the north road and a stub
from the river path both point at the same hillside, the worldbuilder can
resolve both to one place instead of making two. A periodic **cartographer**
pass looks for nearby locations with no path between them and proposes
plausible links (a shortcut, a shared courtyard, a ferry).

### 9.4 Lore facts

During play, the resolver and worldbuilder write `LoreFact` events for anything
they invent that should stay true: names, histories, prices, who owns what.

```rust
pub struct LoreFact {
    pub text: String,
    pub subjects: Vec<EntityId>,   // what it is about
    pub location: Option<EntityId>,
    pub region: Option<EntityId>,
    pub tags: Vec<String>,
}
```

Facts are embedded for search and attached to their region. A background pass
periodically folds them into the region summary so the summaries stay current.
Facts also record who could know them (a fact learned in a secret meeting is
not common knowledge), using the same perception rules as events.

### 9.5 Embeddings

Embeddings come from a configured backend (an OpenAI-compatible embeddings
endpoint or a local model). At early scale, brute-force cosine search in memory
is enough; `sqlite-vec` can replace it later without changing callers.

## 10. Rendering prose from a perspective

### 10.1 The narrator

The story for a character is a prose pass over that character's perspective:
their perceptions, their own thoughts and actions, and their resolved outcomes,
in world-time order. The agent's raw output is never the story, because it
contains intents that may have failed.

- **Segmentation.** The perspective is split into scenes at location changes,
  time gaps, and sleep. Scenes are grouped into chapters.
- **Continuity.** The narrator gets the previous few paragraphs, a character
  summary, and the style settings.
- **Style.** Per reader or per story: person (first/third), tense, interiority
  (how much of the character's thinking to show), tone, and an optional style
  guide.
- **Other views.** The same narrator can render a **location view** (a camera
  in the room, seeing only what is perceivable there) or an **omniscient view**
  for the reader that includes hidden truths.

### 10.2 Caching and branches

Renders are keyed by `(branch, character, scene, style)`. Because events before
a fork are shared, a branch reuses every render before its fork point, and only
re-renders after it. A render records which event range it covers, so clicking
any sentence can jump to the events and LLM calls behind it.

### 10.3 Switching perspective

Readers move through **world time**, not page numbers. Switching characters at
world time `t` opens the other character's story at the scene containing `t`.
Switching to "behind the curtain" at any sentence shows the events it came from,
the agent transcript that produced each intent, and the resolver's reasoning.

### 10.4 Tone and content settings

Each world, and optionally each reader, has a **content profile**: a prose
section describing tone and explicit-content guidelines, written by the owner.
There are no built-in limits beyond what the owner writes.

The profile is applied in two places:

- **Generation.** Worldbuilder, location agents and the director get the
  profile, so the world they create fits it.
- **Narration.** The narrator follows it when turning events into prose. Events
  beyond the profile are summarized tastefully rather than described in
  detail. The event log itself is unchanged, so a reader with a different
  profile can see a fuller rendering of the same story.

Models differ a lot in what they will write, so the content profile works
alongside per-role model choice (§14.2). Trying less filtered open models for
some roles is an explicit use case.

## 11. Watchers, quests, XP and progression

### 11.1 Watchers

A **watcher** is a standing query over new events, with effects.

```rust
pub struct Watcher {
    pub id: WatcherId,
    pub scope: Scope,          // world, region, location, character
    pub filter: EventFilter,   // structured and free: kinds, actors, items, places
    pub judge: Option<Judge>,  // optional LLM check for fuzzy conditions
    pub effects: Vec<Effect>,  // grant XP, edit sheet, emit event, notify, pause sim, end scenario
    pub once: bool,
}
```

- **Structured filters** ("Mara holds the amulet", "anyone enters the vault")
  are evaluated in code on every event. Free.
- **Judges** handle fuzzy conditions ("showed mercy to an enemy"). Only events
  that pass the structured filter go to the judge, and judge calls are batched
  per scene on a cheap model.
- **Effects** are ordinary events. Granting a new ability is a `StateChange` to
  the sheet, so the resolver sees it on the next ruling, and it branches like
  everything else.

Quests are watchers bundled with a description, objectives and rewards.
Achievements are watchers with `once: true`. XP is a structured sheet field a
ruleset may define. Test scenarios ("get the amulet to the tower") are watchers
whose effect is "scenario complete", plus metrics.

Watchers can also notify a character (a quest giver learns the deed is done),
the director, or the human.

### 11.2 Development choices: level-ups, skills and perks

Watchers decide *when* a character has earned something. What they earned is
often a **choice**: pick a perk, spend skill points, choose a power. The
character's own mind makes that choice, through a pending-choice mechanism.

```rust
pub struct Choice {
    pub id: ChoiceId,
    pub character: EntityId,
    pub prompt: String,           // "You have reached level 3. Choose one perk."
    pub frame: ChoiceFrame,       // InCharacter or OutOfCharacter
    pub options: OptionSource,    // fixed list, catalog query, or generated
    pub rules: PickRules,         // pick N, allocate points, budget, prereqs, exclusions
    pub timing: ChoiceTiming,     // next turn, next rest, before insertion
    pub chooser: Chooser,         // Agent (default), Human, or AgentProposes (human confirms)
    pub approval: Approval,       // auto (default), resolver review, or human approval
    pub default: Option<Pick>,    // used if the choice expires
}

pub enum PickRules {
    PickN { n: u32 },                                  // "choose one perk"
    Allocate { points: u32, caps: Caps },              // "spend 5 skill points"
    PointBuy { budget: i32, drawbacks_grant: bool },   // CYOA style, drawbacks add points
}
```

The flow:

1. A watcher fires with an `OfferChoice` effect (or a ruleset hook, such as
   "every 1000 XP"). The engine writes a `ChoiceOffered` event, private to that
   character.
2. On the character's next suitable turn (set by `timing`: right away, or
   during the next rest or downtime), the context builder lists pending choices
   and the mind gets a `choose(choice_id, picks, reasoning)` tool. Choices never
   block the simulation; a character can leave one pending and act.
3. Code validates the picks against `rules`: costs, budget, prerequisites,
   exclusions, caps. Invalid picks come back to the mind with the reason.
4. If `approval` asks for it, the resolver checks narrative fit ("can a
   pacifist monk take Brutal Strike?"), or the pick waits for the human in the
   UI.
5. The engine writes a `ChoiceMade` event and the `StateChange` ops that apply
   it to the sheet. The agent's reasoning is kept as a private thought, so a
   reader can open "why did she take the fire perk?".

**Who chooses.** By default the character's agent chooses and approval is
automatic, with code validation only. A world, character, or individual choice
can instead set `chooser = Human`: the choice then appears in the reader UI
(behind the write password, §16.1) with the same options, costs and validation,
and the human's pick is recorded as a `ChoiceMade` event marked as human-made.
`AgentProposes` lets the agent pick and explain, and the human confirms or
overrides. While a human choice is pending the character keeps acting; the
choice can expire to its default after a configured time.

**In character or out of character.** An *in-character* choice is framed as
something the character does in the world: training during downtime,
meditating on a new technique. It can take world time, like any other action.
An *out-of-character* choice is framed to the agent as the character's author
deciding (§7.3); character creation always works this way, because the
character does not exist yet.

**Where options come from.**

- **Fixed lists** in the ruleset: "choose one of these four perks".
- **Catalog queries**: everything in a catalog (§11.3) whose prerequisites the
  character meets, optionally filtered by tags.
- **Generated options**: an LLM proposes two or three options grounded in what
  the character actually did ("you spent the last arc picking locks, so..."),
  so growth follows play. Generated options are saved to a catalog when picked,
  so the same perk means the same thing later.

### 11.3 Catalogs, point-buy and CYOA character creation

A **catalog** is structured data for anything pickable: perks, skills, spells,
powers, drawbacks, missions. Each entry has an id, name, category, cost,
prerequisites, exclusions, tags, a description, and what it grants: sheet
changes, rules text the resolver should use, watchers (for missions), or items.

```toml
[[entry]]
id = "fire-affinity"
category = "perk"
cost = 2
requires = ["level>=3"]
excludes = ["frost-affinity"]
grants.sheet = "Resistant to heat; fire spells cost half."
grants.rules = "rules/fire-affinity.md"
```

Catalogs make **CYOA-style character creation** a sequence of out-of-character
choices before a character enters the world. Something like the Worm
Interactive CYOA maps onto it directly:

1. **Build phase.** The agent receives the character concept and a point
   budget, then makes a series of `PointBuy` choices across catalog sections:
   powers, perks, drawbacks (which add points), and starting conditions. Each
   section can be its own choice, in order, so later sections see earlier picks.
2. **Grants.** Powers become sheet abilities plus rules documents for the
   resolver. Drawbacks become sheet limits, hidden facts, or watchers that make
   trouble. Missions become quests (§11.1) with their rewards.
3. **Insertion.** The worldbuilder places the character in the world, consistent
   with their picks (a starting location, a cover identity, faction ties).

Catalogs are imported from files you supply. The engine provides the format
and an importer; it does not ship third-party content such as a specific CYOA.

## 12. Offscreen world: factions and the director

### 12.1 Factions

Factions are tier-0 actors on a coarse clock (say, every simulated day). Each
has goals, resources, relationships and a private plan. A faction tick reads
its own perspective (what its members perceived, plus reports) and writes:

- an updated private plan;
- **offscreen events**: abstract, region-level events such as "the guild
  raised the bridge toll" or "a courier left for the capital with the letter";
- optional state changes and lore facts.

When a player later arrives somewhere affected, the location agent and
worldbuilder see those facts and render the consequences. An offscreen event
can also spawn a real NPC on the road for players to meet.

### 12.2 The director

The director is an optional story-planning agent. It reads the omniscient view
and reader-attention data, and nudges the world toward interesting stories. It
can only use the same levers the human has (section 13): inject events, create
characters with conflicting goals, whisper, seed quests, fork branches. Its
actions are `Meta` events, so the reader can always tell what was planned and
what was emergent. Director intensity is a world setting, from off to heavy.

## 13. Human levers

The human is primarily a reader and curator. Light-touch levers, all recorded as
`Meta` events and all able to start a new branch:

- **Curate.** Star, label, and prune branches. Pick which branch is canon.
- **Whisper.** Put a message into a character's next turn. It is always
  clearly marked as coming from outside the character. To make something the
  character's own idea, edit their thoughts instead (edit and fork), which is
  recorded as an edit.
- **Inject.** Drop an event into a location (a storm, a stranger, a letter).
- **Edit and fork.** Change any event and resume from there.
- **Set goals.** Add or change a character's goals, or create a new character.
- **Promote or demote** a character's tier, or change its model.
- **Possess.** Play a character yourself. "Human" is just another kind of mind
  (section 14): on that character's turn the UI shows you its perspective and
  the same tools the agent would have, and your intent goes to the resolver
  like any other. This is the natural way to add direct participation later.

## 14. Minds, models and backends

### 14.1 The mind interface

```rust
#[async_trait]
pub trait Mind: Send + Sync {
    /// Called when this mind's character is due. Returns that character's intent.
    async fn take_turn(&self, turn: TurnContext<'_>) -> Result<Intent, SimError>;
}
```

One `Mind` per character. A location agent is a shared object that hands out a
`Mind` for each NPC it voices and batches their turns into one LLM call.

Implementations: `LlmPlayerMind`, `LocationMind`, `HumanMind` (waits on the
UI), `ScriptedMind` (for tests), and later `RemoteMind` (federation).

### 14.2 Backends config

One TOML file lists backends, then model profiles that refer to them, then which
profile each role uses. Characters can override.

```toml
# torment.toml

[backends.anthropic]
type = "anthropic"
api_key_env = "ANTHROPIC_API_KEY"   # read from the environment; never commit keys

[backends.local]
type = "openai_compatible"
base_url = "http://localhost:8080/v1"
api_key_env = "LOCAL_LLM_KEY"        # optional

[backends.openrouter]
type = "openai_compatible"
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"

[models.strong]
backend = "anthropic"
model = "claude-opus-5-5"
price_per_mtok = { input = 4.0, output = 20.0 }   # used for budgeting
max_output_tokens = 4000

[models.fast]
backend = "anthropic"
model = "claude-haiku-5-5"
price_per_mtok = { input = 0.10, output = 0.50 }

[models.local]
backend = "local"
model = "my-local-model"
price_per_mtok = { input = 0.0, output = 0.0 }

[models.embed]
backend = "local"
model = "nomic-embed-text"

[roles]
player     = "strong"
location   = "fast"
resolver   = "strong"
review     = "strong"
narrator   = "strong"
worldbuild = "strong"
judge      = "fast"
summarize  = "fast"
embedding  = "embed"
```

Model names and prices above are examples. Per-character overrides live in the
world files (`model = "local"` on a character).

### 14.3 The gateway

Every call goes through one `Gateway`:

```rust
#[async_trait]
pub trait LlmBackend: Send + Sync {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionResponse>;
    async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>>;
}
```

- `CompletionRequest` is our own neutral format: system prompt, messages, tool
  definitions, structured-output schema, cache hints. Two adapters translate it
  to the Anthropic Messages API and the OpenAI-compatible chat-completions API,
  including tool calls in both directions.
- Before the call, the gateway checks budgets (section 15) and reserves the
  worst-case cost. After it, it records actual tokens and cost and releases the
  rest of the reservation.
- It applies per-backend rate limits and concurrency limits, retries with
  backoff, and stores the full call record (section 4.5).
- It uses prompt caching where the backend supports it. The context builders
  order prompts with stable content first for this reason.
- Structured output (resolutions, plans) is requested via tool calls or JSON
  schema, then parsed into Rust types and validated. Malformed output gets one
  repair retry.

## 15. Compute budgets and reader attention

### 15.1 Hard caps

Budgets are layered and enforced by the gateway. A call is refused if any
applicable layer would be exceeded:

```toml
[budget]
global_daily_usd   = 10.00
global_monthly_usd = 300.00

[budget.world.default]
daily_usd = 5.00

[budget.role]
worldbuild_share = 0.25   # at most 25% of a world's spend goes to background worldgen
director_share   = 0.10
```

Per-branch and per-character caps are optional. When a cap is hit, the affected
work pauses and a `Meta` event says why; nothing is dropped and nothing
overspends. Caps are in dollars computed from the price table, plus optional
token caps for backends with no price.

### 15.2 Work queue

All simulation work is a job in one priority queue: beats, faction ticks,
worldgen prefetch, renders, judges, summaries. Each job has a branch, a role,
an estimated cost and a priority. The engine runs jobs while budget remains.

### 15.3 Reader attention

Each reader position (branch, character, world time) is tracked. Priority comes
from attention:

- **Manual mode (lookahead).** For the story you are reading, keep rendered
  prose a configurable distance ahead of you, say three pages or one scene.
  The branch simulates only until that target is met, then idles. Spare budget
  goes to low-priority jobs: prefetching stubs near active characters, faction
  ticks, region summaries.
- **Automatic mode.** A branch runs until its budget for the period is spent.
- **Attention as weight.** With several branches active, each gets a share of
  the budget in proportion to recent reading time and stars. This is easy to
  tune later because it is just the priority function of the queue.

The first implementation is the simplest version: one active branch, run while
`pages_ahead < N` and budget remains.

## 16. Web UI

Rust all the way down for the first versions: `axum` serves server-rendered
HTML (`askama` or `maud` templates) with `htmx` for interactivity and a
WebSocket for live events. It is quick to build and keeps the project in one
language. If the UI later needs heavy client-side state (a map view, a branch
tree editor), we can add a TypeScript SPA or Leptos against the same JSON API.

### 16.1 Access

The UI is **read-only by default**: anyone who can reach it can browse logs and
stories. Anything that changes the world (running, pausing, budgets, edits,
forks, whispers, possession) requires a password set in the config. The
password unlocks a session cookie; no user accounts. This is enough for one
owner sharing a read-only view with friends.

### 16.2 Views

Views, roughly in build order:

1. **Log browser.** Events filtered by branch, location, character, kind and
   world time. Each event expands to its perceptions and its LLM call.
2. **Character page.** Sheet, inventory, goals, notes, memory, and a timeline
   of their perspective.
3. **Location page.** Description, exits, who is there, its event history.
4. **Story reader.** Prose for a character, with perspective switching and
   "behind the curtain".
5. **Branch tree.** All branches of a world, with fork points and labels.
6. **Control panel.** Run, pause, budgets, human levers.
7. **Map.** Locations by coordinates and links.

The HTTP API is JSON first; HTML views call the same internal functions.

## 17. Federation (later)

Federation is mostly social, and the mind/world split makes it fit:

- **Characters visiting other worlds.** A portal exit points to a remote
  server. On crossing, the home server sends a character bundle (sheet,
  appearance, carried items, public description) to the host, which admits the
  character under its own rules. Items or powers that do not translate are
  ruled on by the host's resolver.
- **The home server keeps the mind.** While visiting, the character's agent
  loop keeps running at home, on the owner's model and budget, as a
  `RemoteMind` from the host's point of view. The host is the authority for
  the world: it resolves intents and sends back perceptions.
- **Your akashic record keeps everything your character saw.** Perceptions
  from the host are written into the home log under a remote-world branch. The
  host never receives the character's private thoughts or notes.
- **Subscribing to stories.** A server can publish rendered stories and branch
  feeds for others to follow, possibly over ActivityPub later.
- **Trust.** Each server has a signing key; cross-server messages are signed.
  A host can only write perceptions to your character's remote branch, never
  to your own worlds.

Nothing in phases 1 to 6 needs to implement this. The rule to keep it possible:
minds talk to the world only through `Intent` in and `Perception` out, as
serializable messages, even when both run in the same process.

## 18. Crate layout

```
crates/
  tn-core      ids, Event, StateOp, Entity, Intent, Perception, world time; state fold
  tn-store     SQLite store, snapshots, PerspectiveStore, queries
  tn-llm       neutral request types, Anthropic + OpenAI-compatible adapters, Gateway, budgets
  tn-sim       scheduler, beats, minds (player, location, human, scripted), resolver, perception
  tn-world     world file loader, worldbuilder, lore facts, retrieval, embeddings
  tn-narrate   scene segmentation, narrator, render cache
  tn-watch     watchers, quests, judges
  tn-server    axum app: JSON API, HTML views, WebSocket
  tn           the binary: CLI (run, serve, import, export) + config
```

Async runtime: `tokio`. Serialization: `serde`. IDs: ULIDs. Errors: `thiserror`
in libraries, `anyhow` in the binary. Tests: `ScriptedMind` and a mock backend
let the whole engine run deterministically without any LLM.

World definitions for hand-built worlds are TOML or YAML files: locations,
exits, items, characters, goals, watchers. Importing a file writes the
corresponding `StateChange` events, so hand-built and generated content are
stored the same way.

## 19. Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Cost runs away | Gateway caps, deterministic fast path, cheap models for routine roles, prompt caching, idle when no one reads. |
| Agents loop or stall ("I wait." forever) | Per-turn tool caps; watchers detect stalls; the director or a nudge whisper; scripted tests. |
| Resolver drifts on rules | Precedent log, rules retrieval, review step for big rulings. |
| Information leaks between agents | Materialized perception, `Perspective` type boundary, audit view. |
| World inconsistency | Lore facts, region summaries, coordinates, validation of state ops. |
| Prompts grow without bound | Rolling summaries, retrieval instead of full history, recent window caps. |
| Boring stories | Conflicting goals by design, dice, factions, director, reader curation. |
| Provider differences in tool calling | Our own neutral format with adapter tests against recorded fixtures. |

## 20. Decisions and open questions

### 20.1 Decided

1. **First test world:** generic fantasy for milestone 1. A spaceship (a small,
   contained environment) is a good second scenario. Worm, with characters
   built through a CYOA, is a longer-term target (§11.3).
2. **Simulation awareness:** the agent knows it is playing a character; the
   character knows only what its sheet says. Tools are presented as in-world
   abilities (§7.3).
3. **Whispers** are always marked as from outside. Making an idea the
   character's own means editing their thoughts (§13).
4. **Time travel** goes to one character first. Abandoned branches pause (§4.4).
5. **Default budget:** $10 per day, $300 per month (§15.1).
6. **Content:** an owner-written content profile, applied in generation and in
   narration, with no built-in limits (§10.4).
7. **Access:** read-only by default, password for anything that changes the
   world (§16.1).

8. **Development choices** are made by the agent and approved automatically
   by default. A human reader can be configured as the chooser (§11.2).
9. **Spaceship scenario:** three characters with conflicting goals: one
   repairing the ship, one hunting a stowaway, one trying to take the bridge.

### 20.2 Still open

None right now. New questions will come out of running milestone 1.
