# Academic mode

Status: approved by the owner 2026-12-13 (request: "create something called
academic mode ... start building this"). Decisions marked **(default)** were
made by the implementer and are open for the owner to change.

## What it is

A switch that turns Wingman into one thing: the key answers the questions on
screen. While it is on:

- One press captures the active monitor and runs the **academic answer**: for
  every question visible, give the answer. If the user's answer is visible,
  say whether it is right; if it is wrong, give the correct answer and the
  mistake.
- Every other feature is off: no router, no options card, no palette, no
  per-action hotkeys, no detectors or awareness, no overlays, no tray actions
  other than the academic ones. The key is the only trigger. A double press
  does the same as a single press.
- It turns itself off **3 hours** after it was turned on. Turning it on again
  restarts the 3 hours.

Two levels, picked when turning it on:

| level | what one press does |
|---|---|
| **Academic** | the primary model answers. One call. |
| **Advanced academic** | the primary model answers, a second provider (the checker) verifies. If the checker disagrees, both move up one model tier inside their own provider (e.g. Sonnet to Opus, GPT mini to GPT full, Flash to Pro) and the round runs again. |

## The look, propose, confirm, do loop

Academic mode is read-only: the "do" is showing the card. Executor `none`,
`confirm = false`, the same as Check my work. Nothing is typed into the page.

## State

`src/academic.rs` owns the pure state, following `pause.rs`:

```rust
pub enum AcademicLevel { Basic, Advanced }
pub enum AcademicState { Off, On { level: AcademicLevel, until: SystemTime } }
pub const ACADEMIC_DURATION: Duration = Duration::from_secs(3 * 60 * 60);
impl AcademicState {
    pub fn turn_on(level, now) -> Self;     // until = now + 3h
    pub fn is_on(&self, now) -> bool;       // false once until has passed
    pub fn level(&self, now) -> Option<AcademicLevel>;
    pub fn remaining(&self, now) -> Option<Duration>;
}
pub fn is_academic_now() -> bool;           // process-wide atomic mirror, lock-free
pub fn set_current(state: AcademicState);
```

- **Not persisted (default).** A restart turns it off, like Pause. Rationale:
  a forgotten mode must never survive a reboot and silently change what the
  key does the next day.
- **Expiry is event-driven (rule 5).** `App` arms one one-shot `SetTimer` for
  the deadline when it turns on (a single timer, not polling) and clears the
  state when it fires. Every key press also checks `is_on(now)` first, so a
  sleep that swallows the timer still cannot keep it on. When it ends, a card
  says "Academic mode ended after 3 hours."
- Pause wins over academic mode: while paused the key does nothing, as today.
- Academic mode does not change Mode (Cloud, Local, Auto, Offline). Offline
  plus Advanced has only local providers to choose from; see "No checker".

## Turning it on and off

- Tray menu: an **Academic mode** submenu with `Academic`, `Advanced
  academic`, and, while on, `Turn off academic mode` plus a disabled line
  `On until 3:42 PM`. While on, the other tray action items are hidden.
- Settings: two rows on the Privacy page (General has no room): the checker provider
  (`Automatic` or a provider name) and the escalation cap. No on/off switch in
  Settings (default): the tray is the switch, so it is one click and visibly
  temporary.
- Tray tooltip while on: `Wingman: academic mode until 3:42 PM`.

## Config

```toml
[academic]
checker = "auto"        # "auto" or a provider name in providers.order
max_escalations = 1     # rounds after the first; 0 = never escalate
```

`checker = "auto"` picks the first **ready** provider in the mode-filtered
order that is not the primary. The setting never holds a key.

## Prompts and schemas

**Answer** (primary, every round). System prompt `ACADEMIC_PROMPT`: answer
every question visible; when the user's answer is visible, judge it; never
reply that there is no answer; plain text, no markdown, no em dash. Schema,
in this order (rule 3: working before verdict):

```json
{"detail": "...", "headline": "...", "user_answer_correct": "yes|no|none"}
```

`detail` first (the working), `headline` second (the answers, at most 90
characters), `user_answer_correct` last (`none` when no user answer is
visible).

**Check** (checker, Advanced only). Same screenshot, plus the primary's
`detail` and `headline` in the user text. Schema in order:

```json
{"reasoning": "...", "agrees": true, "correct_answer": "..."}
```

The checker works the problem itself in `reasoning` before deciding `agrees`.
`correct_answer` is its own answer (shown only on disagreement).

## Escalation (Advanced)

```
round 0: primary at its configured model -> answer; checker at its configured model -> check
if agrees: done, card says "Checked by <checker model>"
else if rounds < max_escalations and a higher tier exists for primary or checker:
    primary = next tier up (or same, if already top); checker likewise; run again
else: done, card shows both answers: "Models disagree" + each model's answer
```

`next_tier(provider, model, models) -> Option<String>` in `src/academic.rs`
is a pure function over the provider's configured `models` list. Tiers by
whole name segment (the same segment matching `router::smallest_model` uses,
so "mini" never matches "gemini"):

| tier | Anthropic | OpenAI | Gemini |
|---|---|---|---|
| 0 small | `haiku` | `nano` | `flash`+`lite` |
| 1 mid | `sonnet` | `mini` | `flash` |
| 2 large | `opus` | none of the above | `pro` |

Within the target tier the newest version wins. Ollama and compat endpoints
have one model and never escalate. If neither side can move up, the loop
stops early (no repeat of the same pair).

Each call goes through the existing chain plumbing, so the Offline guard, the
egress preview (#105) and usage counting all still apply.

## No checker

Advanced with no second ready provider runs as Academic and the card adds the
line "No second provider is set up, so this answer was not checked."

## Card

- Academic: headline = answers; detail = working; a first line
  "Your answer is right." / "Your answer is wrong." when
  `user_answer_correct` is `yes`/`no`.
- Advanced agreed: same, plus "Checked by Opus 5.5." (friendly model names).
- Advanced disagreed after the cap: headline "The two models disagree";
  detail lists each model's answer, primary first.
- Every failure ends in a card (rule 7). A checker failure shows the primary's
  answer with "The check failed: <reason>."
- No em dashes in any of these strings (rule 11).

## Tests (pure logic)

- state: on/off, `is_on` false at and after `until`, turning on again resets
  the deadline, `remaining`.
- `next_tier` across each provider's default list, a list with no higher
  tier, an unknown name, "gemini" not read as "mini".
- escalation loop with fake providers: agree on round 0 (one call each);
  disagree then agree (escalated models used); disagree to the cap; checker
  error; no checker.
- schema property order (`detail` before `headline`; `reasoning` before
  `agrees`).
- card text has no em dash.
- gating: with academic on, the dispatch for a key press is the academic
  answer, and palette, router and action hotkeys are refused.

## Wired-to-nothing checks (by hand)

1. Tray shows the submenu; picking Academic changes the tooltip to "until".
2. Key press with academic on shows the academic card, never the options card.
3. Palette hotkey with academic on does nothing visible except a short card
   "Academic mode is on."
4. Set the duration to 1 minute in a debug build; the end card appears.
5. Advanced with two keys: the card says "Checked by ...".

## Course difficulty (Advanced only)

Owner request 2026-12-13: Advanced academic turns on the difficulty badge
(the corner icon Check my work shows when `rate_difficulty` is on), scaled to
the user's class rather than the global rubric.

- **Asking.** Picking `Advanced academic` in the tray first opens a one-line
  prompt: "What class is this for?" with a hint such as "2000 level history"
  or "3000 level computer science". It reuses an existing one-line text
  surface (the palette's typed line, as #92 uses) rather than a new window.
  The last answer is prefilled. Enter turns Advanced on with that course;
  Esc turns nothing on (nothing was done, so no card). An empty line turns it
  on with the global rubric.
- **Kept.** `academic.course` in config (plain text, no secret), so the next
  Advanced start is one Enter. Basic academic never asks and shows no badge.
- **Scale.** The answer schema gains `difficulty` as its last field (after
  `user_answer_correct`), enum "1" to "10" plus "U", from the primary's
  answer. The system prompt appends a course rubric instead of
  `DIFFICULTY_RUBRIC`: rate the problem for a typical student in <course>;
  5 = an average question for that course, 7 = hard for it, 10 = extremely
  hard for it (about the hardest an exam in that course would ask), 1 = far
  below the course; U = above what the course covers. Rate the problem, not
  the model's own effort. The course text is the user's own; it is quoted in
  the prompt and capped at 80 characters.
- **Escalation.** The badge shows the rating from the round whose answer the
  card shows. The checker does not rate.
- **Card.** The badge renders exactly as it does for Check my work today; the
  tray "On until" line also names the course ("Advanced, 2000 level history,
  until 3:42 PM").

## Advanced options

Owner request 2026-12-14: the class prompt also lists what Advanced turns on,
each with a tick box, all ticked by default, so the user can drop any of them
before starting.

- **What Advanced adds over Basic.** Three things, one tick each, in this order
  under the class line:
  1. "Check the answer with a second provider" (the checker call).
  2. "Try a bigger model when they disagree" (escalation rounds).
  3. "Show a difficulty badge for this class" (the course rating and badge).
- **Dependency.** Escalation only follows a check. With 1 unticked, row 2 is
  shown greyed and unticked, cannot be selected or toggled, and has no effect.
  Its stored choice is kept, so ticking 1 again brings it back as it was.
- **Kept.** `[academic]` gains `check`, `escalate` and `difficulty`, all `true`
  by default; a config without them behaves as Advanced does today. They are
  saved when Start is pressed, like `course`. Settings is not changed.
- **Effect on a run.** No `check`: no checker call, the card is the unchecked
  answer. No `escalate` (or no `check`): `max_escalations` is 0 for the run.
  No `difficulty`: the answer request is the Basic one (no rating field, no
  rubric), so no badge shows; the class line is then optional and may be empty.
  All three unticked: Advanced makes exactly the one call Basic makes.
- **Keys.** The class field keeps typing. Up and Down, or Tab and Shift+Tab,
  move between the tick rows and the Start row. Space on a tick row toggles it
  (on the Start row it types a space). Enter starts from anywhere, Esc cancels.
  A click on a tick row toggles it; a click on the Start row starts.
- **Look.** The rows use the palette row look. The box is the Settings
  checkbox (16 dp, accent fill and a tick when on, a control-border outline
  when off, system colours in high contrast), a greyed one when disabled.
