# Pandemic Game Engine — Design Document

**Repo:** `pandemic-server`
**Status:** Draft
**Scope:** Core rules engine, plus the two thin transport crates that wrap it.

---

## 1. Overview

`engine` is a pure Rust implementation of the board game Pandemic's rules
engine. It owns game state and enforces legality of every action. It is
consumed by:

- `server` — an axum websocket/HTTP service that a UI client connects to
- `pyengine` — a PyO3 extension module so a future `pandemic-ml` can train and
  run an agent against the engine in-process

Neither consumer talks to the other. Both talk to the same engine API, so the
rules only exist in one place.

```
server   ─┐
           ├──►  engine (rules + state)
pyengine ─┘
```

Unlike the original Go sketch, the transport question is no longer deferred:
both wrappers already exist as separate crates in this workspace (§10). The
engine still knows nothing about either one — the dependency arrows only ever
point inward.

---

## 2. Goals

- Correct implementation of Pandemic's rules, including the fiddly parts:
  outbreak chaining, epidemic card effects (infection rate increase, deck
  restack, intensify), and role special abilities.
- **Deterministic** — every game is fully reproducible from a seed.
- **State is data, not behavior** — `GameState` is a plain `Serialize`/
  `Deserialize` struct; all rule logic lives in functions that take
  `&GameState`/`&mut GameState`.
- **Legality is enumerable** — the engine can tell any caller "here are the
  valid moves right now," not just accept-or-reject a proposed move.
- **Illegal states unrepresentable where cheap** — Rust's enums let us encode
  "this action type has these fields" in the type system rather than as a flat
  struct of mostly-unused fields (§5).

### Non-Goals (for this pass)

- UI rendering, persistence/save-files
- Full 48-city board data and all 7 roles' abilities (stubbed with a couple of
  examples + extension points; filled in as a follow-up pass)
- Any ML/search code — the engine just needs to be a good citizen for a future
  agent, not contain one

---

## 3. Workspace Layout

```
pandemic-server/
├── Cargo.toml              # workspace: engine, server, pyengine
├── engine/
│   ├── Cargo.toml          # no runtime deps (see §3.1)
│   └── src/
│       ├── lib.rs          # pub use of the public surface; module wiring
│       ├── board.rs        # City, Board, adjacency, regions
│       ├── player.rs       # Player, Role, hand, role ability lookup
│       ├── disease.rs      # Color, DiseaseState, cube pools, cure state
│       ├── card.rs         # Card, EventKind
│       ├── deck.rs         # PlayerDeck, InfectionDeck, apply_epidemic
│       ├── state.rs        # GameState (the single source of truth)
│       ├── setup.rs        # setup(): initial deal, board infection, epidemic interleave
│       ├── action.rs       # Action enum + legal_moves + apply_action
│       ├── event.rs        # playable_events + event resolution
│       ├── turn.rs         # turn loop: actions -> draw -> infect
│       ├── rng.rs          # seeded PRNG, threaded explicitly
│       ├── outcome.rs      # win/loss condition checks
│       ├── error.rs        # EngineError
│       └── data/
│           ├── mod.rs
│           ├── cities.rs   # stubbed board data, extension point
│           └── roles.rs    # role table, extension point
├── engine/tests/           # integration tests, one file per rule area
│   ├── outbreak.rs
│   ├── epidemic.rs
│   ├── legal_moves.rs
│   ├── roles.rs            # per-role hooks, incl. Dispatcher/Medic cross-player cases
│   ├── event.rs
│   └── outcome.rs
├── server/src/             # axum: main.rs, config.rs, error.rs, state.rs, ws.rs
└── pyengine/src/           # PyO3 wrapper (cdylib)
```

### 3.1 Dependencies of `engine`

`engine/Cargo.toml` currently has an empty `[dependencies]`, and that's worth
defending — but two entries are worth revisiting, because Rust's std is
narrower than Go's in exactly two places this design cares about:

- **Randomness.** Go's stdlib ships `math/rand`; Rust's std ships no PRNG at
  all. Options: (a) add `rand` + `rand_chacha` and use
  `ChaCha8Rng::seed_from_u64`, or (b) hand-roll ~30 lines of SplitMix64/PCG in
  `rng.rs`. Recommendation: **(b) for v1.** Reproducibility is a hard goal
  (§8), and a hand-rolled generator makes the byte-for-byte guarantee immune
  to a dependency bumping its algorithm in a minor release. If we later want
  `rand`'s distributions, pin `rand_chacha` explicitly rather than relying on
  `rand`'s reexports.
- **Serde.** `GameState` must serialize (§10). Unlike Go, Rust has no
  reflective-by-default encoder, so this is a real dependency, not just struct
  tags: `serde = { version = "1", features = ["derive"] }` in `engine`, with
  `serde_json` left to the consumers. This is the one exception to "engine has
  no deps" that pays for itself immediately — the alternative is parallel DTO
  structs in both `server` and `pyengine`, which is exactly what §10 exists to
  avoid.
- `thiserror` is a proc-macro-only dependency (no runtime code) and is a
  reasonable third entry for `error.rs`; hand-writing `Display` +
  `std::error::Error` is also fine if we want the dep list to stay at two.

---

## 4. Core Domain Model

### 4.1 Board & Cities

```rust
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CityId(pub &'static str);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct City {
    pub id: CityId,
    pub name: String,
    /// The city's "home" disease color.
    pub region: Color,
    pub adjacent: Vec<CityId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Board {
    pub cities: BTreeMap<CityId, City>,
}
```

Two Rust-specific notes:

- `CityId` is a newtype over `String` rather than a bare `String` so a city and
  a player name can't be swapped at a call site. It is deliberately *not*
  `Copy`, which will show up as `.clone()` noise in hot paths. If profiling of
  a future rollout loop cares, the follow-up is interning to
  `CityId(u8)` behind the same newtype plus a `&'static [City]` table — the
  JSON representation is the only thing that changes, and only for the ML
  client. Not worth doing before there's a loop to profile.
- `Board` holds `City` by value in a `BTreeMap`, not `*City`. Ordered map, not
  `HashMap`, for the determinism reason in §8.

Only a handful of cities (e.g. Atlanta, Chicago, Miami, São Paulo) are
populated initially, enough to exercise adjacency/flight logic in tests. Full
board data is a follow-up data-entry pass in `data/cities.rs`.

### 4.2 Players & Roles

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Medic,
    Scientist,
    Dispatcher,
    ContingencyPlanner,
    OperationsExpert,
    Researcher,
    QuarantineSpecialist,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlayerId(pub u8);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Player {
    pub id: PlayerId,
    pub role: Role,
    pub location: CityId,
    pub hand: Vec<Card>,
    /// Contingency Planner only; `None` for everyone else.
    pub stored_event: Option<Card>,
}
```

`Role` is a closed `enum`, not Go's `type Role string`. That's a strict
improvement: an unknown role is a deserialization error rather than a value
that silently matches no `if role == X` branch, and every `match` on it is
exhaustively checked at compile time.

Role special abilities are modeled as hooks, not scattered `match role`
conditionals — but the rulebook makes clear one hook point isn't enough. Roles
fall into two categories that need different hook surfaces:

- **Action-time hooks** — change what an action costs or how it's performed.
  Scientist (4 cards to cure instead of 5), Operations Expert (build without
  discarding; once/turn move-by-discarding-any-card), and Researcher (Share
  Knowledge with a non-matching card) all fit here: they change `legal_moves`
  output and/or `apply_action` behavior for one action type.
- **Resolution-time hooks** — change what happens *outside* the acting
  player's own actions, during infection/outbreak resolution. Medic
  ("automatically removes all cubes of a cured disease from a city, simply by
  entering it or being there... does not take an action" — and this can fire on
  **another player's turn** if he's moved by the Dispatcher or the Airlift
  event) and Quarantine Specialist (suppresses cube placement and outbreaks in
  her city and all adjacent cities) both hook `infect_city` and
  `resolve_outbreak`, not just the action layer.

```rust
pub trait RoleAbility {
    fn modify_legal_moves(&self, _state: &GameState, _player: PlayerId, _moves: &mut Vec<Action>) {}

    /// Return `Handled` to suppress the default action resolution.
    fn on_action(&self, _state: &mut GameState, _action: &Action) -> Resolution {
        Resolution::NotHandled
    }

    /// Called before a cube is placed. May suppress the placement entirely.
    fn on_infect_city(&self, _state: &GameState, _city: &CityId, _color: Color) -> Suppression {
        Suppression::Allow
    }

    fn on_outbreak(&self, _state: &GameState, _city: &CityId, _color: Color) -> Suppression {
        Suppression::Allow
    }
}

pub fn ability(role: Role) -> &'static dyn RoleAbility { /* match role { .. } */ }
```

The critical Rust constraint: **`Player` stores `Role` (data), never
`Box<dyn RoleAbility>` (behavior).** Trait objects aren't `Serialize`, aren't
`Clone` without extra machinery, and would drag a lifetime/allocation story
into `GameState` for no gain. Behavior is looked up from the role tag via
`ability()` returning a `&'static dyn RoleAbility` backed by zero-sized unit
structs — no allocation, and `GameState` stays a plain data struct (§10).
Default trait methods give us Go's "implement only the hook you care about"
ergonomics without Go's embedding tricks.

Two roles need state or a mechanism beyond what's modeled elsewhere:

- **Dispatcher** moves *another player's pawn* as one of his own actions. The
  actor (whose action budget is spent) and the subject (whose pawn moves) are
  different players — see the `subject` field in §5.
- **Contingency Planner** parks one Event card outside his hand
  (`Player::stored_event` above) and can pull it from *anywhere* in the discard
  pile, not just the top — so `PlayerDeck::discard_pile` needs random-access
  removal, not just stack push/pop (§4.5).

Only Medic and Scientist are implemented initially as worked examples for each
hook category; the rest get a `RoleAbility` impl whose bodies are `todo!()`
behind a unit test that asserts they're unreachable in v1, so an unimplemented
role can't silently behave like a vanilla one.

### 4.3 Diseases & Cubes

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Color { Blue, Yellow, Black, Red }

impl Color {
    pub const ALL: [Color; 4] = [Color::Blue, Color::Yellow, Color::Black, Color::Red];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CureStatus { Active, Cured, Eradicated }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiseaseState {
    pub cubes_remaining: u8,
    pub status: CureStatus,
}
```

Two changes from the Go version:

- Go's `Cured map[Color]bool` + `Eradicated map[Color]bool` allowed the
  nonsense state "eradicated but not cured." Eradication is strictly
  downstream of a cure, so it's one three-valued `CureStatus`, not two
  independent flags.
- The per-color maps collapse into a per-color `DiseaseState`, indexed once in
  `GameState` (§4.6). Because `Color::ALL` is a fixed 4-element array,
  `[DiseaseState; 4]` indexed by `Color as usize` is also viable and removes
  the map lookup entirely; the map form is kept for JSON readability.

Cube supply is tracked explicitly — running out of a color's cubes is a loss
condition, not just a board-visual constraint.

### 4.4 Cards

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Card {
    City { city: CityId },
    Epidemic,
    Event { event: EventKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    OneQuietNight,
    Forecast,
    ResilientPopulation,
    Airlift,
    GovernmentGrant,
}
```

City, Epidemic, and Event cards all live in the same 59-card Player Deck and
are dealt/drawn/discarded through the same pile — hence one `Card` type, held
in one `Vec<Card>`.

The Go version needed a `CardType` tag plus `City`/`Event` fields that were
only meaningful for one tag value each, with nothing stopping a `CardEpidemic`
carrying a stray `CityID`. Rust's enum makes the tag *be* the discriminant, and
serde's `tag = "type"` produces the same flat JSON shape
(`{"type":"city","city":"atlanta"}`) that the UI and ML clients would have seen
from the Go struct — so the ergonomic argument for a flat struct doesn't apply
here.

### 4.5 Decks

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlayerDeck {
    /// Includes Epidemic cards shuffled in at setup.
    pub draw_pile: Vec<Card>,
    pub discard_pile: Vec<Card>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InfectionDeck {
    pub draw_pile: Vec<CityId>,
    pub discard_pile: Vec<CityId>,
}
```

Epidemic handling (increase infection rate, draw from the *bottom* of the
infection deck, infect, then shuffle the infection discard pile back on top)
lives in `deck.rs` as a single
`pub fn apply_epidemic(state: &mut GameState, rng: &mut Rng) -> Result<(), EngineError>`
so it's unit testable in isolation from the rest of the turn loop.

**Resolved Epidemic cards are removed from the game, not moved to
`discard_pile`** — the rulebook is explicit ("remove them from the game... do
not draw replacement cards for them"), and it's an easy card-flow bug to
introduce since every other consumed card *does* go to a discard pile.

`discard_pile` needs a remove-from-middle operation, not just `push`/`pop`: the
Contingency Planner can take "an Event card from anywhere in the Player Discard
Pile" (§4.2), not only the most recently discarded one. `Vec::remove(i)` covers
it; the only care needed is that the index comes from a search on the current
state, not from a stale index handed in by a client — so the API takes the
`Card` to remove and does the search internally.

Note that "draw from the bottom" is `draw_pile.remove(0)` on a `Vec`, which is
O(n). Irrelevant at n≤59, but if the infection deck is ever hot, `VecDeque` is
the drop-in fix. `Vec` is kept because it serializes to a plain JSON array
without thought.

Deck setup (dealing initial hands per player count, interleaving 4/5/6 Epidemic
cards into equal-ish piles per the chosen difficulty, stacking smaller piles on
the bottom) is nontrivial enough to warrant its own entry point in `setup.rs`:

```rust
pub fn setup(
    num_players: u8,
    epidemic_count: u8,
    seed: u64,
) -> Result<GameState, EngineError>;
```

It returns `Result`, not a bare `GameState`: `num_players` outside 2..=4 and an
`epidemic_count` outside 4..=6 are caller errors that a `panic!` would turn
into a websocket task abort in `server` and a hard interpreter-visible fault in
`pyengine`.

### 4.6 GameState

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameState {
    pub board: Board,
    pub players: Vec<Player>,
    pub active_player: usize,
    /// Cubes currently on the board, per city, per color. Only non-zero
    /// entries are stored.
    pub infections: BTreeMap<CityId, BTreeMap<Color, u8>>,
    pub diseases: BTreeMap<Color, DiseaseState>,
    pub player_deck: PlayerDeck,
    pub infection_deck: InfectionDeck,
    /// Index into `INFECTION_RATES = [2, 2, 2, 3, 3, 4, 4]`.
    pub infection_rate: usize,
    pub outbreak_counter: u8,
    /// Capped at 6 — see note below.
    pub research_stations: BTreeSet<CityId>,
    /// 0-4; turn ends at 0 or on `Action::Pass`.
    pub actions_remaining: u8,
    pub turn: u32,
    pub seed: u64,
}
```

This struct is the entire game — nothing relevant to gameplay lives outside it.
That's what makes save/replay/serialization (§10) trivial: serialize
`GameState`, you have the whole game. It derives `Clone`, which is what a
future search/rollout loop needs, and the derive makes the cost of that clone
visible at the call site rather than hidden behind a pointer copy.

Three changes from the Go sketch:

- **`infections` is new, and it's a real gap in the original.** Go's `City` had
  no cube field and `DiseaseState` only tracked the *supply*, so there was
  nowhere to record "Miami has 2 blue cubes" — the one piece of state the
  entire outbreak chain reads. Cube counts belong in `GameState`, not `City`,
  because `City` is static board data that should stay shareable and immutable.
- `board` is owned by value rather than behind a pointer. If cloning `GameState`
  for rollouts shows up in a profile, `Arc<Board>` is the fix (the board is
  immutable after setup, so the `Arc` costs nothing but a refcount bump and
  `serde` handles it transparently). Deferred until measured.
- `research_stations: BTreeSet<CityId>` replaces Go's
  `map[CityID]bool`, which could represent the meaningless `false` entry.

`research_stations` is capped at 6 total on the board (the physical component
limit is a real rule, not just supply flavor): once all 6 are placed, building a
new one requires picking an existing station to relocate. `legal_moves` needs to
detect the at-cap case, and the `Action::BuildStation` values it generates must
carry which station would be removed — see §5.

---

## 5. Action Model

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    Drive        { actor: PlayerId, subject: PlayerId, to: CityId },
    DirectFlight { actor: PlayerId, subject: PlayerId, to: CityId, card: Card },
    CharterFlight{ actor: PlayerId, subject: PlayerId, to: CityId, card: Card },
    ShuttleFlight{ actor: PlayerId, subject: PlayerId, to: CityId },
    BuildStation {
        actor: PlayerId,
        card: Option<Card>,        // `None` for the Operations Expert
        /// At the 6-station cap: which existing station to relocate.
        vacate: Option<CityId>,
    },
    TreatDisease   { actor: PlayerId, color: Color },
    ShareKnowledge { actor: PlayerId, from: PlayerId, to: PlayerId, card: Card },
    DiscoverCure   { actor: PlayerId, color: Color, cards: Vec<Card> },
    /// Role-specific abilities that don't map onto a standard action.
    Special { actor: PlayerId, kind: SpecialKind },
    Pass    { actor: PlayerId },
}

impl Action {
    pub fn actor(&self) -> PlayerId { /* .. */ }
}
```

**This is the biggest intentional departure from the Go design.** Go chose a
flat struct with per-action-type unused fields, explicitly to avoid writing
custom JSON marshalling for an interface-per-action. In Rust that tradeoff
doesn't exist: an internally-tagged serde enum serializes to the same flat JSON
object the Go struct would have produced, so we get the wire format *and*
compile-time exhaustiveness — `match` on `Action` fails to build when a new
variant is added, and `Action::TreatDisease` simply has no `to` field to
mis-populate. The Go version's "unused fields" problem is where bugs like
"charter flight silently used the drive path because `Card` was zero" come from,
and there's no reason to import it.

`DiscoverCure` carries `cards: Vec<Card>` rather than a single card, because a
cure consumes 4 (Scientist) or 5 cards and `legal_moves` needs to enumerate
*which* combination — a single `Card` field couldn't express the move at all.

`subject` exists for the Dispatcher, who spends his own action to move
*another* player's pawn ("move another player's pawn, if its owner agrees, as if
it were his own"). `actor` is the Dispatcher; `to` is the destination; `subject`
is whose pawn moves. It equals `actor` for every normal action, and only appears
on the movement variants — the actions where it can differ.

Note the rulebook's specific carve-out: the Dispatcher may *not* invoke the
Operations Expert's discard-any-card shuttle ability when moving the Operations
Expert's pawn — so `apply_action` must check the **actor's** role for ability
eligibility even when `subject` differs, not the subject's role.

Events are deliberately **not** `Action` variants. The rulebook is explicit that
playing an Event card "is not an action" and can happen "at any time" by any
player — including on another player's turn, mid-infection (with one carve-out:
not between drawing and resolving a card). Modeling Events as another variant
would incorrectly imply they consume one of the active player's 4 actions and
are only available to that player. See §7 for how Event legality is exposed
instead.

### 5.1 Applying actions

```rust
pub fn apply_action(state: &mut GameState, action: &Action) -> Result<(), EngineError>;
```

```rust
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("action is not legal in the current state: {0}")]
    IllegalAction(String),
    #[error("not {actor:?}'s turn (active player is {active:?})")]
    WrongPlayer { actor: PlayerId, active: PlayerId },
    #[error("no such player: {0:?}")]
    UnknownPlayer(PlayerId),
    #[error("no such city: {0:?}")]
    UnknownCity(CityId),
    #[error("card not in hand: {0:?}")]
    CardNotHeld(Card),
    #[error("game is already over")]
    GameOver,
}
```

`apply_action` takes `&mut GameState` and returns `Result<(), EngineError>`
rather than mutating in place and panicking, because both consumers cross a
trust boundary: `server` receives actions from a network client and must reply
with an error frame, and `pyengine` must raise a Python exception. Neither can
tolerate a `panic!` — in `server` it kills the connection task, in `pyengine` it
unwinds across the FFI boundary. **`engine` should contain no `unwrap`,
`expect`, or indexing panic on any path reachable from a caller-supplied
value**; that's a lint-enforceable invariant (`#![deny(clippy::unwrap_used,
clippy::indexing_slicing)]` in `lib.rs`), not just a convention.

`apply_action` re-validates legality itself rather than trusting the caller to
have picked from `legal_moves`. That's a deliberate duplication: the alternative
(a `LegalAction` newtype only constructible by `legal_moves`) is tempting in
Rust, but it would tie the ML client to round-tripping opaque tokens instead of
constructing actions directly, and it can't survive serialization anyway.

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

Each phase is its own function so tests can drive individual phases directly
instead of only through full-game simulation:

```rust
pub fn take_action(state: &mut GameState, action: &Action) -> Result<(), EngineError>;
pub fn draw_player_cards(state: &mut GameState, rng: &mut Rng) -> Result<(), EngineError>;
pub fn infect_cities(state: &mut GameState, rng: &mut Rng) -> Result<(), EngineError>;
pub fn resolve_outbreak(state: &mut GameState, origin: &CityId, color: Color) -> Result<(), EngineError>;
```

Two corrections from a literal reading of "4 actions":

- The rulebook says "up to 4 actions" — a player may voluntarily end the action
  phase early. `Action::Pass` (§5) already models this; the gate condition above
  reflects it rather than implying exactly 4 is mandatory.
- `draw_player_cards` can encounter 0, 1, or 2 Epidemic cards among the 2 drawn
  (2 is rare but explicit: "do all three steps above once and then again"). So
  `apply_epidemic` is called once per Epidemic card found, **in draw order**,
  not assumed to fire at most once. Epidemic cards are removed from the game on
  resolution (§4.5), not added to the hand — only non-Epidemic cards among the 2
  drawn go into `hand` and count toward the 7-card limit.

Outbreak chaining is the trickiest part: infecting a city already at 3 cubes
triggers an outbreak, which infects all adjacent cities, which can itself
trigger further outbreaks. This needs an "already outbroken this chain" set so a
cycle in the adjacency graph can't infinite-loop or double-count:

```rust
fn resolve_outbreak(state: &mut GameState, origin: &CityId, color: Color) -> Result<(), EngineError> {
    let mut seen: BTreeSet<CityId> = BTreeSet::new();
    let mut queue: VecDeque<CityId> = VecDeque::from([origin.clone()]);
    // BFS; `seen` gates re-entry, `queue` order comes from City::adjacent (a Vec).
    // ...
}
```

An explicit worklist rather than recursion, for two reasons: the borrow checker
makes recursive `&mut GameState` + "read adjacency from `state.board`" awkward
(you'd end up cloning the adjacency list per frame anyway), and a deep chain on
the full 48-city board shouldn't be able to reach for stack it might not have.

`infect_cities`/`resolve_outbreak` must consult, **in this order**, before
deciding whether a cube placement would push a city to 4:

1. `DiseaseState::status == Eradicated` → skip cube placement entirely
2. each player's resolution-time `RoleAbility` hook (§4.2) for
   Medic/Quarantine Specialist suppression
3. cube supply — an empty supply for the needed color is a loss (§9), not a
   silent no-op

---

## 7. Legal Move Generation

```rust
pub fn legal_moves(state: &GameState, player: PlayerId) -> Vec<Action>;
```

This enumerates every valid action for the active player given current state —
valid destinations for movement (adjacency, matching city card, research-station
shuttle network), which colors can currently be treated, whether a cure is
currently discoverable (right card count at a research station), who's in the
same city for knowledge-sharing, etc.

Named `legal_moves`, not `get_legal_moves`: Rust convention reserves `get_` for
accessors, and the API guidelines are explicit about dropping it.

This is the one function both `server` (so a UI can grey out invalid buttons)
and any future search/agent code (to know the action space at a state) depend
on, so its correctness gets the most test coverage of anything in the engine.

It returns an owned `Vec<Action>` rather than an iterator. An
`impl Iterator<Item = Action> + '_` would avoid the allocation, but every caller
here immediately materializes the whole set anyway (a UI sends it over a socket,
an agent needs the length to sample an index), and the borrow on `state` would
fight the obvious `for a in legal_moves(&s) { let mut s2 = s.clone(); apply(&mut s2, &a) }`
rollout shape. `Vec` it is.

`legal_moves` covers **actions** — things that consume one of the active
player's 4 action slots. Event cards are explicitly not actions and are legal
for *any* player at *any* time except mid-resolution of a single
infection/epidemic card, so they don't fit this function's contract (active
player only, one action budget). They need a separate, narrower query:

```rust
pub fn playable_events(state: &GameState, player: PlayerId) -> Vec<Card>;
```

returning which Event cards `player` currently holds (or, for the Contingency
Planner, has stored — §4.2) that are legal to play right now given the current
resolution-window restriction. Without this, an ML agent has no way to discover
Event availability, and a UI has no way to know when to surface the "play event"
affordance outside the active player's turn.

That "resolution window" is itself state the original design never named. It has
to live in `GameState` for the restriction to be checkable at all — a
`resolution_window: Option<ResolutionWindow>` field (or an equivalent phase
enum) set while a drawn infection/epidemic card is being resolved and cleared
after. Worth adding to §4.6 when `event.rs` is implemented.

---

## 8. Randomness & Determinism

A single seeded PRNG is created from `GameState::seed` at game start and threaded
explicitly through every function that shuffles or draws:

```rust
pub struct Rng { state: u64 }

impl Rng {
    pub fn from_seed(seed: u64) -> Self { /* SplitMix64 */ }
    pub fn next_u64(&mut self) -> u64 { /* .. */ }
    pub fn below(&mut self, n: usize) -> usize { /* rejection-sampled, unbiased */ }
    pub fn shuffle<T>(&mut self, items: &mut [T]) { /* Fisher-Yates via below() */ }
}
```

No global `static mut`, no `thread_rng`, no `OnceLock<Mutex<Rng>>` — the
`&mut Rng` parameter is threaded through the call chain, which is verbose and
worth it: it makes "this function can consume randomness" part of the signature.
Given the same seed and the same sequence of actions, two runs must produce
byte-identical `GameState` at every step. That's what makes a rule bug
reproducible and, later, makes rollout-based search or self-play trustworthy.

`Rng` is **not** part of `GameState`. `seed` is, so a state is reproducible from
its start, but the live generator is a `&mut` parameter — if it were a field it
would need `Serialize` (leaking the algorithm into the wire format) and would
make `GameState: Clone` quietly fork the random stream between a rollout and its
parent.

**This goal is easy to silently break with hash-map iteration order — Rust is no
safer here than Go.** `std::collections::HashMap`'s default `RandomState` is
seeded per-process from the OS, so iteration order differs *between runs of the
same binary on the same seed*, exactly the failure Go's map randomization
causes. The consequence is the same and it's not hypothetical: outbreak
resolution's "place 1 cube on every city connected to the city" iterates a set
of adjacent cities, and if that iteration interacts with a limited cube supply
(running out mid-chain is a documented loss condition, §9), which city gets the
last cube — and thus whether the game ends in a loss right there — becomes
seed-independent and irreproducible.

The mitigation is structural rather than a rule to remember: **`GameState` uses
`BTreeMap`/`BTreeSet` throughout (§4.6), never `HashMap`/`HashSet`.** Ordered
containers iterate in key order by construction, so determinism doesn't depend
on every future contributor noticing they needed to sort before iterating. A
`HashMap` is acceptable only for a within-function lookup table whose iteration
order is never observed, and `#![deny]`-ing the import in `state.rs` is a
cheap way to keep that honest. `City::adjacent` being a `Vec<CityId>` is already
correct — insertion order, from the board data, deterministic.

---

## 9. Win / Loss Conditions

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Won,
    Lost { reason: LossReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossReason {
    PlayerDeckExhausted,
    TooManyOutbreaks,
    CubesExhausted { color: Color },
}

pub fn check_outcome(state: &GameState) -> Option<Outcome>;
```

Go's `(done bool, won bool, reason string)` has two representable-but-meaningless
combinations (`done=false, won=true`) and a `reason` that's only meaningful for
one of them. `Option<Outcome>` makes "not over" and "over, and here's how"
mutually exclusive by construction, and `LossReason` as an enum means a test can
assert on the exact condition instead of string-matching prose.

- **Win:** all 4 diseases cured
- **Loss:** any of —
  - a player is about to draw 2 Player cards but fewer than 2 remain in the draw
    pile (checked *at the draw*, not when the pile happens to hit exactly zero —
    a deck with 1 card left is already a loss on the next draw, and the discard
    pile is never reshuffled back in)
  - outbreak counter hits 8
  - a disease-color cube is needed (epidemic, infection, or outbreak) but the
    supply for that color is empty

Checked once per turn phase transition, not just at turn end, since e.g. running
out of cubes can happen mid-infection-phase.

---

## 10. Serialization & API Surface

`GameState` and its substructures derive `Serialize`/`Deserialize` with
`#[serde(rename_all = "snake_case")]` on the enums, from day one. This is
intentional: adding transport is additive — wrapping existing types — rather
than requiring parallel DTO structs in each consumer. Internal-only fields (if
any emerge) get `#[serde(skip)]`, the analogue of Go's `json:"-"`.

Unlike the Go design, the binding question is already answered — both wrappers
exist:

- **`server`** — axum, with `/health` and a `/ws` websocket route (`ws.rs`),
  shared state in `state.rs`, and `error.rs` mapping `EngineError` into an
  `IntoResponse`/error frame. Language-agnostic and what the UI talks to.
  Per-call latency makes it a poor fit for an RL loop doing millions of
  `step()` calls.
- **`pyengine`** — a PyO3 `cdylib` that Python imports directly. This replaces
  the Go design's cgo option and is strictly better: no C ABI to hand-maintain,
  no `ctypes` signature duplication, and errors cross the boundary as real
  Python exceptions via `From<EngineError> for PyErr`. Fastest for tight
  training loops, at the cost of building a per-platform wheel.
  - `GameState` is exposed as an opaque `#[pyclass]` holding the Rust value, not
    marshalled field-by-field into Python objects. `reset`/`step`/`legal_moves`
    are methods on it, and `to_json`/`from_json` (via `serde_json` in
    `pyengine`, not `engine`) is the escape hatch for inspection. Keeping the
    state opaque is what keeps the FFI cost O(1) per step instead of O(board).
  - `Py<GameState>` is not `Send`-free lunch: anything that holds the GIL while
    doing real work blocks other threads, so `step` should
    `py.allow_threads(|| ...)` around the engine call.
- **Subprocess + newline-delimited JSON over stdio** — no longer needed given
  the above, but remains trivially implementable from the same `Serialize`
  surface if a scripted harness ever wants it.

All of these consume the same `legal_moves` / `apply_action` / `check_outcome`
surface and the same serde-derived `GameState` — the choice only affects
`server/` and `pyengine/`, never `engine/`.

---

## 11. Testing Strategy

Table-driven tests, one file per rule area under `engine/tests/`, so each rule
can be verified in isolation before the full turn loop is trusted. The Rust
shape of "table-driven" is an array of case structs plus a loop, with the case
name in the assertion message so a failure names itself:

```rust
struct Case {
    name: &'static str,
    cubes: &'static [(&'static str, Color, u8)],
    infect: (&'static str, Color),
    want_outbreaks: u8,
}

#[test]
fn outbreak_chaining() {
    for c in CASES {
        let mut state = fixture(c.cubes);
        // ...
        assert_eq!(state.outbreak_counter, c.want_outbreaks, "case: {}", c.name);
    }
}
```

Unit tests for private helpers live in `#[cfg(test)] mod tests` inside their
module; the files below are integration tests exercising the public API, which
doubles as a check that the public surface is actually sufficient — something
Go's same-package tests can't tell you.

- `outbreak.rs` — chaining, cap at loss, no double-counting a city,
  deterministic adjacent-city iteration order (§8) under a fixed seed
- `epidemic.rs` — infection rate progression, deck restack order,
  two-epidemics-in-one-draw case, Epidemic card removed from the game
- `legal_moves.rs` — movement types, cure eligibility (4 vs. 5 cards),
  knowledge-share eligibility, Researcher's any-card share
- `roles.rs` — Medic/Quarantine Specialist resolution-time suppression
  (including a Medic moved by Dispatcher/Airlift clearing cubes on someone
  else's turn), Dispatcher's `subject` moves (including the "can't grant
  Operations Expert's ability" carve-out), research-station relocation at the
  6-station cap
- `event.rs` — `playable_events` timing windows, especially the "not between
  drawing and resolving a card" restriction and the two-epidemics-drawn-together
  exception
- `outcome.rs` — each win/loss condition independently, incl. the "fewer than 2
  cards to draw" vs. "deck literally empty" distinction

Two Rust-specific additions:

- **A determinism test.** Run the same seed and scripted action sequence twice
  in the same process and assert
  `serde_json::to_string(&a)? == serde_json::to_string(&b)?`. This is the test
  that catches an accidental `HashMap` (§8), and it must run twice in *one*
  process for `RandomState` to differ between the two runs.
- **A round-trip test.** `from_str(&to_string(&state))? == state` for a
  mid-game state, so `#[serde(skip)]` on a field that turns out to matter fails
  loudly instead of silently resetting on load.

Full-game integration tests (fixed seed, scripted action sequence, assert final
state) come once individual rule tests are solid.

---

## 12. Open Questions

- Which roles beyond Medic/Scientist get implemented in this first pass vs.
  deferred? (Dispatcher and Contingency Planner are the two with real data-model
  impact — §4.2/§5 — so implementing those two early, even before the remaining
  "pure hook" roles, derisks the `Action`/`Player` shape sooner rather than
  later.)
- Does `resolve_outbreak` need a configurable cap for future variants (house
  rules), or hardcode 8?
- Event cards (One Quiet Night, Forecast, Resilient Population, Airlift,
  Government Grant) — in scope for v1 or a follow-up pass alongside the rest of
  the card data? (The *mechanism* — `playable_events`, §7 — is scoped either
  way; what's open is which of the 5 get implemented first. Forecast and
  Resilient Population both mutate the infection deck in ways that interact with
  §8's determinism guarantee, so they're the risky pair.)
- `RoleAbility` as `&'static dyn` (§4.2) vs. a plain `match role` in each of the
  four hook sites. The trait buys extension-point clarity; the `match` buys
  exhaustiveness checking when a role is added and no dynamic dispatch at all.
  Worth revisiting once 3+ roles are real rather than deciding on one example.
- Whether `CityId` stays a `String` newtype or gets interned to an index
  (§4.1) — defer until a rollout loop exists to profile.
- Whether `engine` takes `rand`/`rand_chacha` or keeps the hand-rolled
  SplitMix64 (§3.1).

---

## 13. Explicit Non-Scope (for now)

- ML/search/agent code of any kind — this repo produces a fair, correct, fast
  substrate for one to run against, nothing more
- Any notion of "AI player" difficulty or heuristics
- Persistence beyond in-memory `GameState` (serialization exists; storage
  doesn't)
- `async` anywhere in `engine` — the rules are pure CPU work; `server` owns all
  the `async`
```