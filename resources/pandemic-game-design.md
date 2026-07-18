# Pandemic Game Engine — Design Document

**Repo:** `pandemic-game`
**Status:** Draft
**Scope:** Core rules engine only. No UI, no networking, no ML.

---

## 1. Overview

`pandemic-game` is a pure Go implementation of the board game Pandemic's
rules engine. It owns game state and enforces legality of every action. It
is consumed by:

- `pandemic-ui` — a client that renders state and sends player actions
- a future `pandemic-ml` — a Python client that trains/runs an agent against
  the engine

Neither consumer talks to the other directly. Both talk to this engine
through the same interface, so the rules only exist in one place.

```
pandemic-ui  ─┐
               ├──►  pandemic-game (engine)
pandemic-ml  ─┘
```

How consumers reach the engine (in-process import vs. a future gRPC
service) is an implementation detail addressed in §10. The design below is
written so that boundary can be added later without reshaping the engine.

---

## 2. Goals

- Correct implementation of Pandemic's rules, including the fiddly parts:
  outbreak chaining, epidemic card effects (infection rate increase, deck
  restack, intensify), and role special abilities.
- **Deterministic** — every game is fully reproducible from a seed.
- **State is data, not behavior** — `GameState` is a plain serializable
  struct; all rule logic lives in engine functions that operate on it.
- **Legality is enumerable** — the engine can tell any caller "here are the
  valid moves right now," not just accept-or-reject a proposed move.

### Non-Goals (for this pass)

- UI rendering, networking/RPC layer, persistence/save-files
- Full 48-city board data and all 7 roles' abilities (stubbed with a couple
  of examples + extension points; filled in as a follow-up pass)
- Any ML/search code — the engine just needs to be a good citizen for a
  future agent, not contain one

---

## 3. Package Layout

```
pandemic-game/
├── go.mod
├── engine/              # core rules, no exported mutable globals
│   ├── board.go         # City, Board, adjacency, regions
│   ├── player.go        # Player, Role, hand, RoleAbility hooks
│   ├── disease.go       # Disease, cube pools, cure state
│   ├── card.go          # Card, CardType (city/epidemic/event), EventType
│   ├── deck.go          # PlayerDeck, InfectionDeck, Epidemic handling
│   ├── state.go         # GameState (the single source of truth)
│   ├── setup.go         # Setup(): initial deal, board infection, epidemic interleave
│   ├── action.go        # Action types + legality checks (GetLegalMoves)
│   ├── event.go         # GetPlayableEvents + event resolution
│   ├── turn.go          # turn loop: actions -> draw -> infect
│   ├── rng.go           # seeded randomness, injected everywhere
│   └── outcome.go       # win/loss condition checks
├── engine_test/         # table-driven tests, one file per rule area
│   ├── outbreak_test.go
│   ├── epidemic_test.go
│   ├── legalmoves_test.go
│   ├── roles_test.go    # per-role hook behavior, incl. Dispatcher/Medic cross-player cases
│   └── ...
└── data/                # stubbed board/role data, extension point
    ├── cities.go
    └── roles.go
```

`engine/` has zero imports outside the Go standard library. Nothing in it
knows about JSON transport, gRPC, or a UI — serialization comes from struct
tags on the data types, not from separate DTOs, per §10.

---

## 4. Core Domain Model

### 4.1 Board & Cities

```go
type CityID string

type City struct {
    ID       CityID
    Name     string
    Region   Color          // city's "home" disease color
    Adjacent []CityID
}

type Board struct {
    Cities map[CityID]*City
}
```

Only a handful of cities (e.g. Atlanta, Chicago, Miami, Sao Paulo) are
populated initially, enough to exercise adjacency/flight logic in tests.
Full board data is a follow-up data-entry pass in `data/cities.go`.

### 4.2 Players & Roles

```go
type Role string // e.g. Medic, Scientist, Dispatcher, ...

type Player struct {
    ID          PlayerID
    Role        Role
    Location    CityID
    Hand        []Card
    StoredEvent *Card // Contingency Planner only; nil for everyone else
}
```

Role special abilities are modeled as hooks, not scattered `if role == X`
conditionals — but the rulebook makes clear one hook point isn't enough.
Roles fall into two different categories that need different hook types:

- **Action-time hooks** — change what an action costs or how it's
  performed. Scientist (4 cards to cure instead of 5), Operations Expert
  (build without discarding; once/turn move-by-discarding-any-card), and
  Researcher (Share Knowledge with a non-matching card) all fit here: they
  change `GetLegalMoves` output and/or `ApplyAction` behavior for one
  action type.
- **Resolution-time hooks** — change what happens *outside* the acting
  player's own actions, during infection/outbreak resolution. Medic
  ("automatically removes all cubes of a cured disease from a city, simply
  by entering it or being there... does not take an action" — and this can
  fire on **another player's turn** if he's moved by the Dispatcher or the
  Airlift event) and Quarantine Specialist (suppresses cube placement and
  outbreaks in her city and all adjacent cities) both hook `InfectCities`
  and `ResolveOutbreak`, not just the action layer.

So `RoleAbility` needs at least two hook surfaces (e.g.
`ModifyLegalMoves`/`OnAction` and `OnInfectCity`/`OnOutbreak`), not one.
Two roles also need state or a mechanism beyond what's modeled elsewhere:

- **Dispatcher** moves *another player's pawn* as one of his own actions.
  `Action.PlayerID` (who spends the action) and the pawn actually being
  moved are different players here — see §5 for the resulting field.
- **Contingency Planner** parks one Event card outside his hand
  (`Player.StoredEvent` above) and can pull it from *anywhere* in the
  discard pile, not just the top — so `PlayerDeck.DiscardPile` needs
  random-access removal, not just stack push/pop (§4.5).

Only Medic and Scientist are implemented initially as worked examples for
each hook category; the rest are stubbed with a `TODO` and the shared
`RoleAbility` interface so they slot in the same way.

### 4.3 Diseases & Cubes

```go
type Color string // Blue, Yellow, Black, Red

type DiseaseState struct {
    CubesRemaining map[Color]int
    Cured          map[Color]bool
    Eradicated     map[Color]bool
}
```

Cube supply is tracked explicitly — running out of a color's cubes is a
loss condition, not just a board-visual constraint.

### 4.4 Cards

```go
type CardType string

const (
    CardCity     CardType = "city"
    CardEpidemic CardType = "epidemic"
    CardEvent    CardType = "event"
)

type Card struct {
    Type  CardType
    City  CityID    // set when Type == CardCity
    Event EventType // set when Type == CardEvent
}
```

City, Epidemic, and Event cards all live in the same 59-card Player Deck
and are dealt/drawn/discarded through the same pile — hence one `Card`
type with a `Type` tag rather than three separate slices.

### 4.5 Decks

```go
type PlayerDeck struct {
    DrawPile    []Card   // includes Epidemic cards shuffled in at setup
    DiscardPile []Card
}

type InfectionDeck struct {
    DrawPile    []CityID
    DiscardPile []CityID
}
```

Epidemic handling (increase infection rate, draw from bottom of infection
deck, infect, then shuffle infection discard pile back on top) lives in
`deck.go` as a single `ApplyEpidemic(state, rng)` function so it's unit
testable in isolation from the rest of the turn loop. **Resolved Epidemic
cards are removed from the game, not moved to `DiscardPile`** — the
rulebook is explicit ("remove them from the game... do not draw
replacement cards for them"), and it's an easy card-flow bug to introduce
since every other consumed card *does* go to a discard pile.

`DiscardPile` needs a remove-from-middle operation, not just
append/pop-last: the Contingency Planner can take "an Event card from
anywhere in the Player Discard Pile" (§4.2), not only the most recently
discarded one.

Deck setup (dealing initial hands per player count, interleaving 4/5/6
Epidemic cards into equal-ish piles per the chosen difficulty, stacking
smaller piles on the bottom) is nontrivial enough to warrant its own
`Setup(numPlayers int, epidemicCount int, seed int64) *GameState` in a new
`setup.go` — see §3.

### 4.6 GameState

```go
type GameState struct {
    Board            *Board
    Players          []Player
    ActivePlayer     int
    Diseases         map[Color]*DiseaseState
    PlayerDeck       PlayerDeck
    InfectionDeck    InfectionDeck
    InfectionRate    int       // index into [2,2,2,3,3,4,4]
    OutbreakCounter  int
    ResearchStations map[CityID]bool // capped at 6 — see note below
    ActionsRemaining int       // 0-4; turn ends at 0 or on ActionPass
    Turn             int
    Seed             int64
}
```

This struct is the entire game — nothing relevant to gameplay lives outside
it. That's what makes save/replay/serialization (§10) trivial: serialize
`GameState`, you have the whole game.

`ResearchStations` is capped at 6 total on the board (the physical
component limit is a real rule, not just a supply flavor detail): once all
6 are placed, building a new one requires picking an existing station to
relocate. `GetLegalMoves` needs to detect the at-cap case and the
`ActionBuildStation` legal moves it generates need to carry which station
would be removed — see the `Action` field added in §5.

---

## 5. Action Model

```go
type ActionType string

const (
    ActionDrive          ActionType = "drive"
    ActionDirectFlight   ActionType = "direct_flight"
    ActionCharterFlight  ActionType = "charter_flight"
    ActionShuttleFlight  ActionType = "shuttle_flight"
    ActionBuildStation   ActionType = "build_station"
    ActionTreatDisease   ActionType = "treat_disease"
    ActionShareKnowledge ActionType = "share_knowledge"
    ActionDiscoverCure   ActionType = "discover_cure"
    ActionSpecial        ActionType = "special" // role-specific
    ActionPass           ActionType = "pass"
)

type Action struct {
    Type          ActionType
    PlayerID      PlayerID // whose action budget this spends (the actor)
    SubjectPlayer PlayerID // whose pawn/hand is affected, if different from PlayerID
    TargetCity    CityID   // for movement actions
    Card          Card     // for actions that consume a card
    Color         Color    // for treat/cure
    OtherPlayer   PlayerID // for share knowledge
    VacateStation CityID   // for build_station when at the 6-station cap: which station to remove
}
```

A flat struct with unused fields per action type, rather than an interface
per action, was chosen deliberately: it serializes trivially to JSON (no
custom marshal/unmarshal per action type needed), which matters for both
`pandemic-ui` and a future ML client that will construct these directly
from a language other than Go.

`SubjectPlayer` exists for the Dispatcher, who spends his own action to
move *another* player's pawn ("move another player's pawn, if its owner
agrees, as if it were his own"). `PlayerID` is the Dispatcher; `TargetCity`
is the destination; `SubjectPlayer` is whose pawn moves. It defaults to
equal `PlayerID` for every normal action. Note the rulebook's specific
carve-out: the Dispatcher may *not* invoke the Operations Expert's
discard-any-card shuttle ability when moving the Operations Expert's pawn
— `ApplyAction` needs to check the actor's own role for ability eligibility
even when `SubjectPlayer` differs, not the subject's role.

Events are deliberately **not** in `ActionType`. The rulebook is explicit
that playing an Event card "is not an action" and can happen "at any
time" by any player — including on another player's turn, mid-infection
(with one carve-out: not between drawing and resolving a card). Modeling
Events as another `ActionType` would incorrectly imply they consume one of
the active player's 4 actions and are only available to that player. See
§7 for how Event legality is exposed instead.

---

## 6. Turn Structure

```mermaid
flowchart TD
    A[Start turn: up to 4 actions] --> B[Player takes an action]
    B --> C{4 actions used OR player passes?}
    C -- no --> B
    C -- yes --> D[Draw 2 player cards]
    D --> E{Epidemic drawn? one or two}
    E -- yes --> F[Apply epidemic once per epidemic card: rate up, infect, restack]
    E -- no --> G[Add remaining city/event cards to hand]
    F --> G
    G --> H{Hand size > 7?}
    H -- yes --> I[Discard down to 7, or play Event cards instead]
    H -- no --> J[Infect cities: draw N cards by infection rate]
    I --> J
    J --> K{Outbreak triggered?}
    K -- yes --> L[Chain outbreaks, cap at loss condition]
    K -- no --> M[Advance to next player]
    L --> M
    M --> A
```

Each phase is its own function (`TakeAction`, `DrawPlayerCards`,
`InfectCities`, `ResolveOutbreak`) so tests can drive individual phases
directly instead of only through full-game simulation.

Two corrections from a literal reading of "4 actions":

- The rulebook says "up to 4 actions" — a player may voluntarily end the
  action phase early. `ActionPass` (§5) already models this; the gate
  condition above should reflect it rather than implying exactly 4 is
  mandatory.
- `DrawPlayerCards` can encounter 0, 1, or 2 Epidemic cards among the 2
  drawn (2 is rare but explicit in the rules: "do all three steps above
  once and then again"). `ApplyEpidemic` should be called once per
  Epidemic card found, in draw order, not assumed to fire at most once.
  Epidemic cards are removed from the game on resolution (§4.5), not added
  to the hand — only non-Epidemic cards among the 2 drawn go into `Hand`
  and count toward the 7-card limit.

Outbreak chaining is the trickiest part: infecting a city already at 3
cubes triggers an outbreak, which infects all adjacent cities, which can
itself trigger further outbreaks. This needs a "cities that have already
outbroken this chain" set so a cycle in the adjacency graph can't
infinite-loop or double-count — that set gets its own test file.
`InfectCities`/`ResolveOutbreak` also need to consult each `DiseaseState`
for eradication (skip cube placement entirely) and each player's
`RoleAbility` resolution-time hook (§4.2) for Medic/Quarantine Specialist
suppression, in that order, before deciding whether a cube placement would
push a city to 4 and trigger an outbreak.

---

## 7. Legal Move Generation

```go
func GetLegalMoves(state *GameState, playerID PlayerID) []Action
```

This enumerates every valid action for the active player given current
state — valid destinations for movement (adjacency, matching city card,
research-station shuttle network), which colors can currently be treated,
whether a cure is currently discoverable (right card count at a research
station), who's in the same city for knowledge-sharing, etc.

This is the one function both `pandemic-ui` (to grey out invalid buttons)
and any future search/agent code (to know the action space at a state)
depend on, so its correctness gets the most test coverage of anything in
the engine.

`GetLegalMoves` covers **actions** — things that consume one of the active
player's 4 action slots. Event cards are explicitly not actions and are
legal for *any* player at *any* time except mid-resolution of a single
infection/epidemic card, so they don't fit this function's contract
(active player only, one action budget). They need a separate, narrower
query:

```go
func GetPlayableEvents(state *GameState, playerID PlayerID) []Card
```

returning which Event cards `playerID` currently holds (or, for the
Contingency Planner, has stored — §4.2) that are legal to play right now
given the current resolution-window restriction. Without this, an ML
agent has no way to discover Event availability, and a UI has no way to
know when to surface the "play event" affordance outside the active
player's turn.

---

## 8. Randomness & Determinism

A single `*rand.Rand` (or equivalent seeded source) is created from
`GameState.Seed` at game start and threaded through every function that
shuffles or draws — no package-level `rand`, no unseeded calls anywhere.
Given the same seed and the same sequence of actions, two runs must
produce byte-identical `GameState` at every step. This is what makes
debugging a rule reproducible and, later, makes rollout-based search or
self-play trustworthy.

**This goal is easy to silently break with Go's map iteration order.**
`GameState` has several `map[...]...` fields (`Diseases`,
`ResearchStations`, `Board.Cities`), and Go deliberately randomizes
range-over-map order. That's harmless for pure lookups, but not for any
code path where iteration order can change the *outcome* — most notably
outbreak chain resolution, where "place 1 cube on every city connected to
the city" iterates a set of adjacent cities, and if that iteration order
ever interacts with a limited cube supply (running out mid-chain is a
documented loss condition, §9), which city gets the last cube — and thus
whether the game ends in a loss right there — becomes seed-independent and
irreproducible. Any iteration whose order can affect game state must go
through a sorted or slice-backed order (e.g. `City.Adjacent []CityID` is
already a slice — good; iterating `map[Color]*DiseaseState` for anything
outcome-affecting should sort colors first).

---

## 9. Win / Loss Conditions

```go
func CheckOutcome(state *GameState) (done bool, won bool, reason string)
```

- **Win:** all 4 diseases cured
- **Loss:** any of —
  - a player is about to draw 2 Player cards but fewer than 2 remain in
    the draw pile (checked at the draw, not when the pile happens to hit
    exactly zero — a deck with 1 card left is already a loss on the next
    draw, and the discard pile is never reshuffled back in)
  - outbreak counter hits 8
  - a disease-color cube is needed (epidemic, infection, or outbreak) but
    the supply for that color is empty

Checked once per turn phase transition, not just at turn end, since e.g.
running out of cubes can happen mid-infection-phase.

---

## 10. Serialization & Future API Surface

`GameState` and its substructures use exported fields with `json` tags
from day one, even though nothing serializes them yet. This is intentional:
it means adding a thin transport layer later is additive — wrapping
existing types — rather than requiring parallel DTO structs. Internal-only
fields (if any emerge, e.g. the raw RNG state) get `json:"-"`.

How `pandemic-ml` (Python) actually reaches this engine is intentionally
**undecided for now** — nothing in the current design forecloses any
option, so there's no cost to deferring until that repo starts:

- **gRPC service** — one network-facing service, reusable by `pandemic-ui`
  too, language-agnostic. Simplest to reason about; per-call latency may
  matter for an RL loop doing millions of `step()` calls unless batched.
- **cgo shared library** (`//export`ed C-ABI: reset/step/legal_moves/
  apply_action) — called in-process from Python via `ctypes`/`cffi`.
  Fastest for tight training loops; couples the build to per-platform
  `.so`/`.dll`/`.dylib` artifacts and a cgo toolchain.
- **Subprocess + newline-delimited JSON over stdio** — Python spawns the
  Go binary, pipes requests/responses. Least tooling, easiest to build
  first; slowest of the three, fine for scripted/turn-based use, weak for
  high-throughput self-play.

All three consume the same `GetLegalMoves` / `ApplyAction` / `CheckOutcome`
surface and the same JSON-tagged `GameState` — the choice only affects a
thin `cmd/` or `bindings/` package added later, not `engine/` itself.

---

## 11. Testing Strategy

Table-driven tests, one file per rule area, so each rule can be verified
in isolation before the full turn loop is trusted:

- `outbreak_test.go` — chaining, cap at loss, no double-counting a city,
  deterministic adjacent-city iteration order (§8) under a fixed seed
- `epidemic_test.go` — infection rate progression, deck restack order,
  two-epidemics-in-one-draw case
- `legalmoves_test.go` — movement types, cure eligibility, knowledge-share
  eligibility, edge cases (Researcher's any-card-share ability, etc.)
- `roles_test.go` — Medic/Quarantine Specialist resolution-time
  suppression (including a Medic moved by Dispatcher/Airlift clearing
  cubes on someone else's turn), Dispatcher's `SubjectPlayer` moves
  (including the "can't grant Operations Expert's ability" carve-out),
  research-station relocation at the 6-station cap
- `event_test.go` — `GetPlayableEvents` timing windows, especially the
  "not between drawing and resolving a card" restriction and the
  two-epidemics-drawn-together exception
- `outcome_test.go` — each win/loss condition independently, incl. the
  "fewer than 2 cards to draw" vs. "deck literally empty" distinction

Full-game integration tests (fixed seed, scripted action sequence, assert
final state) come once individual rule tests are solid.

---

## 12. Open Questions

- Which roles beyond Medic/Scientist get implemented in this first pass
  vs. deferred? (Dispatcher and Contingency Planner are the two with real
  data-model impact — §4.2/§5 — so implementing those two early, even
  before the remaining "pure hook" roles, derisks the `Action`/`Player`
  shape sooner rather than later.)
- Does `ResolveOutbreak` need a configurable cap for future variants
  (e.g. house rules), or hardcode 8?
- Event cards (One Quiet Night, Forecast, Resilient Population, Airlift,
  Government Grant) — in scope for v1 or a follow-up pass alongside the
  rest of the card data? (The *mechanism* — `GetPlayableEvents`, §7 — is
  now scoped either way; what's still open is which of the 5 specific
  cards get implemented first.)
- Binding strategy for `pandemic-ml` — deferred by design, see §10.

---

## 13. Explicit Non-Scope (for now)

- ML/search/agent code of any kind — this repo produces a fair, correct,
  fast substrate for one to run against, nothing more
- Any notion of "AI player" difficulty or heuristics
- Persistence beyond in-memory `GameState`
