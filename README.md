# Torment Nexus

An LLM-powered storytelling engine: many agents in a shared, MUD-like world,
each seeing only its own perspective, with every event recorded so the story
can be read from any character's point of view, browsed behind the scenes, and
branched.

- [docs/design.md](docs/design.md): system architecture
- [docs/roadmap.md](docs/roadmap.md): phases and the first milestone

## Status

Phase 0 (the skeleton) is in place. There is no simulation yet.

| Crate | What it does |
| --- | --- |
| `tn-core` | Ids, events, state ops and the state fold, perception records, world time |
| `tn-store` | SQLite akashic record: append-only events, branches and forks, snapshots, perspectives, the LLM call log |
| `tn-llm` | Provider-neutral requests, Anthropic and OpenAI-compatible adapters, the metered gateway (budgets, rate limits, retries, logging) |
| `tn-sim` | The `Mind` trait and a scripted mind for tests |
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
```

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
