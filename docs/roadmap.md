# Torment Nexus: Roadmap

Each phase ends with something you can run and look at. Later phases depend on
the event log, perception and gateway being solid, so the early phases spend
their effort there. Section numbers refer to [design.md](design.md).

## Phase 0: Skeleton (done)

The plumbing every later phase stands on. No stories yet.

- Cargo workspace with the crates from §18.
- `tn-core` types: ids, `Event`, `StateOp`, `Intent`, `Perception`, world time,
  and the state fold.
- `tn-store` on SQLite: append events, read a branch, snapshots, the
  `PerspectiveStore` query.
- `tn-llm`: the neutral request format, Anthropic and OpenAI-compatible
  adapters with tool calling, the gateway with budgets, rate limits, and call
  logging.
- `torment.toml` config loading (§14.2, §15.1).
- A mock backend and `ScriptedMind`, so the engine can be tested without
  spending anything.

**Done when** a test can append events, fold state, query a perspective, and
make a real call through each adapter that is logged and counted against a
budget, and the call is refused once the budget is spent.

## Phase 1: First milestone, "The Amulet"

The smallest thing that is recognizably the engine. A hand-built world, a few
agents with conflicting goals, and a way to read what happened.

**World** (generic fantasy, a TOML file imported as events):

- 5 or 6 rooms with a couple of loops in the graph. For example: a village
  square, a tavern, a cellar under the tavern, a shrine, a forest path, and a
  hilltop tower. The cellar and the forest path both reach the tower, so there
  is more than one route.
- 4 to 6 items, one of which is the amulet, hidden in the cellar inside a
  locked chest. A key is somewhere else.
- 1 or 2 NPCs (the innkeeper, a shrine keeper) voiced by location agents.

**Characters**: 2 or 3 player agents, each with its own loop and configurable
model.

- Mara wants the amulet, to bring it to the tower.
- Tobin was hired to stop anyone from leaving the village with it.
- Optionally a third with an unrelated goal (deliver a letter to the shrine) to
  check that bystanders behave.

**Engine pieces in scope**:

- World-clock scheduler with beats and simultaneous resolution (§5). Interrupts
  can be the simple version: being addressed or attacked wakes you.
- Perception with default rules: room-local sight and sound, whispers, shouts
  heard in adjacent rooms (§6.1). Recognition by appearance can wait.
- Player loop with private tools (`think`, `note_write`, `note_search`) and
  world tools (`say`, `act`, `move`, `take`, `drop`, `give`, `use`, `wait`)
  (§7.3). Memory is a recent window plus a rolling summary; no embeddings yet.
- Location agent voicing NPCs (§7.4).
- Resolver with the deterministic fast path and the LLM path. Narrative
  ruleset only; no dice yet (§8).
- Watchers with structured filters only: "Mara is in the tower holding the
  amulet" ends the scenario (§11).
- Budget caps on everything, and a per-run cap the CLI requires.

**UI**: the log browser (§16, view 1) plus simple character and location pages.

- Filter by character, location, kind, and time.
- Expand any event into who perceived it and the text they got.
- Open the LLM call behind any event, with prompt, response, tokens and cost.
- Live updates over a WebSocket while a run is going.

**CLI**: `tn import world.toml`, `tn run --until-scenario-end --max-usd 2`,
`tn serve`.

**Done when**:

- The scenario runs to completion (or to its cap) without a human.
- No character's prompt ever contains another character's thoughts, notes or
  goals. A test asserts this by scanning every logged prompt for known private
  strings.
- Every event can be traced in the UI to the call that produced it.
- Running the same scenario on two different models, one per character, works.

**What we learn from it**: whether the turn structure produces coherent
behaviour, what a run costs, how often the resolver is needed, and where agents
get stuck. Those numbers tune everything after.

## Phase 2: Stories

- Narrator: scene segmentation, per-character prose, style settings, render
  cache (§10).
- Content profile applied by the narrator and generators (§10.4).
- Story reader in the UI with perspective switching by world time, and "behind
  the curtain" from any paragraph.
- Memory consolidation and retrieval with embeddings (§7.3, §9.5).
- Appearance rendering from equipment (§7.2), recognition by appearance (§6.1).
- In-world message channels (§7.3).

## Phase 3: Branches and human levers

Done: password-protected writes; forking from any event or event number (the
event page's fork buttons, the branch controls, `tn fork`); edit-and-fork for
speech, messages, thoughts and outcomes, recorded as a `HumanEdit`; the branch
tree on the index and each branch's lineage and forks; renaming, pausing and
resuming branches (`tn pause`); inject, whisper and add a goal from the log
page, in place or on a new branch. Not yet: promote/demote and changing a
character's model from the UI, possession (`HumanMind`), and manual mode with
lookahead.

- Password-protected write access; the UI stays read-only without it (§16.1).
- Forking, edit-and-resume, inject (§4.4).
- Branch tree view.
- Whisper, inject, set goals, promote/demote, change a character's model (§13).
- Possession: `HumanMind`, so you can play a character from the UI.
- Manual mode with lookahead: simulate only until N pages ahead of the reader
  (§15.3).

## Phase 4: A growing world

Done: coordinates (given or laid out from exits), regions with summaries,
unexplored exits, the two-pass worldbuilder with a context bundle of regions,
nearby places, nearby stubs and lore, stub merging, links to nearby places,
minds for the people it creates, a schematic map view, the cartographer pass
(with new ways announced to people standing there), lore retrieval by
relevance (embeddings when an `embedding` role is set, shared words
otherwise), region summaries rewritten as facts accumulate, and building a
place as soon as someone sets off toward it. Left for the work queue (§15):
prefetching places near idle characters with spare budget.

- Coordinates, regions and region summaries (§9.1).
- Stubs and on-demand location generation with the two-pass worldbuilder (§9.3).
- Lore facts with retrieval (§9.4).
- Stub merging and the cartographer pass, for a dense graph.
- Prefetching stubs near active characters with spare budget.
- Map view.

## Phase 5: Rules, magic and progression

- Done: built-in rulesets (narrative, d20, PbtA), dice as a resolver tool
  with a per-world policy, rulebook documents with search, and a precedent
  log. Also done: wiki tools (allowlisted MediaWiki sites, cached) and the
  review step (the world says which rulings; the `review` model re-rules).
- Ruleset plugins (§8.2), dice as a resolver tool with a per-world policy.
- Rules documents with retrieval, wiki tools with an allowlist and cache,
  precedent log (§8.3).
- Review step for big rulings.
- Done: watchers with LLM judges (batched, filtered by who and where),
  rewards (XP, sheet text, items, achievements), quests offered and completed,
  notifications.
- Watchers with LLM judges, quests, achievements, XP, sheet changes as rewards
  (§11.1).
- Done: development choices (levels from XP, pending choices, the `choose`
  tool, pick/points/budget validation with requires and excludes, generated
  options, agent/human/agent-proposes choosers and a web page to choose or
  confirm). Not yet: referee review of picks, expiry to a default.
- Development choices: pending choices, the `choose` tool, validation and
  approval, generated options (§11.2).
- Done: catalogs (`[[entry]]` in the world file or catalog files), choices
  offering catalog categories, grants (sheet, rules for the referee, quests,
  items), point-buy character creation in ordered sections sharing one pool,
  made by the character's mind as author or by a human, and insertion placed
  by the worldbuilder. Not yet: saving generated options to a catalog.
- Catalogs and point-buy character creation with an insertion step (§11.3).
- Human-as-chooser for development choices in the UI (§11.2).
- Done: worlds/spaceship.toml, "Dead Reckoning", with a scripted end-to-end
  test.
- Second test scenario: a contained spaceship with three characters whose goals
  conflict: repair the ship, find a stowaway, take over the bridge.

## Phase 6: The world beyond the players

- Done: factions on a coarse clock (`[[faction]]`): reports from members, a
  private plan, offscreen events as lore at places and regions, word to
  members, new people on the road.
- Done: the director (`[world] director = off|light|medium|heavy`): inject,
  whisper, new characters, quests and goals, all logged as Meta events, with
  private notes between looks and rendered scenes as reader attention.
- Done: in-world time travel (`[world.time_travel]`): travellers go back to
  the start or their last save point instead of dying, make save points and
  return to them on purpose, and keep memories of the abandoned timeline,
  which stays paused; places explored there are kept.
- Factions on a coarse clock with offscreen events (§12.1).
- The director (§12.2).
- Attention-weighted scheduling across several branches (§15.3).
- In-world time travel as a character power (§4.4).
- External tools and MCP servers for chosen characters (§7.3).

## Phase 6b: Fidelity

Chosen 2026-12-04, in this order:

- Light, time of day and weather: darkness limits sight, weather colours
  scenes and muffles sound.
- Bodies wearing down: injury, fatigue, hunger and sleep as lasting
  conditions the referee sets and the world advances.
- Positions within a room ("by the door", "behind the bar"): reach,
  overhearing whispers nearby, concrete hiding places.
- Beliefs versus truth: what each character believes (lies, rumours,
  secrets), spreading through gossip, visible to the referee.
- Done: relationships. Each character's mind records how they feel about
  others (`regard`, -3 to +3 with a reason); they see it every turn and the
  referee sees it for the people in a scene.
- Done: scheduled world changes (`[[schedule]]`: at a time, daily, or once
  conditions hold; set props, relink exits, move things, announce, nudge
  characters), and referee rulings that change the world later.
- Done: summoning (`[world] summons`): the referee can call people into
  being for a character whose power or access allows it; they get minds,
  may serve the summoner, and can fade after a time or on leaving a place.
- Done: temporary conditions (`conditions` prop: drunk, drugged, mastered),
  felt by the character, seen by others, ended by time or by checks such as
  being apart from whoever imposed them.
- Done: speaking to the world. Places, things or the whole world can listen
  (`listens`), and speech they hear or speech `to = "world"` goes to the
  referee, so voice commands work.
- Interruptible long actions: a long action or journey cut short when
  something happens.
- Offscreen routines: cheap daily schedules for people nobody is watching
  (ties in with attention-weighted scheduling). `[[schedule]]` with `daily`,
  `move` and `tell` covers authored routines; generated ones are left.
- A continuity checker: periodically compares recent events with
  descriptions and facts, and flags or fixes contradictions.

## Phase 7: Federation

- Signed server identity, character bundles, portal exits, `RemoteMind` (§17).
- Remote perceptions written into the home akashic record.
- Publishing and subscribing to stories.

## Later

- A Worm campaign: characters built through an imported CYOA catalog, then
  inserted into the world (§11.3).
- Training-data export from the log (prompts, outcomes, renders, reader stars).
- Pacing mode tied to the wall clock, for watching live.
- Postgres store for hosting.
