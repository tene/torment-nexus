# World file format

A world file is TOML. It describes the starting state of a world: places, the
ways between them, things, characters, in-world message channels, and watchers
that end a scenario. `tn import FILE` (or the web UI's import button) checks it
and writes it as the first event of a new world. [worlds/amulet.toml](../worlds/amulet.toml)
is a complete example.

The world generator reads this file as its instructions, so keep it accurate.

## Ids and references

Every location, exit, item, character and channel has an `id`: lower case
letters, digits and underscores (`village_square`, `iron_key`). Ids must be
unique across the whole file. Fields such as `in`, `from`, `to`, `members` and
`knows` refer to other entries by id. Entries can be listed in any order,
except that an item must come after the item it sits inside.

Descriptions are plain prose. Multi-line strings (`"""..."""`) may be hard
wrapped; lines are joined back into paragraphs, and a blank line starts a new
paragraph.

## `[world]` (required)

| Field | Meaning |
| --- | --- |
| `name` | The world's name. Required. |
| `start_secs` | World time when the story starts, in seconds since the world epoch (day 1 at 00:00). `28800` is day 1, 08:00. Default 0. |
| `rules` | How the world works: genre, technology or magic, what ordinary people can and can't do. The referee rules by it and characters are told it. |
| `tone` | The content profile: tone, and how explicit violence and other content may be. Used by the referee and the narrator. |
| `improvise` | How freely the referee may bring unlisted objects into being when someone reaches for them: `"strict"` (never), `"mundane"` (everyday objects that plausibly belong, nothing valuable or important; the default), or `"free"` (anything plausible). |
| `summons` | How many summoned people one character may have at once (default 0: nobody can summon). When it's above 0, someone whose power, technology or authority really lets them call a person into being (a summoning spell, a holodeck, a cloning vat) can do it, and the referee decides whether they can. Each summoned person becomes a real character with their own mind, who may serve their summoner, fade after a time, or vanish on leaving the place they were made in. See character props below. |
| `listens` | Something that hears speech everywhere and may act on it: `"the ship's computer, which obeys spoken commands from the crew"`. See "Speaking to the world" below. |
| `ruleset` | The mechanics the referee rules by: `"narrative"` (prose rulings, a d20 with bands when a roll is called for; the default), `"d20"` (d20 + modifier against a difficulty class), or `"pbta"` (2d6 + stat: 10+, 7-9, 6-). Anything more specific goes in `[[rulebook]]`. |
| `dice` | When the referee rolls: `"never"`, `"discretion"` (when an outcome is genuinely uncertain; the default) or `"contested"` (every opposed or uncertain attempt). Rolls are recorded in the log, and the referee must honour them. |
| `chooser` | Who makes development choices: `"agent"` (the character's own mind; the default), `"human"` (you, on the Progress and choices page), or `"agent_proposes"` (the mind picks and explains, you confirm or change it). A choice or a character's `chooser` prop can override it. |
| `levels`, `level_up` | XP needed for each level after the first (`[100, 300, 600]`), and a `[[choice]]` id offered on each level gained. Characters' `level` prop follows their `xp`. |
| `review` | Which rulings deserve a second, more careful look: `"any use of magic; anything that grants lasting power"`. The referee hands matching attempts to the `review` model (set in `torment.toml`), which rules from scratch with the same tools and more research steps. The log notes each escalation. |
| `[[world.wiki]]` | Reference wikis the referee may consult: `id`, `name`, `api` (the MediaWiki `api.php` URL, https only) and optionally `about`. The referee gets `wiki_search` and `wiki_page`, limited to these sites; pages are cached in the database. See below. |
| `faction_hours` | Hours of world time between faction turns (default 24). See `[[faction]]`. |
| `director` | The story director's intensity: `"off"` (the default), `"light"` (a look every 8 world hours, at most one action), `"medium"` (every 3 hours, two) or `"heavy"` (every hour, three). See below. |
| `[world.time_travel]` | Who goes back in time instead of dying, and who can make save points. See below. |
| `weather` | Kinds of weather outdoor places cycle through, a new one every six hours: `["clear", "overcast", "light rain", "fog"]`. Leave it out for no weather. |
| `needs` | Whether characters grow hungry and tired as time passes (default `true`). Injuries heal either way. See character props below. |
| `catalogs` | Catalog files to load, relative to the world file: `["catalogs/powers.toml"]`. See `[[entry]]`. Only `tn import` reads files; the definition stored with the world includes their entries. |

```toml
[world]
name = "Scadrial"
review = "any use of Allomancy or Feruchemy"

[[world.wiki]]
id = "coppermind"
name = "Coppermind"
api = "https://coppermind.net/w/api.php"
about = "The Cosmere wiki: magic systems, people and places."
```

### Speaking to the world

Speech normally reaches only the people who hear it. Words go to the referee
too, who rules how (or whether) anything answers, when:

- a place listens: its `listens` prop is `true` or says what listens and what
  it does (`listens = "the holodeck computer, which runs programs on spoken
  command"`);
- a thing there listens, by the same prop (a password door, a voice-locked
  safe, a magic mirror);
- `[world] listens` is set, for something that hears everywhere (a ship's
  computer, an attentive god);
- someone speaks to a thing (`to` names it), or to `"world"`, which works even
  where nothing is known to listen.

Words addressed to a person are conversation, and only reach a listener
when spoken to it. Whispers reach listeners only when spoken to them. The referee can make
something start listening during the story (`listens` set by a ruling).
When nothing answers, the speaker notices nothing beyond their own words.

### The director

With `director` set, a story-planning model (the `director` role in
`torment.toml`, or the narrator's) looks at the whole world every so often:
everyone's situation, goals and quests, what happened lately, factions' plans,
and whose stories have been read. It nudges with the same levers you have:
an event at a place that everyone there perceives (a storm, a knock at the
door), a whisper to a character, a new character whose goals cut across
others', a quest from the world file, or a new goal. It keeps private notes
between looks. Everything it does is logged as a Meta event from the
director, so you can tell what was planned from what emerged.

### Time travel

```toml
[world.time_travel]
on_death = "start"    # "start" (the default), "last_save" or "off"
who = ["maren"]       # character ids; empty or left out means every character in the file
saves = 2             # save points each traveller can hold (0: none)
max_returns = 5       # optional: after this many returns, death is final
keep_places = true    # keep places explored in the abandoned timeline (default true)
keep_progress = false # keep XP, perks, skills, quests and sheet across a return
```

The referee marks a death by setting `dead = true` on the character. A
character who dies and isn't a traveller stops acting (others see them as
dead). A traveller goes back instead: to the start of the story (or the moment
they entered it, if they were built), or with `on_death = "last_save"` to
their latest save point. A traveller with `saves` gets two more tools:
`save_point` fixes the current moment (when all are used, the oldest is
forgotten) and `return_to_save` goes back to one on purpose.

Going back forks the world at that moment and the run carries on in the new
branch; the old one is paused, with a note pointing to where the story went,
and is still there to read or fork. The traveller keeps their save points,
their count of returns and memories of the abandoned timeline (they're told
what happened, and their durable memories carry over); everyone else starts
fresh. With `keep_places`, every place, region, way and resident the
worldbuilder and cartographer made in the abandoned timeline is rebuilt in
the new one, with its lore: those places were always there, just not yet
visited.

## `[[region]]`

An area places belong to: a village, a forest, a city ward, a whole country.
Regions nest. When the world grows (see unexplored exits below), the
worldbuilder reads the summaries of the regions around a new place, so a good
summary keeps new places consistent with the old.

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. |
| `summary` | Geography, climate, people, notable places, dangers, the feel of the area. |
| `in` | The id of the larger region it is part of. |

## `[[location]]`

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. |
| `description` | What anyone there sees: layout, fixed scenery, notable features, and which way the exits lie. Required. |
| `region` | The id of the region it belongs to. |
| `x`, `y` | Optional position in metres east and north. Places without them are laid out from their exits' directions and travel times, so they are rarely needed. |
| `outdoors` | `true` for a place under the open sky: bright by day (07:00 to 19:00), dim at twilight, dark at night, and showing the weather. |
| `spots` | Named spots within the place, as phrases: `["at the bar", "by the hearth", "in the corner booth"]`. Characters and items can start at one with `spot` (see below), and an exit can have a `spot` prop saying where it opens. To touch, grab, strike or hand something to someone you must be at their spot (the `approach` action moves you; taking or giving something crosses over by itself), and someone at the same spot as a whisperer catches the words. A spot someone approaches that isn't listed is added to the list (in a `strict` world the referee first decides whether it's there). An exit's `spot` is where people arrive through it. Leave it out where it doesn't matter. |
| `light` | `"bright"`, `"dim"` or `"dark"` at every hour: a windowless cellar or cave is `"dark"`. Leave it out for a lit indoor place. |
| `props` | Optional table of extra properties. |

## `[[exit]]`

A one-way connection from one location to another, usually with its reverse.

| Field | Meaning |
| --- | --- |
| `id` | Required. With `back`, the reverse exit gets the id `<id>_back`. |
| `from`, `to` | Location ids. `from` is required; leave out `to` for an unexplored exit. |
| `hint` | For an unexplored exit: what seems to lie that way, as a traveller would guess it ("a muddy track toward the hills"). |
| `name` | What it is called from `from`: "the tavern door", "a narrow path up the cliff". Required. |
| `direction` | Shown with the name: a compass direction, "up", "down", "through the arch". |
| `description` | Optional. |
| `travel_secs` | Seconds to walk through. Default 10. A street door is 10, a village path 60-300, a road between villages thousands. |
| `back`, `back_direction` | Also create the reverse exit from `to` back to `from`, with this name and direction. Almost every exit should have one. |
| `through` | What someone watching or listening at the exit perceives of the far side: `"open"` (sight and sound: an archway, a curtain to peek around, a window), `"sound"` (a screen, a thin partition), `"muffled"` (a closed door, a wall) or `"none"`. Leave it out for the usual: open for a short open way, muffled when `closed = true`, nothing for anything over 30 seconds' travel. Applies both ways. |
| `props` | `locked = true` blocks passage until someone unlocks it; `key = "<item id>"` names the key that opens it; `hidden = true` keeps it out of sight (not listed, and nobody can take it) until found: the referee reveals it to whoever finds it, and anyone who sees someone use it learns of it. The reverse exit made by `back` is hidden too. |

### Unexplored exits

An exit with a `hint` and no `to` leads somewhere that doesn't exist yet. The
first time someone goes through, the place beyond is made to fit: its
position follows from the exit's direction and travel time, and the
worldbuilder sees the regions, the places nearby, other unexplored exits
pointing the same way (so two paths toward the same hill can meet at one
place), and established facts about the area. The new place gets its own
description, things, people and further unexplored exits, so the world keeps
growing as characters explore. An unexplored exit can't have `back`; the way
back is made with the place.

The worldbuilder can also link a new place to existing places nearby, and
every third place built, a cartographer pass looks for places close together
on the map with no way between them (or only a long way round) and adds the
ways that plausibly exist: a gap in a hedge, a footpath, a ford. Anyone
standing where a new way appears notices it. Each pair the cartographer has
considered is listed in a `surveyed` prop on both places, so it isn't asked
about again; clear that prop to have a pair looked at afresh.

The worldbuilder writes lasting facts about what it makes. When it builds a
place it reads the latest facts about the area plus the facts from anywhere
in the world most related to where it is building (by embedding when an
`embedding` role is configured, otherwise by shared words). Once eight new
facts are about a region, its `summary` is rewritten to include them (the
`summarize` role if set, otherwise the worldbuilder's model), so summaries
written in the world file grow with the world. The place beyond an
unexplored exit starts being built as soon as someone sets off along it.

## `[[item]]`

Anything portable or interactive that matters: tools, keys, letters,
containers, valuables, furniture worth searching.

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. The name reads naturally in a sentence: "an iron key", "a sealed letter". |
| `description` | Required. |
| `in` | Where it is: a location, a character (they carry it), or a container item. Required. |
| `spot` | Where in its location it lies, from that location's `spots`: `"behind the bar"`. Only for an item whose `in` is a location. |
| `props` | See below. |

Item props:

- `container = true`: other items can be inside it. With `closed = true` its
  contents can't be seen or reached until it is opened; with `locked = true` it
  must be unlocked first, and `key = "<item id>"` names the key.
- `hidden = true`: nobody notices it until a search or a ruling reveals it.
- `fixed = true`: it can't be picked up (a well, an altar, a bolted strongbox).
- `channel = "<channel id>"`: whoever carries it can use that channel (a
  sending stone, a radio).
- `disguise = "<a look>"`: when worn, the wearer appears as this ("a hooded
  stranger") and nobody recognizes them.
- `makes_invisible = true`: when worn, the wearer is invisible (a ring, a
  cloak). Taking it off ends it.
- `sees_invisible = true`: when worn, the wearer sees invisible people (a
  monocle, a charm).
- `lit = true`: it gives light (a lantern, a torch, a hearth fire). Anything
  lit in a dark place, carried or not, makes it dim enough to see by, and
  whoever carries it can be seen in the dark.
- `sees_in_dark = true`: when worn, the wearer sees in the dark (goggles, an
  amulet).

Fixed scenery that is only looked at can stay in the location's description;
the referee can describe it, and under `improvise = "mundane"` can bring
everyday objects into being when someone reaches for them.

## `[[character]]`

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. |
| `in` | Starting location id. Required, unless the character has a `build`. |
| `spot` | Where in that location they start, from its `spots`: `"by the hearth"`. |
| `description` | What others see: build, clothes, manner. Its first clause is how strangers see them, so start with a short look: "A wiry woman in a travel-stained green cloak, ...". Required. |
| `looks` | Optional short look for strangers, overriding the first clause of the description. |
| `sheet` | Who they are and what they can do: background, personality, skills, limits, what they carry and why. Only their own mind sees it. |
| `goals` | What they want, in the second person ("You want..."). Only their own mind sees it. Conflicting and overlapping goals make stories. |
| `knows` | Ids of characters they already know by name. Everyone else is a stranger until introduced. Villagers know each other; newcomers know nobody. |
| `mind` | `"player"` (the default: a main character with private notes and memory), `"npc"` (a lighter supporting character), or `"none"` (never acts on their own). |
| `model` | Optional model profile from `torment.toml`, overriding the default for this character. |
| `build` | Create this character from catalogs before they enter the story: `{ points = 20, sections = ["drawbacks", "powers", "perks"] }`. See below. |
| `props` | Optional extra properties; see below. |

### Building a character

A character with a `build` waits outside the world while their author makes
each section, in order. Each section is a `[[choice]]`. Budget sections share
the build's `points` (the section's own `budget` is ignored): drawbacks with a
negative cost add to the pool, and points not spent carry over, so put
drawbacks first. Later sections see what earlier ones picked. Only options the
character could take are offered (requirements met, nothing excluded).

The author is the `chooser`: by default the character's own mind, asked out of
character as their author; with `"human"` you make each section on the
Progress and choices page, and the run pauses ("waiting for you to make a
choice") until nobody else can act. When every section is made, the character
enters the story: at `in` if given, otherwise where the worldbuilder places
them, consistent with their picks, with a line for their sheet about their
starting situation (a cover identity, ties, what they know). Without a
worldbuilder model they start at the first location.

Character props:

- `hidden = true`: they are in a hiding place, and nobody sees them. Speaking
  aloud, acting openly or leaving ends it; a whisper doesn't. Others can find
  them by searching.
- `invisible = true`: nobody sees them, wherever they go. Others still hear
  their voice and footsteps.
- `revealed_to = ["<character id>", ...]`: these people see them anyway.
- `sees_invisible = true`: they see invisible people.
- `sees_in_dark = true`: they see in the dark (a cat, a dwarf).
- `injury`: 0 unhurt, 1 bruised, 2 wounded, 3 badly wounded, 4 dying, with
  `wounds = "a cut across the forearm"` saying what. Levels 1 to 3 heal by one
  each day; the referee decides whether the dying die.
- `hunger` (0 fed to 3 starving) and `fatigue` (0 rested to 3 about to
  collapse): they rise as time passes (hunger every eight hours, fatigue every
  ten) when `[world] needs` is on, and the referee resets them for a meal or
  sleep.
- `asleep = true`: they are asleep. Sleepers notice only what would wake them
  (their name, a shout, a touch) and wake on their own when rested.

The character's own mind is told how their body feels, and others see
whether someone is asleep, wounded or dying.

- `conditions`: temporary states such as drunk, drugged, hypnotized or under
  someone's power, by name. Each has an `effect` (what it does to them,
  which they feel every turn and the referee weighs), optional `looks` (how
  others see it at a glance), and how it ends: `until` (a world time such as
  `"day 1, 22:00"`), `ends_when` (any of `{ apart_from = "<character>" }`,
  `{ entity = "<id>", not_within = "<id>" }`, `{ entity = "<id>", within =
  "<id>" }`, `{ at = "<place>" }`; `entity` defaults to the character), or
  neither, so only a ruling lifts it. `ends_text` is what they notice when it
  ends. Usually the referee adds and lifts conditions as the story goes, but a
  character can start with one:
  `conditions = { "under the Mesmer's suggestion" = { effect = "you must guard
  the vault door", until = "day 1, 22:00", ends_when = [{ apart_from =
  "mesmer" }] } }`.
- `summoned_by`, `serves`, `summoned_until`, `bound_to`: set on someone
  summoned: who called them, whom they obey, the world time in milliseconds
  when they fade away, and the place they vanish on leaving. What they carry
  falls where they stood. The referee dismisses one early by setting
  `summoned_until = 0`.
- `feelings`: how they feel about others, by character id:
  `{ tobin = { score = -1, why = "waters the ale" } }`, from -3 (hatred)
  through 0 (neutral) to +3 (devoted). Usually left out: each character's own
  mind records feelings as the story gives them reason (the `regard` tool),
  sees them every turn, and the referee sees how the people in a scene feel
  about each other when ruling on persuasion, deals and lies.

All of these can change during a story: characters can try to hide, the
referee rules on searches, spells and noises, and watchers can reveal someone
when a condition is met.

## `[[faction]]`

A group that acts offscreen on its own clock (design §12.1): a guild, a gang,
a court. Each turn it reads what its members perceived since its last turn,
updates its private plan, and acts: up to three offscreen events (facts at a
place or region, such as "the Guild raised the bridge toll", which the referee
and the worldbuilder see when someone gets there), word to its members (they
receive it as a message), and now and then a new person on the road for
players to meet. Turns use the `faction` role (or the worldbuilder's model).

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. |
| `description` | What it is. |
| `goals` | What it wants. |
| `resources` | What it has to work with; it can change as it acts. |
| `relationships` | How it stands with others. |
| `plan` | Its private plan to start with. |
| `members` | Character ids. What they perceive reaches the faction as reports, and they get its word. |
| `every_hours` | Hours of world time between its turns; `[world] faction_hours` (24) otherwise. Its first turn comes at the start of the first run. |

## `[[channel]]`

An in-world way to send messages that reaches members wherever they are: a
letter thread, a pair of sending stones, a gossip board.

| Field | Meaning |
| --- | --- |
| `id`, `name` | Required. The name reads naturally after "send to": "the Guild's sending stones". |
| `description` | How it works, shown to those who can use it. |
| `members` | Character ids who can always use it. Anyone carrying an item with `channel = "<id>"` can use it too, so access passes with the item. |

## `[[watcher]]`

A standing check on the story, with effects: ending the scenario, changing a
property, or rewarding whoever earned it.

| Field | Meaning |
| --- | --- |
| `id`, `description` | Required. The description is shown when it fires, and is the achievement's or objective's name. |
| `when` | Conditions that must all hold: `{ entity = "<id>", at = "<location id>" }` (the entity is in that location, carried or not), or `{ entity = "<id>", within = "<id>" }` (the entity is inside that location, character or container, at any depth). |
| `judge` | A question for a judge model about what someone did: `"Did they spare an enemy they had beaten?"`. Use it for things code can't check. Needs `who`. |
| `who` | Whose deeds count: a character id, or `"any"` (each character on their own; only with `judge`). |
| `at` | With `judge`: only deeds at this location count. |
| `effect` | `"end_scenario"`, `"set_prop"` or `"reward"`. Without it: `"reward"` if the watcher gives anything or has a judge, otherwise `"end_scenario"`. |
| `set` | For `set_prop`: `{ entity = "<id>", key = "<prop>", value = <value> }`, set once when the conditions first hold. Without `value` the property is removed. For example, reveal a stowaway when someone enters the hold: `when = [{ entity = "captain", at = "hold" }]`, `set = { entity = "stowaway", key = "hidden", value = false }`. |
| `xp` | XP for the earner (their `xp` prop). |
| `sheet` | Text added to the earner's sheet: a new ability, a perk, a scar. The referee sees it from then on. |
| `give` | An item id handed to the earner. |
| `achievement` | `true` to list the description among the earner's `achievements`. |
| `offer` | A quest id offered to the earner. |
| `notify`, `message` | Characters told, wherever they are, and what they're told (by default, who did what). |
| `choose` | A `[[choice]]` id offered to the earner. |

A reward fires once per character: who earned what is kept in their `earned`
prop, so it survives restarts and branches. The earner is `who`, or the
character a `when` condition is about. A `set_prop` watcher fires once per run,
and doesn't end anything.

Judging is batched: deeds by characters some judged watcher could apply to are
collected and sent to the `judge` role (or the `summarize` or referee model)
every few beats and when a run stops. Nothing is sent when no judged watcher
applies.

Characters are told what they earn as a voice from outside the story ("You
earned 50 XP for: Spared a beaten enemy."), and see their quests and XP on
every turn.

## `[[schedule]]`

A change the world makes by itself: a ship docking at a set time, a shop
opening every dawn, a guard's shift changing, a bridge collapsing once the
flood reaches it.

| Field | Meaning |
| --- | --- |
| `id` | Required. |
| `description` | What happens, for the log. |
| `at` | Once, at this world time: `"day 2, 14:00"`, or `"14:00"` for day 1. A time before the world starts never fires. |
| `daily` | Every day at this time: `"06:00"`. |
| `when` | Conditions as for a watcher, which must all hold. Alone, the schedule fires once, when they first do; with `at` or `daily`, it fires only if they hold at that time. |
| `set` | Properties to set: `[{ entity = "bakery", key = "open", value = true }]`. Without `value` the property is removed. |
| `link` | Exits to point somewhere else: `[{ exit = "outer_door", to = "station" }]`, or `hint` instead of `to` for somewhere not yet made ("a smugglers' dock"). |
| `move` | People or things to move: `[{ entity = "cart", to = "market" }]`. |
| `announce` | What people at a place perceive: `[{ at = "airlock", text = "The docking clamps engage with a clang." }]`. |
| `tell` | A nudge in a character's own head, which wakes them: `[{ who = "baker", text = "Dawn: time to open the shop." }]`. |

Use `at` or `daily`, not both, and at least one of `at`, `daily` and `when`.
For example, an airlock that opens onto vacuum until the ship docks:

```toml
[[exit]]
id = "outer_door"
from = "airlock"
to = "space"
name = "the outer airlock door"

[[schedule]]
id = "docking"
description = "The ship docks with Halden Station."
at = "day 1, 20:00"
link = [{ exit = "outer_door", to = "station" }]
announce = [{ at = "airlock", text = "The docking clamps engage with a clang." }]
```

Separately, the referee can rule that something will happen later ("in ten
minutes the door slams shut"), with changes to the world that happen then.

## `[[quest]]`

Objectives that are watchers, and a reward for completing them all.

| Field | Meaning |
| --- | --- |
| `id`, `title`, `description` | Required. |
| `objectives` | Watcher ids. Each must fire for the quest's holder. |
| `for` | Characters who have the quest from the start. A watcher's `offer` gives it to someone later. |
| `xp`, `sheet`, `give` | The reward for completing it, as for watchers. |

```toml
[[watcher]]
id = "mercy"
description = "Spared a beaten enemy"
who = "any"
judge = "Did they spare an enemy they had beaten?"
xp = 50
achievement = true

[[quest]]
id = "road_warden"
title = "Road Warden"
description = "Keep the road safe, without needless blood."
for = ["ivy"]
objectives = ["mercy"]
xp = 100
sheet = "Road Warden: travellers on this road trust you."
```

A character's progress is ordinary state on them (`quests`, `xp`,
`achievements`), visible in the inspector and editable there.

## `[[choice]]`

A development choice (a perk, skill points, a power), offered by a watcher's
`choose` or on levelling up. It waits on the character until it's made; their
mind sees it every turn with a `choose` tool and can act meanwhile. Picks are
checked in code, and a bad pick comes back to the mind with the reason.

| Field | Meaning |
| --- | --- |
| `id`, `prompt` | Required. The prompt is what the chooser reads: "You have reached a new level. Choose one perk." |
| `pick` | Pick this many options (1 if nothing else is set). |
| `points` | Instead, spread this many points among the options, each up to its `max`. They go in the character's `skills`. |
| `budget` | Instead, pick any options whose `cost` totals at most this; drawbacks with a negative cost add points. |
| `[[choice.option]]` | The options: `id`, `name`, `description`, and optionally `sheet` (what goes on the sheet; the description otherwise), `cost` (default 1), `max`, `requires` (option ids the character must have, or `"level>=3"`, `"xp>=500"`) and `excludes` (option ids it can't be taken with, either way round). |
| `generate`, `about` | Have a model propose this many more options, grounded in what the character has actually done, of the kind `about` describes ("a thief's perk"). |
| `takes_minutes` | An in-character choice (training, meditation) takes this long in the world; otherwise it takes no time. |
| `chooser` | Overrides the world's `chooser` for this choice. |
| `from`, `tags` | Also offer the catalog entries in this category (`"perk"`), only those with one of these `tags` if given. |

Picked options go on the sheet and in the character's `perks`, so the referee
sees them and later `requires` and `excludes` can refer to them. Each choice
made is kept in `chosen`, with who made it and why.

```toml
[world]
levels = [100, 300, 600]
level_up = "perk"

[[choice]]
id = "perk"
prompt = "You have reached a new level. Choose one perk."
generate = 2
about = "a perk that grows out of how they have been fighting"

[[choice.option]]
id = "fire-affinity"
name = "Fire Affinity"
description = "Resistant to heat; fire spells cost half."
excludes = ["frost-affinity"]
```

## `[[entry]]`: catalogs

A catalog is anything pickable: powers, perks, skills, spells, drawbacks,
missions. Entries go in the world file as `[[entry]]` tables or in catalog
files listed in `[world] catalogs`, which hold only `[[entry]]` tables. An
entry has the fields of a `[[choice.option]]`, plus:

| Field | Meaning |
| --- | --- |
| `category` | What kind of thing it is; a choice's `from` offers one category. |
| `tags` | Labels a choice can filter on. |
| `rules` | Rules text the referee uses for whoever has it ("Flies at running speed, an hour a day at most."). |
| `quest` | A `[[quest]]` id it gives (a mission). |
| `give` | An `[[item]]` id handed to whoever picks it. |

```toml
[[entry]]
id = "fire-affinity"
name = "Fire Affinity"
category = "perk"
cost = 2
requires = ["level>=3"]
excludes = ["frost-affinity"]
description = "Fire bends to you."
sheet = "Fire Affinity: resistant to heat; fire spells cost you half."
rules = "Ordinary flames don't burn them; their fire spells take half the effort."
```

The engine provides the format; catalogs themselves come from you. A
choose-your-own-adventure character sheet maps onto it: one category per
section, drawbacks with negative costs, missions as entries that give quests.

## `[[rulebook]]`

Rules documents the referee follows: a magic system, a combat procedure,
house rules. Markdown; split at headings and paragraphs into passages. The
passages most relevant to each set of attempts are shown to the referee, and it
can search for more. Ruling against the rules it is shown is a mistake.

| Field | Meaning |
| --- | --- |
| `id` | Unique id. |
| `title` | Shown with every passage, e.g. "Metal magic". |
| `text` | The rules, in Markdown. `##` headings name the passages under them. |

```toml
[[rulebook]]
id = "metals"
title = "Metal magic"
text = """
Some people can burn metals they have swallowed for power.

## Iron
Burning iron lets you pull on nearby metal toward your centre of mass.
"""
```

When the referee settles a general question (can iron pull on metal inside
someone's body?), it records a precedent. Later rulings are shown the most
similar precedents and can search the rest, so the magic system stays
consistent over a long story.

## A good scenario

- 4 to 10 locations forming a connected map (some loops are good), with
  descriptions that mention what lies in each direction.
- For a world meant to be explored, regions with good summaries and a few
  unexplored exits with evocative hints leading off the edges of the map.
- 2 to 4 player characters whose goals overlap or conflict, plus a few NPCs who
  belong to the place and have their own small wants.
- A few items that matter to the goals (a key, a letter, a hidden stash), some
  of them locked, hidden or carried by someone.
- At least one watcher for the scenario's main outcome.
- Secrets that can be found: a hidden stowaway, an invisible spy, a trapdoor
  under the rug.
