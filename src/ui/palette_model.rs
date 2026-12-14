//! Pure model for the Quick Ask palette (#25): fuzzy scoring, grouped vs.
//! flat ranking (#199, #132), the key-handling state machine, and the
//! action-id dispatch table. No `windows` crate dependency anywhere in this
//! file (AGENTS.md rule 8) -- see `ui::palette` for the real window that
//! wraps this, and
//! `docs/superpowers/specs/2026-09-17-palette-design.md` for the rules this
//! file implements and why.

/// One selectable action in the palette's catalogue, built fresh on every
/// `show` from `actions::load_actions()` plus the two tray-only utility
/// entries (see [`CALCULATE_SELECTION_ACTION_ID`] / [`COPY_REGION_ACTION_ID`]
/// below) -- never persisted, never mutated in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteAction {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    /// Whether this action needs a configured, ready model to run at all.
    /// `false` for the offline utilities (#132): "Copy text from screen",
    /// "Calculate selection", "Copy region to clipboard".
    pub requires_model: bool,
    /// What running this action can change (#306). The options card's key
    /// pick reads it: only an action that cannot touch anything without a
    /// further Enter, and cannot overwrite the clipboard, may be run by a
    /// bare key press.
    pub effect: Effect,
    /// Whether the action lists the `text` input: it answers the line typed
    /// in the query box (#92). Such an action stays in the list whatever the
    /// line is, because a question is not a name to match.
    pub takes_text: bool,
}

/// What running an action can change, the `effect` column of the catalogue.
/// Declared most-restrictive-last so a new variant is a conscious choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Read-only: shows an answer, changes nothing.
    None,
    /// Writes the clipboard with no further confirmation.
    Clipboard,
    /// Ends in a preview card and waits for Enter before it writes.
    Preview,
}

/// The effect of an executor id (`actions::resolve_executor`'s names). An
/// executor that writes only after the preview is `Preview`; the clipboard
/// ones are `Clipboard`; `"none"` is `None`. An unknown id fails at dispatch
/// with an error card and writes nothing, but is classed `Clipboard` anyway,
/// the more restrictive of the two, so a typo can never become key-pickable.
pub fn effect_for_executor(executor: &str) -> Effect {
    match executor {
        "none" => Effect::None,
        "calendar_add" | "replace_text" | "fill_form" | "contact_add" => Effect::Preview,
        _ => Effect::Clipboard,
    }
}

/// #308, #859: whether the Wingman key may run an option by itself.
///
/// Only an option that cannot change anything without a further Enter and
/// cannot overwrite the clipboard: a read-only answer or a preview. A
/// clipboard-writing option is picked by click or by digit, never by the key.
///
/// The model's confidence is deliberately not an input. It comes from a model
/// that reads the screen, so text on the screen can claim any confidence it
/// likes (#859), and a habit press must never overwrite the clipboard with
/// whatever the page said. The options card spec (resolved question 2) would
/// allow a clipboard option above `palette.router_threshold`; this is the
/// stricter rule the injection finding asked for.
pub fn key_pickable(effect: Effect) -> bool {
    match effect {
        Effect::None | Effect::Preview => true,
        Effect::Clipboard => false,
    }
}

/// One row the palette shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A group name header (#199), shown only in the grouped (empty-query)
    /// view.
    Header(String),
    /// #132: "Add a model in Settings to unlock more actions." Shown once,
    /// only in the grouped view, only when no provider is configured.
    Hint(String),
    /// A runnable action. `score` is 0 in the grouped view (ranking is by
    /// catalogue order there, not fuzzy score) and the real fuzzy score in
    /// the flat, ranked (non-empty query) view.
    Action {
        id: String,
        name: String,
        score: i32,
    },
    /// A tick box row (the Advanced academic options). `enabled` false is
    /// shown greyed and cannot be selected or toggled.
    Option {
        id: String,
        label: String,
        checked: bool,
        enabled: bool,
    },
}

/// The tray-only "Calculate selection" utility's palette id. Not a built-in
/// `Action` (it has no proposal/executor/prompt -- `calc::run_on_selection`
/// runs entirely offline, no model involved), so it needs its own id here
/// rather than reusing anything from `actions::`.
pub const CALCULATE_SELECTION_ACTION_ID: &str = "calculate-selection";
/// The tray-only "Copy region to clipboard" utility's palette id. Same
/// reasoning as [`CALCULATE_SELECTION_ACTION_ID`].
pub const COPY_REGION_ACTION_ID: &str = "copy-region";

/// Advanced academic's course prompt reuses the palette's typed line (#92's
/// surface): a catalogue of this one row, whose run carries the line. Not
/// part of [`catalogue`], so it never appears in the normal palette.
pub const ACADEMIC_COURSE_ACTION_ID: &str = "academic-course";

/// The footer the course prompt shows. No em dash (rule 11).
pub const ACADEMIC_COURSE_PROMPT: &str =
    "What class is this for? For example 2000 level history. Space ticks, Enter starts, Esc cancels.";

/// The tick rows' ids and labels, in order. No em dash (rule 11).
pub const OPTION_CHECK_ID: &str = "option-check";
pub const OPTION_ESCALATE_ID: &str = "option-escalate";
pub const OPTION_DIFFICULTY_ID: &str = "option-difficulty";
pub const OPTION_CHECK_LABEL: &str = "Check the answer with a second provider";
pub const OPTION_ESCALATE_LABEL: &str = "Try a bigger model when they disagree";
pub const OPTION_DIFFICULTY_LABEL: &str = "Show a difficulty badge for this class";
/// The course prompt's Start row.
pub const ACADEMIC_COURSE_START_NAME: &str = "Start Advanced academic for this class";

/// What the user ticked on the course prompt: the three things Advanced turns
/// on. `escalate` is kept as chosen even while `check` is off (it is then
/// greyed and has no effect); [`AcademicOptions::escalates`] is the effective
/// value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcademicOptions {
    pub check: bool,
    pub escalate: bool,
    pub difficulty: bool,
}

impl AcademicOptions {
    pub fn from_config(c: &crate::config::AcademicConfig) -> Self {
        Self {
            check: c.check,
            escalate: c.escalate,
            difficulty: c.difficulty,
        }
    }

    /// Escalation is possible only after a check.
    pub fn escalates(&self) -> bool {
        self.check && self.escalate
    }

    /// Flips the tick named `id`. A greyed or unknown row changes nothing.
    /// Returns whether anything changed.
    pub fn toggle(&mut self, id: &str) -> bool {
        match id {
            OPTION_CHECK_ID => self.check = !self.check,
            OPTION_ESCALATE_ID if self.check => self.escalate = !self.escalate,
            OPTION_DIFFICULTY_ID => self.difficulty = !self.difficulty,
            _ => return false,
        }
        true
    }
}

/// The course prompt's rows: the three ticks, then the Start row.
pub fn course_rows(o: &AcademicOptions) -> Vec<Row> {
    let tick = |id: &str, label: &str, checked: bool, enabled: bool| Row::Option {
        id: id.to_string(),
        label: label.to_string(),
        checked,
        enabled,
    };
    vec![
        tick(OPTION_CHECK_ID, OPTION_CHECK_LABEL, o.check, true),
        tick(
            OPTION_ESCALATE_ID,
            OPTION_ESCALATE_LABEL,
            o.escalates(),
            o.check,
        ),
        tick(
            OPTION_DIFFICULTY_ID,
            OPTION_DIFFICULTY_LABEL,
            o.difficulty,
            true,
        ),
        Row::Action {
            id: ACADEMIC_COURSE_ACTION_ID.to_string(),
            name: ACADEMIC_COURSE_START_NAME.to_string(),
            score: 0,
        },
    ]
}

/// The empty query box's placeholder for the course prompt only.
pub const ACADEMIC_COURSE_CUE: &str = "What class is this for? e.g. 2000 level history";

/// The course prompt's catalogue: one row, always selected, whatever is typed.
pub fn academic_course_catalogue() -> Vec<PaletteAction> {
    vec![PaletteAction {
        id: ACADEMIC_COURSE_ACTION_ID.to_string(),
        name: ACADEMIC_COURSE_START_NAME.to_string(),
        group: None,
        requires_model: false,
        effect: Effect::None,
        takes_text: true,
    }]
}

/// #132's exact hint text. No em dash (rule 11).
pub const NO_MODEL_HINT: &str = "Add a model in Settings to unlock more actions.";

/// #358's exact hint text, shown in place of a blank list when a non-empty
/// query matches no action at all. No em dash (rule 11).
pub const NO_MATCHES_HINT: &str = "No matching actions. Press Esc to clear.";

/// Shown above the pinned text actions when the line matches no action name.
/// No em dash (rule 11).
pub const NO_ACTION_MATCH_HINT: &str =
    "No action matches. Press Down to ask your documents with this line.";

// ---------------------------------------------------------------------------
// Fuzzy scoring
// ---------------------------------------------------------------------------

/// Subsequence match of `query` (case-insensitive) against `candidate`.
/// `None` when `query` is not a subsequence of `candidate` at all (never a
/// negative score standing in for "no match" -- callers filter on `None`).
///
/// Scoring, higher is a better match:
/// - `+2` for a matched character that starts a word (position 0, or
///   immediately after a space);
/// - `+1` for any other matched character;
/// - `+3` extra when the very first matched character is `candidate`'s own
///   first character (the whole query matches as a prefix-anchored run).
///
/// An empty `query` matches everything with score `0` (used by the grouped,
/// empty-query view, which never calls this for ranking but does for the
/// `requires_model` filter's "does this row exist at all" check).
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    // #1260: a stray leading or trailing space is not part of the match.
    let query = query.trim();
    if query.is_empty() {
        return Some(0);
    }

    let q: Vec<char> = query.to_lowercase().chars().collect();
    let c: Vec<char> = candidate.to_lowercase().chars().collect();

    let mut qi = 0;
    let mut score = 0;
    let mut first_match_pos: Option<usize> = None;
    for (ci, ch) in c.iter().enumerate() {
        if qi < q.len() && *ch == q[qi] {
            if first_match_pos.is_none() {
                first_match_pos = Some(ci);
            }
            let word_start = ci == 0 || c[ci - 1] == ' ';
            score += if word_start { 2 } else { 1 };
            qi += 1;
        }
    }

    if qi < q.len() {
        return None; // query was not a full subsequence of candidate
    }
    if first_match_pos == Some(0) {
        score += 3;
    }
    Some(score)
}

// ---------------------------------------------------------------------------
// Grouping / ranking (#199, #132)
// ---------------------------------------------------------------------------

/// Builds the palette's rows for `actions` given the current `query` and
/// whether a provider is configured and ready (`model_configured`). See the
/// design spec's "Grouping and ranking" section.
pub fn build_rows(actions: &[PaletteAction], query: &str, model_configured: bool) -> Vec<Row> {
    // The course prompt: the typed line is the answer, not a name to match.
    if let [only] = actions {
        if only.id == ACADEMIC_COURSE_ACTION_ID {
            return vec![Row::Action {
                id: only.id.clone(),
                name: only.name.clone(),
                score: 0,
            }];
        }
    }
    if query.trim().is_empty() {
        grouped_rows(actions, model_configured)
    } else {
        let rows = flat_ranked_rows(actions, query);
        if rows.is_empty() {
            // #358: a non-empty query that matches nothing must not just
            // leave the list blank -- that reads as broken, not empty.
            vec![Row::Hint(NO_MATCHES_HINT.to_string())]
        } else {
            rows
        }
    }
}

fn grouped_rows(actions: &[PaletteAction], model_configured: bool) -> Vec<Row> {
    let mut rows = Vec::new();

    let (free, gated): (Vec<&PaletteAction>, Vec<&PaletteAction>) = if model_configured {
        (Vec::new(), actions.iter().collect())
    } else {
        (
            actions.iter().filter(|a| !a.requires_model).collect(),
            actions.iter().filter(|a| a.requires_model).collect(),
        )
    };

    for a in &free {
        rows.push(Row::Action {
            id: a.id.clone(),
            name: a.name.clone(),
            score: 0,
        });
    }
    if !model_configured {
        // Shown right after the free actions (even when there are none), so
        // it always sits before any grouped/gated section.
        rows.push(Row::Hint(NO_MODEL_HINT.to_string()));
    }

    // Ungrouped actions among `gated` (or, when model_configured, among
    // every action) go first, no header, preserving catalogue order.
    let mut seen_groups: Vec<String> = Vec::new();
    for a in gated.iter().filter(|a| a.group.is_none()) {
        rows.push(Row::Action {
            id: a.id.clone(),
            name: a.name.clone(),
            score: 0,
        });
    }
    for a in &gated {
        if let Some(group) = &a.group {
            if !seen_groups.contains(group) {
                seen_groups.push(group.clone());
                rows.push(Row::Header(group.clone()));
                for member in gated.iter().filter(|m| m.group.as_ref() == Some(group)) {
                    rows.push(Row::Action {
                        id: member.id.clone(),
                        name: member.name.clone(),
                        score: 0,
                    });
                }
            }
        }
    }

    rows
}

fn flat_ranked_rows(actions: &[PaletteAction], query: &str) -> Vec<Row> {
    let mut scored: Vec<(i32, &PaletteAction)> = actions
        .iter()
        .filter_map(|a| fuzzy_score(query, &a.name).map(|s| (s, a)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let mut rows: Vec<Row> = scored
        .iter()
        .map(|(score, a)| Row::Action {
            id: a.id.clone(),
            name: a.name.clone(),
            score: *score,
        })
        .collect();
    // Decision (#92): a non-empty line is also a question. Every action that
    // takes typed text is listed after the matches, so the line can reach it
    // even though it is not a subsequence of the action's name.
    let mut pinned: Vec<&PaletteAction> = actions
        .iter()
        .filter(|a| a.takes_text && !scored.iter().any(|(_, s)| s.id == a.id))
        .collect();
    pinned.sort_by(|a, b| a.name.cmp(&b.name));
    // With no name match the pinned rows are the whole list. A hint comes
    // first and [`PaletteState::new`] leaves nothing selected, so a mistyped
    // action name plus Enter sends nothing.
    if rows.is_empty() && !pinned.is_empty() {
        rows.push(Row::Hint(NO_ACTION_MATCH_HINT.to_string()));
    }
    rows.extend(pinned.into_iter().map(|a| Row::Action {
        id: a.id.clone(),
        name: a.name.clone(),
        score: 0,
    }));
    rows
}

// ---------------------------------------------------------------------------
// Key handling state machine
// ---------------------------------------------------------------------------

/// Virtual-key codes this module cares about, spelled out as plain
/// constants (not imported from `windows`) so this file stays free of a
/// Win32 dependency. Values match `VK_UP`/`VK_DOWN`/`VK_RETURN`/`VK_ESCAPE`
/// exactly.
const VK_UP: u16 = 0x26;
const VK_DOWN: u16 = 0x28;
const VK_PRIOR: u16 = 0x21; // PageUp
const VK_NEXT: u16 = 0x22; // PageDown
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;

/// #217: how many rows the palette paints at once. Used both for the
/// window's fixed height (`ui::palette`'s `window_height`/`on_paint`) and as
/// the page size for [`PaletteKey::PageUp`]/[`PaletteKey::PageDown`] and the
/// viewport math below -- one number, so the page a PageDown press jumps
/// always matches what's actually on screen.
pub const MAX_VISIBLE_ROWS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Escape,
}

/// What Tab means in the palette: Down, and Shift+Tab is Up.
pub fn palette_key_for_tab(shift: bool) -> PaletteKey {
    if shift {
        PaletteKey::Up
    } else {
        PaletteKey::Down
    }
}

/// Maps a raw virtual-key code to the palette command it means, or `None`
/// for anything the palette does not handle as a command (ordinary typing
/// keys fall through to the edit control unchanged).
pub fn palette_key_from_vk(vk: u16) -> Option<PaletteKey> {
    match vk {
        VK_UP => Some(PaletteKey::Up),
        VK_DOWN => Some(PaletteKey::Down),
        VK_PRIOR => Some(PaletteKey::PageUp),
        VK_NEXT => Some(PaletteKey::PageDown),
        VK_RETURN => Some(PaletteKey::Enter),
        VK_ESCAPE => Some(PaletteKey::Escape),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Viewport math (#217): the palette shows only MAX_VISIBLE_ROWS rows at a
// time once the catalogue grows past that; `PaletteState::offset` is the
// index of the first row currently painted. Both scrolling paths in
// `ui::palette` go through one of these two pure functions rather than each
// doing its own clamping arithmetic.
// ---------------------------------------------------------------------------

/// Adjusts `offset` so row `selected` is inside the visible window
/// `[offset, offset + visible_rows)`, moving it the minimum amount needed
/// (never re-centers). The keyboard-scrolling half of #217:
/// [`PaletteState::move_selection`] calls this after moving the selection,
/// so Up/Down/PageUp/PageDown drag the viewport along only when the new
/// selection actually fell outside it. Always clamped to
/// `[0, total_rows.saturating_sub(visible_rows)]`, so the list never scrolls
/// past its own last page; returns `0` when everything already fits
/// (`total_rows <= visible_rows`) or `visible_rows == 0`.
pub fn clamp_offset_to_selection(
    offset: usize,
    selected: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    if visible_rows == 0 || total_rows <= visible_rows {
        return 0;
    }
    let max_offset = total_rows - visible_rows;
    let mut offset = offset.min(max_offset);
    if selected < offset {
        offset = selected;
    } else if selected >= offset + visible_rows {
        offset = selected + 1 - visible_rows;
    }
    offset.min(max_offset)
}

/// Moves the viewport by `delta_rows` (negative towards the top), clamped to
/// `[0, total_rows.saturating_sub(visible_rows)]`. The mouse-wheel half of
/// #217: unlike [`clamp_offset_to_selection`], this never touches
/// `PaletteState::selected` -- wheeling the list does not change which row
/// Enter would run.
pub fn scroll_by(offset: usize, delta_rows: i32, total_rows: usize, visible_rows: usize) -> usize {
    if visible_rows == 0 || total_rows <= visible_rows {
        return 0;
    }
    let max_offset = (total_rows - visible_rows) as i32;
    (offset as i32 + delta_rows).clamp(0, max_offset) as usize
}

/// #1260: one wheel message's delta, folded into `remainder` (the part of a
/// notch not yet scrolled), returning whole rows to move (positive = wheel up).
pub fn wheel_notches(remainder: &mut i32, delta: i32) -> i32 {
    /// `WHEEL_DELTA` (winuser.h): one notch.
    const WHEEL_DELTA: i32 = 120;
    // A change of direction starts afresh, so a few ticks up never eat the
    // first ticks down.
    if (*remainder > 0 && delta < 0) || (*remainder < 0 && delta > 0) {
        *remainder = 0;
    }
    *remainder += delta;
    let notches = *remainder / WHEEL_DELTA;
    *remainder -= notches * WHEEL_DELTA;
    notches
}

/// The scroll thumb for a list scrolled to `offset` (#883), in the pixels of a
/// track `track_len` long: `(top, length)`, or `None` when every row fits and
/// there is nothing to say. The thumb is the visible share of the track, never
/// shorter than `min_len` (or the track, when that is shorter), and slides
/// from the top at offset 0 to the bottom at the last page.
pub fn scroll_thumb(
    offset: usize,
    total_rows: usize,
    visible_rows: usize,
    track_len: i32,
    min_len: i32,
) -> Option<(i32, i32)> {
    if visible_rows == 0 || total_rows <= visible_rows || track_len <= 0 {
        return None;
    }
    let max_offset = total_rows - visible_rows;
    let offset = offset.min(max_offset);
    let share = (track_len as i64 * visible_rows as i64 / total_rows as i64) as i32;
    let len = share.max(min_len).min(track_len);
    let top = ((track_len - len) as i64 * offset as i64 / max_offset as i64) as i32;
    Some((top, len))
}

/// The palette's selection state over a built row list. Rebuilt (via
/// [`PaletteState::new`]) every time the query changes; selection resets to
/// the first selectable (non-header, non-hint) row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteState {
    pub rows: Vec<Row>,
    pub selected: usize,
    /// #217: index of the first row currently painted. Kept in lockstep
    /// with `selected` by [`PaletteState::move_selection`]; the mouse wheel
    /// (`ui::palette`'s `WM_MOUSEWHEEL` handler) moves it directly via
    /// [`scroll_by`] instead, without touching `selected`.
    pub offset: usize,
}

fn is_selectable(row: &Row) -> bool {
    matches!(row, Row::Action { .. } | Row::Option { enabled: true, .. })
}

impl PaletteState {
    pub fn new(rows: Vec<Row>) -> Self {
        // Rule: a pinned text row is never pre-selected when no name matched
        // (the list then starts with the hint), so Enter does nothing until
        // the user presses Down. Otherwise the first action is selected.
        let selected = match rows.first() {
            Some(Row::Hint(h)) if h == NO_ACTION_MATCH_HINT => 0,
            _ => rows.iter().position(is_selectable).unwrap_or(0),
        };
        let offset = clamp_offset_to_selection(0, selected, rows.len(), MAX_VISIBLE_ROWS);
        Self {
            rows,
            selected,
            offset,
        }
    }

    /// Moves the selection by `delta` (+1 down, -1 up), skipping over
    /// headers/hints, and clamping (not wrapping) at the first/last
    /// selectable row. `delta` may be larger than 1 (PageUp/PageDown use
    /// `MAX_VISIBLE_ROWS`) -- the clamp already handles any magnitude.
    ///
    /// #217: also drags `offset` along via [`clamp_offset_to_selection`], so
    /// every caller (Up, Down, PageUp, PageDown) gets keyboard scrolling for
    /// free instead of having to remember to clamp the viewport itself.
    pub fn move_selection(&mut self, delta: i32) {
        let selectable: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| is_selectable(r))
            .map(|(i, _)| i)
            .collect();
        if selectable.is_empty() {
            return;
        }
        // Nothing selected (the cursor rests on a hint): Down lands on the
        // first action, Up stays put.
        let Some(current_pos) = selectable.iter().position(|&i| i == self.selected) else {
            if delta > 0 {
                self.selected = selectable[0];
                self.offset = clamp_offset_to_selection(
                    self.offset,
                    self.selected,
                    self.rows.len(),
                    MAX_VISIBLE_ROWS,
                );
            }
            return;
        };
        let new_pos = (current_pos as i32 + delta).clamp(0, selectable.len() as i32 - 1);
        self.selected = selectable[new_pos as usize];
        self.offset = clamp_offset_to_selection(
            self.offset,
            self.selected,
            self.rows.len(),
            MAX_VISIBLE_ROWS,
        );
    }

    /// The course prompt's state: the tick rows and the Start row, with the
    /// Start row selected so Enter starts at once.
    pub fn for_course(o: &AcademicOptions) -> Self {
        let rows = course_rows(o);
        let selected = rows.len() - 1;
        Self {
            rows,
            selected,
            offset: 0,
        }
    }

    /// The selected row's tick id, when it is a tick row.
    pub fn selected_option_id(&self) -> Option<&str> {
        match self.rows.get(self.selected) {
            Some(Row::Option { id, .. }) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Space: flips the selected tick row in `o` and rebuilds the rows with
    /// the selection kept. `false` (and nothing changes) when the selected row
    /// is not a tick row, so Space then types a space.
    pub fn toggle_selected(&mut self, o: &mut AcademicOptions) -> bool {
        let Some(id) = self.selected_option_id().map(str::to_string) else {
            return false;
        };
        self.toggle_option(&id, o)
    }

    /// A click on the tick row `id` (also what Space does for the selected one).
    pub fn toggle_option(&mut self, id: &str, o: &mut AcademicOptions) -> bool {
        if !o.toggle(id) {
            return false;
        }
        self.rows = course_rows(o);
        true
    }

    pub fn selected_action_id(&self) -> Option<&str> {
        match self.rows.get(self.selected) {
            Some(Row::Action { id, .. }) => Some(id.as_str()),
            _ => None,
        }
    }
}

/// What Enter posts to the main window (#92): the selected action and the
/// line typed in the query box. Only an action that lists the `text` input
/// reads the line; for any other it is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteRun {
    pub id: String,
    pub line: String,
    /// The ticks, from the Advanced academic course prompt only.
    pub options: Option<AcademicOptions>,
}

/// What handling a key should cause the caller (the Win32 layer) to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteOutcome {
    /// Selection moved (or tried to); repaint the list.
    None,
    /// Enter on a runnable row: dispatch this action id, then hide.
    Run(String),
    /// Esc: hide, no dispatch.
    Hide,
}

/// The whole key-handling state machine in one pure function (AGENTS.md
/// rule 8): given the current state and a recognized key, what happens.
pub fn handle_key(state: &mut PaletteState, key: PaletteKey) -> PaletteOutcome {
    match key {
        PaletteKey::Up => {
            state.move_selection(-1);
            PaletteOutcome::None
        }
        PaletteKey::Down => {
            state.move_selection(1);
            PaletteOutcome::None
        }
        // #217: a page is `MAX_VISIBLE_ROWS` selectable positions -- an
        // approximation (headers/hints in between mean a literal page of
        // ROWS is not always exactly `MAX_VISIBLE_ROWS` selectable actions),
        // but `move_selection`'s existing clamp already makes this safe at
        // any magnitude, and it means PageDown always covers at least one
        // full screen's worth of rows.
        PaletteKey::PageUp => {
            state.move_selection(-(MAX_VISIBLE_ROWS as i32));
            PaletteOutcome::None
        }
        PaletteKey::PageDown => {
            state.move_selection(MAX_VISIBLE_ROWS as i32);
            PaletteOutcome::None
        }
        PaletteKey::Enter => match state.selected_action_id() {
            Some(id) => PaletteOutcome::Run(id.to_string()),
            // Enter on a tick row starts too (the Start row is the only thing
            // the course prompt runs).
            None if state.selected_option_id().is_some() => {
                PaletteOutcome::Run(ACADEMIC_COURSE_ACTION_ID.to_string())
            }
            None => PaletteOutcome::None,
        },
        PaletteKey::Escape => PaletteOutcome::Hide,
    }
}

// ---------------------------------------------------------------------------
// Dispatch table: action id -> the same entry point the tray item uses
// ---------------------------------------------------------------------------

/// Closed set of everywhere Enter can route to. `ui::palette`'s Win32 layer
/// matches this to call the exact `App` method the tray already calls for
/// that id -- never a second, palette-only code path. `Generic` (#242) is
/// the one open-ended arm: any action id that is not one of the six fixed
/// built-ins or two tray-only utilities still routes somewhere runnable,
/// through `App::run_generic_action`'s own generic Look/Propose/Confirm/Do
/// plumbing (schema + executor resolved from the action's own record at
/// dispatch time, not baked into this enum).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchTarget {
    CheckMyWork,
    ExtractText,
    ReadQr,
    AddToCalendar,
    ReviewEmail,
    /// "Fix spelling and grammar" (#1274): shares the review flow, own cards.
    FixSpelling,
    FillForm,
    CalculateSelection,
    CopyRegion,
    /// "Relative dates to real dates" (#336): finds the phrases locally, no
    /// model, so it has its own arm like the other model-free built-ins.
    ResolveDates,
    /// Any other action id (#242): a user-authored `actions.toml` entry,
    /// carried by value so `App::dispatch_palette_action` can look the
    /// action back up by id without a second table.
    Generic(String),
}

/// The one lookup from a palette row's action id to what running it means.
/// Every built-in id and the two tray-only utilities route to their own
/// named arm; everything else (#242) routes to `Generic`, never `None` --
/// the palette only ever shows ids `actions::load_actions` actually
/// resolved (see `catalogue`), so there is no id left that has nowhere to
/// go.
///
/// Every named arm above is asserted to produce its own exact,
/// non-`Generic` `DispatchTarget` by `dispatch_covers_every_built_in_action`
/// below, so a built-in added to `actions::builtin_actions()` (or a new
/// tray-only utility) without a matching arm here fails a test instead of
/// silently falling through to the generic path and losing its dedicated
/// dispatch (the "wired to nothing" shape AGENTS.md rule 8 calls out).
pub fn dispatch_target_for(action_id: &str) -> Option<DispatchTarget> {
    match action_id {
        crate::actions::DEFAULT_ACTION_ID => Some(DispatchTarget::CheckMyWork),
        crate::actions::EXTRACT_TEXT_ACTION_ID => Some(DispatchTarget::ExtractText),
        crate::actions::READ_QR_ACTION_ID => Some(DispatchTarget::ReadQr),
        crate::actions::calendar::ACTION_ID => Some(DispatchTarget::AddToCalendar),
        crate::actions::review_email::ACTION_ID => Some(DispatchTarget::ReviewEmail),
        crate::actions::fix_spelling::ACTION_ID => Some(DispatchTarget::FixSpelling),
        crate::actions::fill_form::ACTION_ID => Some(DispatchTarget::FillForm),
        crate::actions::relative_dates::ACTION_ID => Some(DispatchTarget::ResolveDates),
        CALCULATE_SELECTION_ACTION_ID => Some(DispatchTarget::CalculateSelection),
        COPY_REGION_ACTION_ID => Some(DispatchTarget::CopyRegion),
        _ => Some(DispatchTarget::Generic(action_id.to_string())),
    }
}

/// Whether `action_id` needs a model to run, the single rule
/// [`catalogue`] uses to fill [`PaletteAction::requires_model`]. A small,
/// explicit id list rather than deriving it from `Action::proposal` (empty
/// vs. non-empty): the two tray-only utilities have no `Action` at all to
/// read a proposal from, so one list covering every id (built-in or
/// utility) is the only place this fact can live without splitting the rule
/// across two different lookups.
///
/// "Fill this form" (#132) is listed as model-free: it maps from the profile
/// on this PC when no provider is ready. This flag only matters when no model
/// is configured (`grouped_rows` ignores it otherwise), so with a provider
/// ready the action is not singled out as a free one.
fn action_requires_model(action_id: &str) -> bool {
    let model_free = action_id == crate::actions::EXTRACT_TEXT_ACTION_ID
        || action_id == crate::actions::READ_QR_ACTION_ID
        || action_id == CALCULATE_SELECTION_ACTION_ID
        || action_id == COPY_REGION_ACTION_ID
        || action_id == crate::actions::fill_form::ACTION_ID
        || action_id == crate::actions::relative_dates::ACTION_ID
        // #809: marks a word with no model (listed in debug builds only).
        || action_id == crate::actions::overlay_debug::ACTION_ID;
    !model_free
}

/// Builds the palette's catalogue from already-resolved, already-visible
/// actions (`actions::load_actions()`'s return value) plus the two
/// tray-only utilities, which have no `Action` entry to resolve from.
pub fn catalogue(resolved: &[crate::actions::Resolved]) -> Vec<PaletteAction> {
    let mut out: Vec<PaletteAction> = resolved
        .iter()
        .map(|r| PaletteAction {
            id: r.action.id.clone(),
            name: r.action.name.clone(),
            group: r.action.group.clone(),
            requires_model: action_requires_model(&r.action.id),
            effect: effect_for_executor(&r.action.executor),
            takes_text: r.action.inputs.contains(&crate::actions::InputKind::Text),
        })
        .collect();
    out.push(PaletteAction {
        id: CALCULATE_SELECTION_ACTION_ID.to_string(),
        name: "Calculate selection".to_string(),
        group: None,
        requires_model: false,
        effect: Effect::None,
        takes_text: false,
    });
    out.push(PaletteAction {
        id: COPY_REGION_ACTION_ID.to_string(),
        name: "Copy region to clipboard".to_string(),
        group: None,
        requires_model: false,
        effect: Effect::Clipboard,
        takes_text: false,
    });
    out
}

// ---------------------------------------------------------------------------
// Footer
// ---------------------------------------------------------------------------

/// Display name for a `"<provider>:<model>"` label: `gpt-5.5` -> `GPT-5.5`,
/// `claude-opus-4-8` -> `Claude Opus 4.8`, `gemini-3.8-flash` -> `Gemini 3.8
/// Flash`. Anything unrecognised (Ollama tags, compat models) falls back to
/// the model id without the provider prefix, or the raw string.
pub(crate) fn friendly_model_name(provider_model: &str) -> String {
    let model = provider_model
        .split_once(':')
        .map(|(_, model)| model)
        .unwrap_or(provider_model);

    if model.is_empty() {
        return provider_model.to_string();
    }

    if let Some(rest) = model.strip_prefix("gpt-") {
        return format!("GPT-{rest}");
    }

    if let Some(rest) = model.strip_prefix("claude-") {
        let parts: Vec<&str> = rest.split('-').collect();

        let (words, version) = if parts.len() >= 3
            && parts[parts.len() - 1].chars().all(|c| c.is_ascii_digit())
            && parts[parts.len() - 2].chars().all(|c| c.is_ascii_digit())
        {
            (
                &parts[..parts.len() - 2],
                Some(format!(
                    "{}.{}",
                    parts[parts.len() - 2],
                    parts[parts.len() - 1]
                )),
            )
        } else if parts.len() >= 2 && parts[parts.len() - 1].chars().all(|c| c.is_ascii_digit()) {
            (
                &parts[..parts.len() - 1],
                Some(parts[parts.len() - 1].to_string()),
            )
        } else {
            (&parts[..], None)
        };

        let name = words
            .iter()
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        return match version {
            Some(version) => format!("Claude {name} {version}"),
            None => format!("Claude {name}"),
        };
    }

    if let Some(rest) = model.strip_prefix("gemini-") {
        return rest
            .split('-')
            .fold("Gemini".to_string(), |mut result, word| {
                result.push(' ');
                let mut chars = word.chars();
                if let Some(first) = chars.next() {
                    result.push_str(&first.to_uppercase().collect::<String>());
                    result.push_str(chars.as_str());
                }
                result
            });
    }

    model.to_string()
}

/// #228: the card's footer line when a fallback answered, e.g. `"Answered by
/// gemma3:4b (GPT-5.5 was unavailable)"`. Both arguments are
/// `"<provider>:<model>"` labels. No em dash (rule 11).
pub fn fallback_footer(answered: &str, first_choice: &str) -> String {
    format!(
        "Answered by {} ({} was unavailable)",
        friendly_model_name(answered),
        friendly_model_name(first_choice)
    )
}

/// `"Auto · GPT-5.5"`, or just `"Offline"` when `provider_model` is `None`
/// (nothing configured / ready). No em dash (rule 11).
pub fn footer_line(mode_label: &str, provider_model: Option<&str>) -> String {
    match provider_model {
        Some(pm) => {
            let friendly_name = friendly_model_name(pm);
            format!("{mode_label} · {friendly_name}")
        }
        None => mode_label.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(id: &str, name: &str, group: Option<&str>, requires_model: bool) -> PaletteAction {
        PaletteAction {
            id: id.to_string(),
            name: name.to_string(),
            group: group.map(|g| g.to_string()),
            requires_model,
            effect: Effect::None,
            takes_text: false,
        }
    }

    // -- scroll_thumb (#883) ---------------------------------------------

    #[test]
    fn no_thumb_when_every_row_fits() {
        assert_eq!(scroll_thumb(0, 12, 12, 312, 24), None);
        assert_eq!(scroll_thumb(0, 3, 12, 312, 24), None);
        assert_eq!(scroll_thumb(0, 0, 12, 312, 24), None);
        assert_eq!(scroll_thumb(0, 20, 0, 312, 24), None);
        assert_eq!(scroll_thumb(0, 20, 12, 0, 24), None);
    }

    #[test]
    fn the_thumb_is_the_visible_share_of_the_track() {
        // 24 rows, 12 visible: half the track.
        assert_eq!(scroll_thumb(0, 24, 12, 312, 24), Some((0, 156)));
    }

    #[test]
    fn the_thumb_touches_the_top_at_offset_zero_and_the_bottom_at_the_end() {
        let (top, len) = scroll_thumb(0, 30, 12, 312, 24).unwrap();
        assert_eq!(top, 0);
        let (top, len2) = scroll_thumb(18, 30, 12, 312, 24).unwrap();
        assert_eq!(len, len2);
        assert_eq!(top + len2, 312);
        // Past the end is the end.
        assert_eq!(
            scroll_thumb(99, 30, 12, 312, 24),
            scroll_thumb(18, 30, 12, 312, 24)
        );
    }

    #[test]
    fn the_thumb_moves_down_with_the_offset_and_stays_in_the_track() {
        let mut last = 0;
        for offset in 0..=88 {
            let (top, len) = scroll_thumb(offset, 100, 12, 312, 24).unwrap();
            assert!(top >= last, "offset {offset}");
            assert!(top >= 0 && top + len <= 312, "offset {offset}");
            last = top;
        }
    }

    #[test]
    fn a_very_long_list_still_gets_a_thumb_you_can_see() {
        let (_, len) = scroll_thumb(0, 5000, 12, 312, 24).unwrap();
        assert_eq!(len, 24);
        // A track shorter than the minimum: the thumb is the whole track.
        let (top, len) = scroll_thumb(0, 5000, 12, 10, 24).unwrap();
        assert_eq!((top, len), (0, 10));
    }

    // -- fuzzy_score ---------------------------------------------------

    #[test]
    fn empty_query_matches_everything_with_zero_score() {
        assert_eq!(fuzzy_score("", "Check my work"), Some(0));
        assert_eq!(fuzzy_score("   ", "Check my work"), Some(0));
    }

    #[test]
    fn non_subsequence_does_not_match() {
        assert_eq!(fuzzy_score("xyz", "Check my work"), None);
        assert_eq!(fuzzy_score("workcheck", "Check my work"), None);
    }

    #[test]
    fn subsequence_out_of_order_characters_do_not_match() {
        // 'k' before 'c' -- not a subsequence of "Check".
        assert_eq!(fuzzy_score("kc", "Check"), None);
    }

    #[test]
    fn case_insensitive_match() {
        assert!(fuzzy_score("CHECK", "check my work").is_some());
        assert!(fuzzy_score("check", "CHECK MY WORK").is_some());
    }

    #[test]
    fn prefix_match_scores_higher_than_mid_string_match() {
        let prefix = fuzzy_score("che", "Check my work").unwrap();
        let mid = fuzzy_score("y wo", "Check my work").unwrap();
        assert!(prefix > mid, "prefix={prefix} should beat mid-string={mid}");
    }

    #[test]
    fn word_start_bonus_beats_a_match_with_no_word_starts() {
        // "cw": 'C' at position 0 (word start, prefix) + 'w' at the start of
        // "work" (word start) -- both bonuses.
        let word_starts = fuzzy_score("cw", "Check work").unwrap();
        // "cw" against "acbw": 'c' matches mid-word (not position 0, not
        // after a space), 'w' matches mid-word too -- no word-start bonus,
        // no prefix bonus.
        let no_word_starts = fuzzy_score("cw", "acbw").unwrap();
        assert!(
            word_starts > no_word_starts,
            "word_starts={word_starts} should beat no_word_starts={no_word_starts}"
        );
    }

    #[test]
    fn exact_prefix_beats_non_prefix_subsequence_of_equal_length() {
        let exact_prefix = fuzzy_score("add", "Add to calendar").unwrap();
        let non_prefix = fuzzy_score("add", "Copy add region").unwrap();
        assert!(exact_prefix > non_prefix);
    }

    // -- build_rows: grouping / ordering (#199) -------------------------

    #[test]
    fn empty_query_groups_by_group_with_headers_in_first_seen_order() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Add to calendar", Some("Work"), true),
            action("c", "Define word", Some("Study"), true),
        ];
        let rows = build_rows(&actions, "", true);
        assert_eq!(
            rows,
            vec![
                Row::Header("Study".to_string()),
                Row::Action {
                    id: "a".into(),
                    name: "Check my work".into(),
                    score: 0
                },
                Row::Action {
                    id: "c".into(),
                    name: "Define word".into(),
                    score: 0
                },
                Row::Header("Work".to_string()),
                Row::Action {
                    id: "b".into(),
                    name: "Add to calendar".into(),
                    score: 0
                },
            ]
        );
    }

    #[test]
    fn empty_query_ungrouped_actions_have_no_header_and_come_first() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Calculate selection", None, false),
        ];
        let rows = build_rows(&actions, "", true);
        assert_eq!(
            rows[0],
            Row::Action {
                id: "b".into(),
                name: "Calculate selection".into(),
                score: 0
            }
        );
        assert!(rows.contains(&Row::Header("Study".to_string())));
    }

    #[test]
    fn typing_a_query_produces_a_flat_list_with_no_headers() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Add to calendar", Some("Work"), true),
        ];
        let rows = build_rows(&actions, "check", true);
        assert!(!rows.iter().any(|r| matches!(r, Row::Header(_))));
        assert!(!rows.iter().any(|r| matches!(r, Row::Hint(_))));
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn typing_a_query_ranks_by_score_descending() {
        let actions = vec![
            action("a", "Add to calendar", None, true),
            action("b", "Calculate selection", None, false),
        ];
        // "ca" is a prefix of "Calculate selection" but not of "Add to
        // calendar" (it matches mid-string there via "...calendar" 'c','a').
        let rows = build_rows(&actions, "ca", true);
        let ids: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                Row::Action { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids[0], "b", "prefix match must rank first: {rows:?}");
    }

    fn text_action(id: &str, name: &str) -> PaletteAction {
        PaletteAction {
            takes_text: true,
            ..action(id, name, None, true)
        }
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Action { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_question_that_matches_no_name_still_lists_the_actions_that_take_text() {
        let actions = [
            action("a", "Check my work", None, true),
            text_action("t", "Ask my documents"),
        ];
        let rows = build_rows(&actions, "when did I start at Acme?", true);
        assert_eq!(ids(&rows), ["t"]);
        assert_eq!(rows[0], Row::Hint(NO_ACTION_MATCH_HINT.to_string()));
        assert!(!NO_ACTION_MATCH_HINT.contains('\u{2014}'));
    }

    #[test]
    fn a_pinned_row_is_not_preselected_when_no_name_matches() {
        let actions = [
            action("a", "Check my work", None, true),
            text_action("t", "Ask my documents"),
        ];
        let mut state = PaletteState::new(build_rows(&actions, "wire money to X", true));
        assert_eq!(state.selected_action_id(), None);
        // Enter with nothing selected runs nothing.
        assert_eq!(
            handle_key(&mut state, PaletteKey::Enter),
            PaletteOutcome::None
        );
        // Up stays put, Down selects the pinned row, then Enter runs it.
        handle_key(&mut state, PaletteKey::Up);
        assert_eq!(state.selected_action_id(), None);
        handle_key(&mut state, PaletteKey::Down);
        assert_eq!(state.selected_action_id(), Some("t"));
        assert_eq!(
            handle_key(&mut state, PaletteKey::Enter),
            PaletteOutcome::Run("t".to_string())
        );
    }

    #[test]
    fn with_name_matches_the_first_match_is_selected_and_pinned_rows_follow() {
        let actions = [
            action("a", "Ask a friend", None, true),
            text_action("z", "Zebra answers"),
        ];
        let rows = build_rows(&actions, "friend", true);
        assert!(!rows.iter().any(|r| matches!(r, Row::Hint(_))));
        let state = PaletteState::new(rows);
        assert_eq!(state.selected_action_id(), Some("a"));
    }

    #[test]
    fn text_actions_follow_the_matches_and_are_never_listed_twice() {
        let actions = [
            action("a", "Ask a friend", None, true),
            text_action("z", "Zebra answers"),
            text_action("t", "Ask my documents"),
        ];
        // "ask" matches "Ask a friend" and "Ask my documents"; "Zebra answers"
        // is added after them, in name order, and "t" is not repeated.
        let rows = build_rows(&actions, "ask", true);
        assert_eq!(ids(&rows), ["a", "t", "z"]);
        let again = build_rows(&actions, "ask", true);
        assert_eq!(rows, again);
    }

    #[test]
    fn with_no_text_action_an_unmatched_line_still_shows_the_hint() {
        let actions = [action("a", "Check my work", None, true)];
        assert_eq!(
            build_rows(&actions, "when did I start?", true),
            vec![Row::Hint(NO_MATCHES_HINT.to_string())]
        );
    }

    #[test]
    fn the_catalogue_marks_exactly_the_actions_that_list_text() {
        let resolved: Vec<crate::actions::Resolved> = crate::actions::builtin_actions()
            .into_iter()
            .map(|action| crate::actions::Resolved {
                action,
                origin: crate::actions::Origin::Builtin,
            })
            .collect();
        let cat = catalogue(&resolved);
        let text: Vec<&str> = cat
            .iter()
            .filter(|a| a.takes_text)
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(text, [crate::actions::knowledge_answer::ACTION_ID]);
    }

    #[test]
    fn typing_a_query_that_matches_nothing_shows_the_no_matches_hint() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Add to calendar", Some("Work"), true),
        ];
        let rows = build_rows(&actions, "zzz", true);
        assert_eq!(rows, vec![Row::Hint(NO_MATCHES_HINT.to_string())]);
    }

    #[test]
    fn typing_a_query_that_matches_something_shows_no_hint() {
        let actions = vec![action("a", "Check my work", Some("Study"), true)];
        let rows = build_rows(&actions, "check", true);
        assert!(!rows.iter().any(|r| matches!(r, Row::Hint(_))));
    }

    // -- build_rows: no-model ordering (#132) ----------------------------

    #[test]
    fn no_model_configured_lists_model_free_actions_first_then_a_hint() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Copy text from screen", Some("Work"), false),
            action("c", "Calculate selection", None, false),
        ];
        let rows = build_rows(&actions, "", false);
        // First two rows: the model-free actions, in catalogue order, no
        // header.
        assert_eq!(
            rows[0],
            Row::Action {
                id: "b".into(),
                name: "Copy text from screen".into(),
                score: 0
            }
        );
        assert_eq!(
            rows[1],
            Row::Action {
                id: "c".into(),
                name: "Calculate selection".into(),
                score: 0
            }
        );
        assert_eq!(rows[2], Row::Hint(NO_MODEL_HINT.to_string()));
        // The gated action still appears, grouped, after the hint.
        assert!(rows.contains(&Row::Header("Study".to_string())));
        assert!(rows.contains(&Row::Action {
            id: "a".into(),
            name: "Check my work".into(),
            score: 0
        }));
    }

    #[test]
    fn model_configured_has_no_hint_and_no_free_gated_split() {
        let actions = vec![
            action("a", "Check my work", Some("Study"), true),
            action("b", "Copy text from screen", Some("Work"), false),
        ];
        let rows = build_rows(&actions, "", true);
        assert!(!rows.iter().any(|r| matches!(r, Row::Hint(_))));
    }

    #[test]
    fn hint_appears_even_when_there_are_no_free_actions() {
        let actions = vec![action("a", "Check my work", Some("Study"), true)];
        let rows = build_rows(&actions, "", false);
        assert!(rows.iter().any(|r| matches!(r, Row::Hint(_))));
    }

    // -- key handling state machine --------------------------------------

    #[test]
    fn palette_key_from_vk_recognizes_the_six_keys() {
        assert_eq!(palette_key_from_vk(0x26), Some(PaletteKey::Up));
        assert_eq!(palette_key_from_vk(0x28), Some(PaletteKey::Down));
        assert_eq!(palette_key_from_vk(0x21), Some(PaletteKey::PageUp));
        assert_eq!(palette_key_from_vk(0x22), Some(PaletteKey::PageDown));
        assert_eq!(palette_key_from_vk(0x0D), Some(PaletteKey::Enter));
        assert_eq!(palette_key_from_vk(0x1B), Some(PaletteKey::Escape));
        assert_eq!(palette_key_from_vk(0x41), None); // 'A', ordinary typing
    }

    fn three_action_rows() -> Vec<Row> {
        vec![
            Row::Header("Study".to_string()),
            Row::Action {
                id: "a".into(),
                name: "A".into(),
                score: 0,
            },
            Row::Action {
                id: "b".into(),
                name: "B".into(),
                score: 0,
            },
            Row::Header("Work".to_string()),
            Row::Action {
                id: "c".into(),
                name: "C".into(),
                score: 0,
            },
        ]
    }

    #[test]
    fn new_state_selects_the_first_selectable_row_not_a_header() {
        let state = PaletteState::new(three_action_rows());
        assert_eq!(state.selected_action_id(), Some("a"));
    }

    #[test]
    fn down_moves_past_headers_to_the_next_action() {
        let mut state = PaletteState::new(three_action_rows());
        let outcome = handle_key(&mut state, PaletteKey::Down);
        assert_eq!(outcome, PaletteOutcome::None);
        assert_eq!(state.selected_action_id(), Some("b"));
        handle_key(&mut state, PaletteKey::Down);
        assert_eq!(
            state.selected_action_id(),
            Some("c"),
            "must skip the 'Work' header"
        );
    }

    #[test]
    fn down_clamps_at_the_last_action_no_wraparound() {
        let mut state = PaletteState::new(three_action_rows());
        for _ in 0..10 {
            handle_key(&mut state, PaletteKey::Down);
        }
        assert_eq!(state.selected_action_id(), Some("c"));
    }

    #[test]
    fn up_clamps_at_the_first_action_no_wraparound() {
        let mut state = PaletteState::new(three_action_rows());
        for _ in 0..10 {
            handle_key(&mut state, PaletteKey::Up);
        }
        assert_eq!(state.selected_action_id(), Some("a"));
    }

    #[test]
    fn enter_on_a_selected_action_returns_run_with_its_id() {
        let mut state = PaletteState::new(three_action_rows());
        handle_key(&mut state, PaletteKey::Down);
        let outcome = handle_key(&mut state, PaletteKey::Enter);
        assert_eq!(outcome, PaletteOutcome::Run("b".to_string()));
    }

    #[test]
    fn escape_returns_hide() {
        let mut state = PaletteState::new(three_action_rows());
        assert_eq!(
            handle_key(&mut state, PaletteKey::Escape),
            PaletteOutcome::Hide
        );
    }

    #[test]
    fn enter_with_no_selectable_rows_is_a_no_op_not_a_panic() {
        let mut state = PaletteState::new(vec![Row::Header("Empty".to_string())]);
        assert_eq!(
            handle_key(&mut state, PaletteKey::Enter),
            PaletteOutcome::None
        );
        assert_eq!(
            handle_key(&mut state, PaletteKey::Down),
            PaletteOutcome::None
        );
    }

    // -- viewport math (#217) -----------------------------------------------

    #[test]
    fn clamp_offset_to_selection_is_zero_when_everything_fits() {
        assert_eq!(clamp_offset_to_selection(0, 5, 10, 12), 0);
        assert_eq!(clamp_offset_to_selection(3, 5, 10, 10), 0);
    }

    #[test]
    fn clamp_offset_to_selection_scrolls_down_to_reveal_a_selection_below_the_window() {
        // 20 rows, 5 visible, selection at row 10: offset must move so row
        // 10 is the LAST visible row (minimum movement, no re-centering).
        assert_eq!(clamp_offset_to_selection(0, 10, 20, 5), 6);
    }

    #[test]
    fn clamp_offset_to_selection_scrolls_up_to_reveal_a_selection_above_the_window() {
        // Viewport currently at rows 10..15; selection jumps to row 2.
        assert_eq!(clamp_offset_to_selection(10, 2, 20, 5), 2);
    }

    #[test]
    fn clamp_offset_to_selection_leaves_the_offset_alone_when_selection_is_already_visible() {
        assert_eq!(clamp_offset_to_selection(4, 6, 20, 5), 4);
    }

    #[test]
    fn clamp_offset_to_selection_never_scrolls_past_the_last_page() {
        // 20 rows, 5 visible: max_offset is 15. A selection at the very
        // last row (19) must not push offset past 15.
        assert_eq!(clamp_offset_to_selection(0, 19, 20, 5), 15);
    }

    #[test]
    fn clamp_offset_to_selection_zero_visible_rows_never_divides_by_zero() {
        assert_eq!(clamp_offset_to_selection(3, 1, 20, 0), 0);
    }

    #[test]
    fn scroll_by_moves_the_viewport_without_touching_selection() {
        assert_eq!(scroll_by(5, 1, 20, 5), 6);
        assert_eq!(scroll_by(5, -1, 20, 5), 4);
    }

    #[test]
    fn scroll_by_clamps_to_the_first_and_last_page() {
        assert_eq!(scroll_by(0, -1, 20, 5), 0);
        assert_eq!(scroll_by(15, 1, 20, 5), 15);
    }

    #[test]
    fn four_small_wheel_deltas_make_one_notch() {
        let mut r = 0;
        assert_eq!(wheel_notches(&mut r, 30), 0);
        assert_eq!(wheel_notches(&mut r, 30), 0);
        assert_eq!(wheel_notches(&mut r, 30), 0);
        assert_eq!(wheel_notches(&mut r, 30), 1);
        assert_eq!(r, 0);
    }

    #[test]
    fn a_whole_notch_and_big_deltas_still_work() {
        let mut r = 0;
        assert_eq!(wheel_notches(&mut r, 120), 1);
        assert_eq!(wheel_notches(&mut r, -120), -1);
        assert_eq!(wheel_notches(&mut r, 240), 2);
        assert_eq!(wheel_notches(&mut r, -150), -1);
        assert_eq!(r, -30, "the leftover is kept");
    }

    #[test]
    fn a_wheel_direction_change_drops_the_leftover() {
        let mut r = 0;
        assert_eq!(wheel_notches(&mut r, 90), 0);
        // Down 60 must not first cancel the 90 up: it starts afresh.
        assert_eq!(wheel_notches(&mut r, -60), 0);
        assert_eq!(r, -60);
        assert_eq!(wheel_notches(&mut r, -60), -1);
    }

    #[test]
    fn a_trailing_or_leading_space_does_not_change_the_match() {
        assert_eq!(
            fuzzy_score("check my work ", "Check my work"),
            fuzzy_score("check my work", "Check my work")
        );
        assert!(fuzzy_score(" check my work", "Check my work").is_some());
        assert_eq!(fuzzy_score("  ", "Check my work"), Some(0));
    }

    #[test]
    fn scroll_by_is_zero_when_everything_fits() {
        assert_eq!(scroll_by(0, 5, 10, 12), 0);
    }

    /// #217's Done-when: a catalogue of 20+ visible actions is fully
    /// reachable by keyboard, and the selection stays inside the viewport
    /// as it moves past row `MAX_VISIBLE_ROWS`.
    fn twenty_ungrouped_rows() -> Vec<Row> {
        (0..20)
            .map(|i| Row::Action {
                id: format!("action-{i}"),
                name: format!("Action {i}"),
                score: 0,
            })
            .collect()
    }

    #[test]
    fn down_past_max_visible_rows_scrolls_the_viewport_into_view() {
        let mut state = PaletteState::new(twenty_ungrouped_rows());
        assert_eq!(state.offset, 0);
        for _ in 0..15 {
            handle_key(&mut state, PaletteKey::Down);
        }
        assert_eq!(state.selected, 15);
        // Row 15 must be inside [offset, offset + MAX_VISIBLE_ROWS).
        assert!(state.offset <= 15 && 15 < state.offset + MAX_VISIBLE_ROWS);
        assert!(state.offset > 0, "viewport must have scrolled");
    }

    #[test]
    fn page_down_then_page_up_returns_to_the_top_of_the_viewport() {
        let mut state = PaletteState::new(twenty_ungrouped_rows());
        handle_key(&mut state, PaletteKey::PageDown);
        assert_eq!(state.selected, MAX_VISIBLE_ROWS);
        assert!(state.offset > 0);
        handle_key(&mut state, PaletteKey::PageUp);
        assert_eq!(state.selected, 0);
        assert_eq!(state.offset, 0);
    }

    #[test]
    fn page_down_clamps_at_the_last_row_no_panic() {
        let mut state = PaletteState::new(twenty_ungrouped_rows());
        for _ in 0..5 {
            handle_key(&mut state, PaletteKey::PageDown);
        }
        assert_eq!(state.selected, 19);
        assert_eq!(state.offset, 20 - MAX_VISIBLE_ROWS);
    }

    // -- dispatch table: every built-in, tested (rule 8) ------------------

    /// Every built-in action id (from `actions::builtin_actions()`) and
    /// both tray-only utility ids must route to their OWN named
    /// `DispatchTarget` arm, never to `Generic` -- `Generic` is only for an
    /// id nothing above special-cases (#242). `is_some()` alone stopped
    /// being a meaningful assertion once `dispatch_target_for`'s `_` arm
    /// started returning `Some(Generic(..))` for everything: this asserts
    /// the exact expected value per id instead, so a built-in that
    /// regresses to the generic path (silently losing its dedicated
    /// dispatch, e.g. its own preview headline or a fixed-name executor)
    /// fails this test instead of passing it vacuously.
    #[test]
    fn dispatch_covers_every_built_in_action() {
        // Built-ins that run through the generic path on purpose: they need
        // nothing a plain `actions.toml` entry lacks.
        let generic_on_purpose = [
            crate::actions::action_items::ACTION_ID,
            crate::actions::table::ACTION_ID,
            crate::actions::chart_table::ACTION_ID,
            crate::actions::receipt::ACTION_ID,
            crate::actions::explain_error::ACTION_ID,
            crate::actions::define_word::ACTION_ID,
            crate::actions::translate::ACTION_ID,
            crate::actions::code_actions::EXPLAIN_ID,
            crate::actions::code_actions::FIX_ID,
            crate::actions::code_actions::TESTS_ID,
            crate::actions::rewrite_tone::SHORTER_ID,
            crate::actions::rewrite_tone::FRIENDLIER_ID,
            crate::actions::rewrite_tone::FORMAL_ID,
            crate::actions::rewrite_tone::SIMPLIFY_ID,
            crate::actions::page_summary::ACTION_ID,
            crate::actions::describe_image::ACTION_ID,
            crate::actions::explain_screen::ACTION_ID,
            crate::actions::link_summary::ACTION_ID,
            crate::actions::convert_times::ACTION_ID,
            crate::actions::scam_check::ACTION_ID,
            crate::actions::jargon::ACTION_ID,
            crate::actions::contact::ACTION_ID,
            crate::actions::knowledge_answer::ACTION_ID,
        ];
        for a in crate::actions::builtin_actions() {
            if generic_on_purpose.contains(&a.id.as_str()) {
                continue;
            }
            assert!(
                !matches!(dispatch_target_for(&a.id), Some(DispatchTarget::Generic(_))),
                "built-in action {:?} dispatches generically -- it lost its own named \
                 DispatchTarget arm",
                a.id
            );
        }
        assert_eq!(
            dispatch_target_for(crate::actions::DEFAULT_ACTION_ID),
            Some(DispatchTarget::CheckMyWork)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::EXTRACT_TEXT_ACTION_ID),
            Some(DispatchTarget::ExtractText)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::calendar::ACTION_ID),
            Some(DispatchTarget::AddToCalendar)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::review_email::ACTION_ID),
            Some(DispatchTarget::ReviewEmail)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::fix_spelling::ACTION_ID),
            Some(DispatchTarget::FixSpelling)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::fill_form::ACTION_ID),
            Some(DispatchTarget::FillForm)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::READ_QR_ACTION_ID),
            Some(DispatchTarget::ReadQr)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::relative_dates::ACTION_ID),
            Some(DispatchTarget::ResolveDates)
        );
        assert_eq!(
            dispatch_target_for(CALCULATE_SELECTION_ACTION_ID),
            Some(DispatchTarget::CalculateSelection)
        );
        assert_eq!(
            dispatch_target_for(COPY_REGION_ACTION_ID),
            Some(DispatchTarget::CopyRegion)
        );
    }

    #[test]
    fn dispatch_targets_are_the_expected_distinct_values() {
        assert_eq!(
            dispatch_target_for(crate::actions::DEFAULT_ACTION_ID),
            Some(DispatchTarget::CheckMyWork)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::EXTRACT_TEXT_ACTION_ID),
            Some(DispatchTarget::ExtractText)
        );
        assert_eq!(
            dispatch_target_for(crate::actions::calendar::ACTION_ID),
            Some(DispatchTarget::AddToCalendar)
        );
    }

    /// #242: an id `dispatch_target_for` does not special-case is no longer
    /// a dead end -- it routes to `Generic`, carrying the id along so
    /// `App::dispatch_palette_action` can look the action back up and run
    /// it through the generic Look/Propose/Confirm/Do path. This test
    /// replaces `unknown_action_id_dispatches_to_nothing_not_a_panic`,
    /// which asserted the bug this issue reports (a user-authored
    /// `actions.toml` id parsing, displaying and then silently no-opping on
    /// Enter).
    #[test]
    fn unknown_action_id_dispatches_generically_instead_of_to_nothing() {
        assert_eq!(
            dispatch_target_for("translate-to-clipboard"),
            Some(DispatchTarget::Generic(
                "translate-to-clipboard".to_string()
            ))
        );
        assert_eq!(
            dispatch_target_for("not-a-real-action"),
            Some(DispatchTarget::Generic("not-a-real-action".to_string()))
        );
    }

    // -- catalogue ---------------------------------------------------------

    #[test]
    fn catalogue_includes_every_resolved_action_plus_the_two_utilities() {
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        let cat = catalogue(&resolved);
        assert!(cat
            .iter()
            .any(|a| a.id == crate::actions::DEFAULT_ACTION_ID));
        assert!(cat.iter().any(|a| a.id == CALCULATE_SELECTION_ACTION_ID));
        assert!(cat.iter().any(|a| a.id == COPY_REGION_ACTION_ID));
        assert_eq!(cat.len(), resolved.len() + 2);
    }

    #[test]
    fn the_debug_overlay_action_needs_no_model() {
        assert!(!action_requires_model(
            crate::actions::overlay_debug::ACTION_ID
        ));
    }

    #[test]
    fn catalogue_marks_model_free_actions_correctly() {
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        let cat = catalogue(&resolved);
        let check_my_work = cat
            .iter()
            .find(|a| a.id == crate::actions::DEFAULT_ACTION_ID)
            .unwrap();
        assert!(check_my_work.requires_model);
        let extract_text = cat
            .iter()
            .find(|a| a.id == crate::actions::EXTRACT_TEXT_ACTION_ID)
            .unwrap();
        assert!(!extract_text.requires_model);
        let read_qr = cat
            .iter()
            .find(|a| a.id == crate::actions::READ_QR_ACTION_ID)
            .expect("read-qr-code is in the catalogue");
        assert!(!read_qr.requires_model, "#313: decodes locally, no model");
        let calc = cat
            .iter()
            .find(|a| a.id == CALCULATE_SELECTION_ACTION_ID)
            .unwrap();
        assert!(!calc.requires_model);
        let fill = cat
            .iter()
            .find(|a| a.id == crate::actions::fill_form::ACTION_ID)
            .expect("fill-this-form is in the catalogue");
        assert!(!fill.requires_model, "#132: maps locally with no model");
        let dates = cat
            .iter()
            .find(|a| a.id == crate::actions::relative_dates::ACTION_ID)
            .expect("resolve-relative-dates is in the catalogue");
        assert!(!dates.requires_model, "#336: resolves locally, no model");
    }

    /// #306: the `effect` column. A clipboard writer is never key-picked, a
    /// preview needs Enter, a read-only action changes nothing.
    #[test]
    fn catalogue_effect_column_for_the_built_ins() {
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        let cat = catalogue(&resolved);
        let effect = |id: &str| {
            cat.iter()
                .find(|a| a.id == id)
                .unwrap_or_else(|| panic!("{id} is in the catalogue"))
                .effect
        };
        assert_eq!(effect(crate::actions::DEFAULT_ACTION_ID), Effect::None);
        assert_eq!(
            effect(crate::actions::explain_screen::ACTION_ID),
            Effect::None
        );
        assert_eq!(
            effect(crate::actions::EXTRACT_TEXT_ACTION_ID),
            Effect::Clipboard
        );
        assert_eq!(effect(crate::actions::READ_QR_ACTION_ID), Effect::Clipboard);
        assert_eq!(effect(COPY_REGION_ACTION_ID), Effect::Clipboard);
        assert_eq!(effect(CALCULATE_SELECTION_ACTION_ID), Effect::None);
        assert_eq!(effect(crate::actions::calendar::ACTION_ID), Effect::Preview);
        assert_eq!(
            effect(crate::actions::review_email::ACTION_ID),
            Effect::Preview
        );
        assert_eq!(
            effect(crate::actions::fill_form::ACTION_ID),
            Effect::Preview
        );
    }

    #[test]
    fn a_clipboard_effect_is_never_key_pickable_and_the_others_are() {
        assert!(key_pickable(Effect::None));
        assert!(key_pickable(Effect::Preview));
        assert!(!key_pickable(Effect::Clipboard));
    }

    /// #859: for every action in the catalogue, an option whose effect writes
    /// the clipboard is never key-picked, whatever confidence a router reply
    /// (or text on the screen) gave it. The built-ins and the two tray
    /// utilities are all checked, and the set is not empty.
    #[test]
    fn no_clipboard_action_in_the_catalogue_is_key_pickable() {
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        let cat = catalogue(&resolved);
        let clipboard: Vec<&PaletteAction> = cat
            .iter()
            .filter(|a| a.effect == Effect::Clipboard)
            .collect();
        assert!(clipboard.len() >= 3, "copy text, read QR, copy region");
        for a in &clipboard {
            assert!(!key_pickable(a.effect), "{}", a.id);
        }
        // And every non-clipboard action is, so the rule is the effect and
        // nothing else.
        for a in cat.iter().filter(|a| a.effect != Effect::Clipboard) {
            assert!(key_pickable(a.effect), "{}", a.id);
        }
    }

    #[test]
    fn effect_for_executor_never_calls_an_unknown_executor_key_pickable() {
        assert_eq!(effect_for_executor("none"), Effect::None);
        assert_eq!(effect_for_executor("clipboard"), Effect::Clipboard);
        assert_eq!(effect_for_executor("image_clipboard"), Effect::Clipboard);
        assert_eq!(effect_for_executor("replace_text"), Effect::Preview);
        assert_eq!(effect_for_executor("calendar_add"), Effect::Preview);
        assert_eq!(effect_for_executor("contact_add"), Effect::Preview);
        assert_eq!(effect_for_executor("fill_form"), Effect::Preview);
        assert_eq!(effect_for_executor("typo"), Effect::Clipboard);
        assert_eq!(effect_for_executor(""), Effect::Clipboard);
    }

    #[test]
    fn every_built_in_executor_has_an_effect_that_matches_its_resolution() {
        // A built-in whose executor is "none" must be read-only, and one that
        // resolves to anything else must not be.
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        assert!(!resolved.is_empty());
        for r in &resolved {
            assert_eq!(
                effect_for_executor(&r.action.executor) == Effect::None,
                r.action.executor == "none",
                "{}",
                r.action.id
            );
        }
    }

    #[test]
    fn fill_form_is_not_singled_out_when_a_model_is_configured() {
        let resolved = crate::actions::merge_actions(crate::actions::builtin_actions(), vec![]);
        let cat = catalogue(&resolved);
        let is_fill = |r: &Row| matches!(r, Row::Action { id, .. } if id == crate::actions::fill_form::ACTION_ID);
        let with_model = build_rows(&cat, "", true);
        assert!(!with_model.iter().any(|r| matches!(r, Row::Hint(_))));
        assert!(with_model.iter().any(is_fill));
        // No model: it leads the list ahead of the hint, with the free actions.
        let without = build_rows(&cat, "", false);
        let hint_at = without
            .iter()
            .position(|r| matches!(r, Row::Hint(_)))
            .expect("hint when no model");
        let fill_at = without.iter().position(is_fill).expect("listed");
        assert!(fill_at < hint_at);
    }

    // -- footer_line ---------------------------------------------------------

    #[test]
    fn footer_line_formats_gpt_models() {
        assert_eq!(
            footer_line("Auto", Some("openai:gpt-5.5")),
            "Auto · GPT-5.5"
        );
        assert_eq!(footer_line("Auto", Some("openai:gpt-4o")), "Auto · GPT-4o");
    }

    #[test]
    fn footer_line_formats_claude_models() {
        assert_eq!(
            footer_line("Auto", Some("anthropic:claude-sonnet-5")),
            "Auto · Claude Sonnet 5"
        );
        assert_eq!(
            footer_line("Auto", Some("anthropic:claude-opus-4-8")),
            "Auto · Claude Opus 4.8"
        );
    }

    #[test]
    fn footer_line_formats_gemini_models() {
        assert_eq!(
            footer_line("Auto", Some("gemini:gemini-3.8-flash")),
            "Auto · Gemini 3.8 Flash"
        );
    }

    #[test]
    fn footer_line_falls_back_to_raw_model_name() {
        assert_eq!(
            footer_line("Auto", Some("ollama:gemma3:12b")),
            "Auto · gemma3:12b"
        );
        assert_eq!(footer_line("Auto", Some("ollama")), "Auto · ollama");
    }

    #[test]
    fn footer_line_with_no_provider() {
        assert_eq!(footer_line("Offline", None), "Offline");
    }

    #[test]
    fn footer_line_has_no_em_dash() {
        // AGENTS.md rule 11.
        let a = footer_line("Auto", Some("ollama:gemma3"));
        let b = footer_line("Auto", None);
        assert!(!a.contains('\u{2014}'));
        assert!(!b.contains('\u{2014}'));
    }

    #[test]
    fn fallback_footer_names_both_models() {
        assert_eq!(
            fallback_footer("ollama:gemma3:4b", "openai:gpt-5.5"),
            "Answered by gemma3:4b (GPT-5.5 was unavailable)"
        );
        assert_eq!(
            fallback_footer("anthropic:claude-opus-4-8", "openai:gpt-5.5"),
            "Answered by Claude Opus 4.8 (GPT-5.5 was unavailable)"
        );
    }

    #[test]
    fn fallback_footer_has_no_em_dash() {
        assert!(!fallback_footer("ollama:x", "openai:y").contains('\u{2014}'));
    }

    // -- the course prompt (Advanced academic) ----------------------------------

    #[test]
    fn the_course_prompt_is_one_selected_row_whatever_is_typed() {
        let cat = academic_course_catalogue();
        assert_eq!(cat.len(), 1);
        assert_eq!(cat[0].id, ACADEMIC_COURSE_ACTION_ID);
        for query in ["", "   ", "2000 level history", "zzz qqq", "Advanced"] {
            let state = PaletteState::new(build_rows(&cat, query, true));
            assert_eq!(state.rows.len(), 1, "{query:?}");
            assert_eq!(
                state.selected_action_id(),
                Some(ACADEMIC_COURSE_ACTION_ID),
                "Enter must run on {query:?}"
            );
        }
    }

    #[test]
    fn the_course_prompt_runs_on_enter_and_hides_on_escape() {
        let mut state = PaletteState::new(build_rows(&academic_course_catalogue(), "", true));
        assert_eq!(
            handle_key(&mut state, PaletteKey::Escape),
            PaletteOutcome::Hide
        );
        assert_eq!(
            handle_key(&mut state, PaletteKey::Enter),
            PaletteOutcome::Run(ACADEMIC_COURSE_ACTION_ID.to_string())
        );
    }

    fn all_on() -> AcademicOptions {
        AcademicOptions {
            check: true,
            escalate: true,
            difficulty: true,
        }
    }

    fn option_rows(state: &PaletteState) -> Vec<(String, bool, bool)> {
        state
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Option {
                    id,
                    checked,
                    enabled,
                    ..
                } => Some((id.clone(), *checked, *enabled)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_course_prompt_lists_three_ticks_all_on_then_the_start_row_selected() {
        let state = PaletteState::for_course(&all_on());
        assert_eq!(
            option_rows(&state),
            vec![
                (OPTION_CHECK_ID.to_string(), true, true),
                (OPTION_ESCALATE_ID.to_string(), true, true),
                (OPTION_DIFFICULTY_ID.to_string(), true, true),
            ]
        );
        assert_eq!(state.rows.len(), 4);
        assert_eq!(state.selected_action_id(), Some(ACADEMIC_COURSE_ACTION_ID));
    }

    #[test]
    fn unticking_the_check_greys_escalate_but_keeps_its_choice() {
        let mut o = all_on();
        let mut state = PaletteState::for_course(&o);
        assert!(state.toggle_option(OPTION_CHECK_ID, &mut o));
        assert_eq!(
            option_rows(&state)[1],
            (OPTION_ESCALATE_ID.to_string(), false, false)
        );
        // Greyed: a click or a key changes nothing, and Up skips it.
        assert!(!state.toggle_option(OPTION_ESCALATE_ID, &mut o));
        assert!(o.escalate && !o.escalates());
        state.selected = 3;
        state.move_selection(-1);
        assert_eq!(state.selected, 2, "Up from Start lands on difficulty");
        state.move_selection(-1);
        assert_eq!(state.selected, 0, "the greyed row is skipped");
        // Ticking the check again brings escalate back as it was.
        assert!(state.toggle_option(OPTION_CHECK_ID, &mut o));
        assert_eq!(
            option_rows(&state)[1],
            (OPTION_ESCALATE_ID.to_string(), true, true)
        );
    }

    #[test]
    fn space_toggles_only_a_selected_tick_row() {
        let mut o = all_on();
        let mut state = PaletteState::for_course(&o);
        // On the Start row Space is just a space in the class line.
        assert!(!state.toggle_selected(&mut o));
        assert_eq!(o, all_on());
        handle_key(&mut state, PaletteKey::Up);
        assert_eq!(state.selected_option_id(), Some(OPTION_DIFFICULTY_ID));
        assert!(state.toggle_selected(&mut o));
        assert!(!o.difficulty);
        assert_eq!(state.selected_option_id(), Some(OPTION_DIFFICULTY_ID));
        assert!(state.toggle_selected(&mut o));
        assert_eq!(o, all_on());
    }

    #[test]
    fn enter_on_a_tick_row_starts_and_esc_cancels() {
        let mut state = PaletteState::for_course(&all_on());
        handle_key(&mut state, PaletteKey::Up);
        assert!(state.selected_option_id().is_some());
        assert_eq!(
            handle_key(&mut state, PaletteKey::Enter),
            PaletteOutcome::Run(ACADEMIC_COURSE_ACTION_ID.to_string())
        );
        assert_eq!(
            handle_key(&mut state, PaletteKey::Escape),
            PaletteOutcome::Hide
        );
    }

    #[test]
    fn tab_is_down_and_shift_tab_is_up() {
        assert_eq!(palette_key_for_tab(false), PaletteKey::Down);
        assert_eq!(palette_key_for_tab(true), PaletteKey::Up);
    }

    #[test]
    fn the_options_follow_the_config_and_the_labels_are_plain() {
        let c = crate::config::AcademicConfig {
            check: false,
            difficulty: false,
            ..Default::default()
        };
        let o = AcademicOptions::from_config(&c);
        assert!(!o.check && o.escalate && !o.difficulty && !o.escalates());
        for t in [
            OPTION_CHECK_LABEL,
            OPTION_ESCALATE_LABEL,
            OPTION_DIFFICULTY_LABEL,
            ACADEMIC_COURSE_PROMPT,
        ] {
            assert!(!t.contains('\u{2014}'), "{t}");
        }
    }

    #[test]
    fn the_course_prompt_text_is_plain_and_the_row_is_not_in_the_normal_catalogue() {
        let cat = academic_course_catalogue();
        assert!(!cat[0].name.contains('\u{2014}'));
        assert!(!ACADEMIC_COURSE_PROMPT.contains('\u{2014}'));
        assert_eq!(
            academic_course_catalogue()[0].name,
            "Start Advanced academic for this class"
        );
        assert!(!ACADEMIC_COURSE_CUE.contains('\u{2014}'));
        assert!(ACADEMIC_COURSE_PROMPT.starts_with("What class is this for?"));
        assert!(ACADEMIC_COURSE_PROMPT.contains("2000 level history"));
        assert!(!catalogue(&[])
            .iter()
            .any(|a| a.id == ACADEMIC_COURSE_ACTION_ID));
    }

    #[test]
    fn a_normal_single_action_catalogue_is_still_filtered_by_the_query() {
        let one = vec![PaletteAction {
            id: "x".into(),
            name: "Advanced academic".into(),
            group: None,
            requires_model: true,
            effect: Effect::None,
            takes_text: false,
        }];
        let rows = build_rows(&one, "zzz", true);
        assert!(!rows.iter().any(|r| matches!(r, Row::Action { .. })));
    }
}
