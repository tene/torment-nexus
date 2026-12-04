# Torment Nexus

An LLM-powered storytelling engine: many agents in a shared, MUD-like world,
each seeing only its own perspective, with every event recorded so the story
can be read from any character's point of view, browsed behind the scenes, and
branched.

- [docs/design.md](docs/design.md): system architecture
- [docs/roadmap.md](docs/roadmap.md): phases and the first milestone

## Status

Phase 1 (the engine) runs the first scenario, [worlds/amulet.toml](worlds/amulet.toml), from the command line, and `tn serve` browses the log in a web page that updates live. Phase 2 has begun: the narrator renders any character's experience as prose, the web UI has a story reader, the referee can bring everyday objects into a scene, characters keep long-term memory, strangers appear by how they look until introduced, and characters can message each other over in-world channels.

| Crate | What it does |
| --- | --- |
| `tn-core` | Ids, events, state ops and the state fold, perception records, world time |
| `tn-store` | SQLite akashic record: append-only events, branches and forks, snapshots, perspectives, the LLM call log |
| `tn-llm` | Provider-neutral requests, Anthropic and OpenAI-compatible adapters, the metered gateway (budgets, rate limits, retries, logging) |
| `tn-world` | World files (TOML): places, exits, items, characters, watchers; import into the store |
| `tn-sim` | Minds (LLM agent loop, NPCs, scripted), the resolver, perception rules, and the scheduler |
| `tn-story` | Scene segmentation of a character's perspective, the narrator, and the render cache |
| `tn-web` | Read-only web log browser: filters, character views, per-event perceptions, LLM call drill-down, live updates |
| `tn` | The command line |

## Try it

```sh
cargo build --release
./target/release/tn init              # writes torment.toml; edit backends and roles
export ANTHROPIC_API_KEY=...          # or whatever variables your backends name
./target/release/tn check             # validates config, shows which keys were found
./target/release/tn ask "Describe a tavern in one sentence."   # one metered, logged call
./target/release/tn budget            # spend against each cap
./target/release/tn calls             # recent calls; `tn call <id>` prints one in full

./target/release/tn import worlds/amulet.toml
./target/release/tn run --world "The Amulet" --max-usd 2 --minds   # --max-beats N, --minutes N
./target/release/tn log --world "The Amulet" --character mara      # what Mara experienced
./target/release/tn log --world "The Amulet" --all                 # everything, hidden truths included
./target/release/tn health --world "The Amulet"                    # who is stuck, failing or idle; calls by role (--json)
./target/release/tn why --world "The Amulet" 42                    # event #42 (as tn log numbers it) and the prompt and reply behind it
./target/release/tn calls --role player --errors --json            # recent model calls, filtered; tn log --json too
./target/release/tn story --world "The Amulet" --character mara --render --max-usd 1   # narrate Mara's story
./target/release/tn serve                                          # log browser and story reader at http://127.0.0.1:8080/
```

To make new worlds from the web UI, set a password (`TN_WEB_PASSWORD`, or
`[web] password` in `torment.toml`) and run `tn serve`. Sign in, choose **New
world**, and describe the setting, the people and what they want. The
`worldbuild` model writes a world file and fixes it until it loads. You can then
edit it by hand, regenerate it, or revise it with instructions ("add a second
island", "make the officer an NPC"), and import it. Each generation is capped at
`[web] generation_max_usd` ($2 by default). The New world and draft pages have
a **Model** dropdown to generate with any configured profile instead. The format
is documented in [docs/world-format.md](docs/world-format.md).

**Settings** edits `torment.toml` from the browser: which profile each role
uses, model profiles (the model field lists what the backend's models endpoint
offers, searchable as you type), backends, the budget, or the whole file. Edits
keep the file's comments, are checked before they're written, and apply at
once, with no restart or new sign-in; runs already going keep their models. Each
backend and profile has a **timeout** (seconds to wait for one call: 30
minutes by default, set on the backend, or per profile to override it); a call
that times out isn't retried.

Signed in, the Worlds page has a **Delete world** button beside each world. It
asks first, and refuses while a run is going (it pauses the run, so try again
once it stops). Deleting removes every branch, event and rendered story; the
record of model calls, and so the budget, is kept, and a draft the world was
imported from can be imported again.

Signed in, a world's log page can also start a run (with its own spending cap
and an optional beat limit) and pause it between beats. **Look around the
world** walks from place to place showing everything as it is now, hidden things
included, and what each character sees; from there you can add, rename,
describe, move and delete things and set their properties. Each edit is a
logged event from a human. A character's story page can narrate their next
unrendered scenes, under a cap you set.

Worlds can grow as characters explore them. An exit with a `hint` and no `to`
is unexplored: the first time someone goes through, the worldbuilder makes the
place beyond to fit its region, its neighbours and what's already known, with
its own people and further unexplored ways, and a cartographer pass links
places that end up close together. [worlds/frontier.toml](worlds/frontier.toml)
is a small settlement surrounded by unexplored country to try it with, and
each branch has a **Map**.

Rules and progression: the referee can follow a ruleset (narrative, d20 or
PbtA), roll dice, search rulebooks and reference wikis, keep precedents, and
hand big rulings to a stronger `review` model. Watchers reward deeds with XP,
achievements and quests; levels bring choices of perks and skills, made by the
character or by you on the **Progress** page; and characters can be built from
catalogs before they enter the story. [worlds/spaceship.toml](worlds/spaceship.toml)
is a small freighter adrift with three crew whose goals collide (restart the
reactor, find the stowaway, take the bridge) to try it with.

Beyond the players: factions (`[[faction]]`) take turns offscreen on their own
clock, hearing what their members perceive, keeping a private plan and
changing the world out of sight; and an optional director (`[world] director`)
watches the whole story and nudges it with the same levers you have, every
nudge marked in the log. The Merchants' Guild in The Amulet is a faction.

Branches: the index shows each world's branches as a tree. Signed in, any
event's page can fork the story just before or after it, or edit what was
said or what happened into a new branch; each branch's page can fork, rename,
pause or resume it, and inject an event at a place, whisper to a character or
give them a goal, in place or on a new branch (`tn fork` and `tn pause` do the
same from the command line). With `[world.time_travel]`, a character who would
die wakes at the start of the story, or their last save point, remembering
what happened; the world forks there, the old timeline is paused, and the
places explored in it are kept. In Lantern Reach, Maren is a time traveller.

`tn run` and `tn story --render` require `--max-usd`. Narration style (person, tense,
interiority, a style guide) and your own content profile live under `[story]` in
`torment.toml`; the world's `tone` is its content profile.

`tn run` requires `--max-usd`. It stops when a watcher ends the scenario, the
cap or a budget is hit, or a beat or world-time limit is reached; running again
continues from where it stopped. To run on a local model, point the `player`,
`location` and `resolver` roles at an Ollama or other OpenAI-compatible profile.

Characters start as strangers unless the world file says otherwise
(`knows = ["hollis"]` on a character). Until someone is introduced, others see
them by how they look ("a wiry woman in a travel-stained green cloak", or a
character's `looks` field) and refer to them by a handle instead of their id. Names
are learned by hearing them: saying your own name, or being addressed by name. The
referee can also introduce people, and an equipped item with a `disguise` prop
changes how its wearer looks and stops anyone recognizing them.

In-world channels (`[[channel]]` in a world file) carry messages between
characters wherever they are: a letter thread, a guild's sending stones, a
gossip board. Listed `members` can always use a channel; anyone carrying an item
with `channel = "<id>"` in its props can too, so access changes hands with the
item. Posts arrive signed with the sender's name, and onlookers see someone speak
into the item.

Long runs don't drown a character's prompt. Once enough has piled up, the
`summarize` role folds older moments into a private summary and a few specific
memories, and each turn recalls the older moments that bear on the present.
Recall uses embeddings from the `embedding` role when one is configured (cached
in the database), and shared words otherwise. Without a `summarize` role, a mind
summarizes with its own model.

`tn ask` uses the `ask` role, caps its own spend at $0.25 (`--max-usd`), and
counts against the daily and monthly caps in `torment.toml` ($10 and $300 by
default). Days and months reset at 00:00 UTC.

## Development

```sh
cargo test --workspace
cargo clippy --all-targets
cargo fmt --all
```

Tests need no API keys or network: the adapters are tested against local fake
servers, and `tn_llm::mock::MockBackend` and `tn_sim::ScriptedMind` stand in for
real models.

Note: this repository uses Git's SHA-256 object format. Clone it normally; a
repository created with plain `git init` cannot push to it.
