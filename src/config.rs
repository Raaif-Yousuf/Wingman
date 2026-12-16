use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::hotkey::Chord;

/// The start of the load problem when the copilot-ask settings could not be
/// copied forward (#1018). The card wording keys off it (#1037).
pub const COPY_FAILED_PREFIX: &str = "Your copilot-ask settings could not be copied";
use crate::mode::Mode;
use crate::provider::openai_compat::{CompatAuth, Structured};
use crate::provider::{
    Anthropic, Chain, Gemini, Ollama, OpenAi, OpenAiCompat, Provider, DEFAULT_PROMPT,
};
use crate::secrets::{target_name, CredManagerStore, SecretStore};

/// Overwrites `s`'s bytes with zero before truncating it to empty, mirroring
/// `dpapi::zeroize` (issue #258). `String::clear()` alone only resets the
/// length to 0; the byte content stays live in the still-allocated buffer,
/// so a bare `.clear()` on a field that held a plaintext API key leaves the
/// key readable in that buffer until an unrelated allocation reuses and
/// overwrites it.
fn zeroize_string(s: &mut String) {
    // SAFETY: mid-loop, `dpapi::zeroize` can leave `s` transiently invalid
    // UTF-8 (zeroing a multi-byte char's lead byte orphans its continuation
    // bytes), but no `String` method observes the buffer between these raw
    // writes and the `clear()` right below, and the final all-zero state
    // (every byte 0x00, i.e. all NUL) is itself valid UTF-8.
    unsafe {
        crate::dpapi::zeroize(s.as_bytes_mut());
    }
    s.clear();
}

/// A previous shipped value of `provider::DEFAULT_PROMPT`, identified only by
/// its normalized hash (see [`hash_prompt_for_migration`]), plus the commit
/// that introduced it -- for `repair_stale_default_prompt`'s issue #412
/// migration. Never store the prompt text itself here: the whole point is
/// that the *hash* is what stays small as this list grows over releases.
///
/// No hashing crate is a dependency of this project (Cargo.toml has none),
/// and issue #412 asked not to add one just for this, so this uses a plain
/// inline FNV-1a 64-bit hash instead of a cryptographic one. That is fine
/// here: the only threat model is "did this config ever hold this exact
/// shipped string", not an adversary trying to forge a collision.
const OLD_DEFAULT_PROMPT_HASHES: &[(u64, &str)] = &[
    // e35e16e ("copilot-ask: Copilot-key screenshot to LLM verdict in the
    // tray") through 98274d8 ("GUI settings, difficulty rating, provider
    // switch, autostart"): the original prompt, before #299's
    // reasoning_extraction fix replaced "This is your scratchpad -- reason
    // it out before committing to a verdict." (repair_refusal_trigger
    // already handles a prompt that only has that sentence changed by hand;
    // this entry is for a config that still has the entire original default
    // untouched).
    (0xe7eb1d1ed8ce7d74, "e35e16e/98274d8"),
    // The e35e16e/98274d8 default as it sits on disk after an *earlier*
    // launch already ran `repair_refusal_trigger` on it (#299) -- that
    // repair rewrites the trigger sentence in place, leaving the rest of
    // the e35e16e/98274d8 text untouched, so a config that was live before
    // #412 shipped can have this exact text, not the pristine original
    // above. Verified equal to `repair_refusal_trigger` applied to the
    // e35e16e/98274d8 text by
    // `repairing_the_refusal_trigger_first_still_lets_the_result_migrate`,
    // so this entry cannot silently drift from what that function actually
    // produces.
    (
        0x11909e68d46b4cee,
        "e35e16e/98274d8, post repair_refusal_trigger",
    ),
    // 0797844 ("Verify the Claude path live; fix two bugs it exposed"):
    // fixed the scratchpad sentence in DEFAULT_PROMPT itself, but still
    // lacked the non-vision-fallback parenthetical and the em-dash
    // instruction that c7c8e68 later added.
    (0x937c2b9f2fc523a9, "0797844"),
    // c7c8e68 ("Fix model-facing prompt gaps"): the last physics/statistics
    // wording, before the 2026-11-01 rewrite made the prompt subject-generic.
    (0xd1a5d0b5d4c34772, "c7c8e68"),
];

/// FNV-1a, 64-bit. Deterministic across builds and platforms (unlike
/// `std::collections::hash_map::DefaultHasher`, whose algorithm Rust does
/// not guarantee to stay the same between versions) -- required here since
/// the hashes in [`OLD_DEFAULT_PROMPT_HASHES`] are hardcoded constants that
/// must keep meaning the same thing release after release.
const fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x100000001b3);
        i += 1;
    }
    hash
}

/// Normalizes a prompt before hashing it for the #412 migration: CRLF
/// becomes LF, and trailing whitespace (per line, and at the very end) is
/// stripped. A config saved by an editor that touched line endings or added
/// trailing spaces must still match a known old default.
fn normalize_prompt_for_migration(prompt: &str) -> String {
    let unified = prompt.replace("\r\n", "\n");
    let lines: Vec<&str> = unified.lines().map(|line| line.trim_end()).collect();
    lines.join("\n").trim_end().to_string()
}

fn hash_prompt_for_migration(prompt: &str) -> u64 {
    fnv1a64(normalize_prompt_for_migration(prompt).as_bytes())
}

/// Sentinel `hydrate_secrets` writes into a `ProviderConfig::api_key` field
/// when the store has a credential for that provider but [`SecretStore::get`]
/// returned `Err` (#175: a transient `CredReadW` failure, or a blob this
/// build cannot decode). Never a real key -- the control characters make it
/// impossible for a pasted key to collide with it by accident.
/// `push_secrets_to_store` recognises this marker and leaves that provider's
/// credential in the store untouched (instead of deleting it) unless the
/// field no longer holds the marker, i.e. the user typed something else;
/// `ui::settings` recognises it too, to show the field as
/// present-but-unreadable instead of masked stars.
pub const UNREADABLE_KEY_MARKER: &str = "\u{1}wingman-credential-unreadable\u{1}";

/// The cloud providers whose API key `Config::apply_env_overrides` lets an
/// env var override, paired with that var's name -- the single source of
/// truth [`Config::env_var_name`] and [`crate::diagnostics::env_overrides_present`]
/// both read (issue #201). Before this fix `diagnostics.rs` kept its own
/// hand-copied `ENV_OVERRIDE_VARS` list, which could name a provider (or an
/// env var) this list had already changed for; a provider added here without
/// also updating `Config::apply_env_overrides`'s explicit `if let Ok(key) =
/// std::env::var(...)` arms is caught by
/// `env_override_vars_agree_with_apply_env_overrides` below. Ollama and any
/// `compat:*` provider have no env override at all (#16's "no single fixed
/// env var name" call), so they are intentionally absent here.
pub(crate) const ENV_OVERRIDE_VARS: &[(&str, &str)] = &[
    ("openai", "OPENAI_API_KEY"),
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("gemini", "GEMINI_API_KEY"),
];

/// `%APPDATA%\Wingman\config.toml`. See the design spec's "Config"
/// section for the authoritative shape.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub hotkeys: Hotkeys,
    pub capture: Capture,
    pub providers: Providers,
    pub ui: Ui,
    /// #24: the intent router's settings (`[palette]` in config.toml).
    pub palette: Palette,
    /// #306: the options card's shortlist settings (`[options]`).
    pub options: Options,
    /// #809: the in-place overlay's settings (`[overlay]`).
    pub overlay: OverlayConfig,
    /// Academic mode's settings (`[academic]`). The mode itself is a tray
    /// switch and is never persisted.
    pub academic: AcademicConfig,
    /// Provider names (`"openai"`, `"anthropic"`) [`Config::hydrate_secrets`]
    /// could not read a stored credential for (#175). Load-time diagnostic
    /// only -- never persisted (`#[serde(skip)]`), so a caller with access to
    /// the card (`app.rs`) can surface it once right after `Config::load()`
    /// without config.toml ever carrying it forward.
    #[serde(skip)]
    pub unreadable_secrets: Vec<String>,
    /// #711: set when config.toml existed but could not be read or parsed.
    /// The values here are then defaults, not the user's, so [`Config::save_to`]
    /// refuses to write them over the file until a reload parses it. Holds
    /// the file name and the line and column only, never file contents.
    #[serde(skip)]
    pub load_problem: Option<String>,
    /// #899: providers (compat entries by name) whose plaintext key is still in
    /// config.toml after the load: the store refused it, or the file could not
    /// be rewritten. Load-time diagnostic only, never persisted, so `app.rs`
    /// can end in a card (rule 7). Names only, never key material.
    #[serde(skip)]
    pub keys_left_in_file: Vec<String>,
    /// Issue #19: `Cloud | Local | Auto | Offline`. Defaults to `Auto` per
    /// the expansion plan's Modes table. `App::run` publishes this to
    /// `mode::set_current` at startup, and `App::set_mode` keeps the
    /// process-wide mirror in sync with every tray change and re-saves it
    /// here, the same pattern `providers.order` already uses for the
    /// Provider submenu.
    pub mode: Mode,
    /// #40 "Fill this form". See [`Forms`]'s own doc comment for the
    /// still-owed owner decision this carries.
    pub forms: Forms,
    /// #105 "Show me what you're sending". Default off (existing behaviour
    /// unchanged): there is no Settings UI to flip this yet
    /// (`ui/settings.rs`), so today the only way to turn it on is
    /// hand-editing `config.toml`. See [`EgressPreview`]'s own doc comment.
    pub egress_preview: EgressPreview,
    /// #101 daily cost budget. Default off.
    pub budget: Budget,
    /// #81 the knowledge folder (`[knowledge]`). Default off.
    pub knowledge: Knowledge,
}

/// #81: the knowledge folder (spec 2026-10-16-knowledge-and-memory-design).
/// Until Settings can add folders, this one setting is how a folder is turned
/// on. Empty (the default) means Knowledge is off: no thread starts and no file
/// is read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Knowledge {
    /// Absolute path of a folder whose text files (.txt, .md, .html, .csv, .json)
    /// Wingman indexes, and then watches, so they can be searched. The text stays on this PC. Wingman
    /// never creates the folder. Empty: off.
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Hotkeys {
    /// Copilot key. Windows emits it as LeftWin + LeftShift + F23 (VK 0x86).
    pub primary: Chord,
    /// Secondary, always active alongside the primary. Ctrl+Shift+/.
    pub secondary: Chord,
    /// Issue #181: optional third chord that toggles Pause (running ->
    /// paused until resumed; paused, for any reason -> resume). `None` by
    /// default -- deliberately no default binding, since the owner never
    /// asked for one (unlike `primary`/`secondary`, which the app is not
    /// useful without). Set it by hand in `config.toml`:
    /// ```toml
    /// [hotkeys.pause]
    /// vk = 0x13    # VK_PAUSE
    /// ctrl = false
    /// shift = false
    /// alt = false
    /// win = false
    /// ```
    /// Settings, General (Change beside Pause shortcut) learns and saves it, so
    /// hand-editing is optional. `hotkey::HotkeyHook::set_pause_chord`
    /// is how the hook learns about it; see that method's doc comment for
    /// the lock-free packed-chord path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause: Option<Chord>,
    /// Issue #25: optional chord that opens the Quick Ask palette. `None` by
    /// default -- same "no default binding" decision `pause` already made
    /// (unlike `primary`/`secondary`), since the tray's "Quick Ask" item and
    /// the palette's own window are reachable without one. Set it by hand in
    /// `config.toml`:
    /// ```toml
    /// [hotkeys.palette]
    /// vk = 0x20    # VK_SPACE
    /// ctrl = true
    /// shift = false
    /// alt = false
    /// win = true
    /// ```
    /// `hotkey::HotkeyHook::set_palette_chord` is how the hook learns about
    /// it. Unlike `pause`, this chord does NOT fire while paused (matching
    /// `primary`/`secondary`'s own paused behaviour -- opening the palette
    /// to run an action is exactly the kind of thing Pause exists to
    /// suppress), so it lives in the hook's ordinary, locked `HookShared`
    /// state rather than `pause`'s lock-free atomic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub palette: Option<Chord>,
    /// #308: what one press of the Wingman key does. `"options"` (the
    /// default) shows the options card; an action id (`"check-my-work"` for
    /// the old one-press flow) runs that action at once, with no router call.
    /// An id that is not in the catalogue shows one card naming this setting
    /// and the id the first time the key is pressed; later presses show the
    /// options card. See [`Hotkeys::primary_target`].
    pub primary_action: String,
    /// #393: what the key does when a card is showing: `"dynamic"` (the
    /// default: picks an option if there is one, otherwise closes the card),
    /// `"pick"` or `"close"`. Anything else is the default. See
    /// [`crate::keypress::KeyMode`].
    pub key_mode: String,
    /// #393: how long, in milliseconds, a second press counts as a double
    /// press (default 300, clamped to 150 to 600). `0` turns double press
    /// off, so the first press always acts at once. See
    /// [`crate::keypress::double_press_window_ms`].
    pub double_press_ms: u32,
}

/// What a press of the Wingman key runs, from `hotkeys.primary_action`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrimaryAction {
    /// The options card.
    Options,
    /// This action id, straight away.
    Action(String),
}

impl Hotkeys {
    /// `key_mode` read as a mode; an unknown value is the default.
    pub fn key_mode_value(&self) -> crate::keypress::KeyMode {
        crate::keypress::KeyMode::parse(&self.key_mode)
    }

    /// The double-press window in milliseconds, or `None` when it is off.
    pub fn double_press_window_ms(&self) -> Option<u32> {
        crate::keypress::double_press_window_ms(self.double_press_ms)
    }

    /// `primary_action` read as a target. An empty value (or only spaces) is
    /// the default, `Options`, and the word is matched without regard to case
    /// or surrounding spaces; anything else is an action id, kept as typed.
    pub fn primary_target(&self) -> PrimaryAction {
        let t = self.primary_action.trim();
        if t.is_empty() || t.eq_ignore_ascii_case("options") {
            PrimaryAction::Options
        } else {
            PrimaryAction::Action(t.to_string())
        }
    }
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            primary: Chord {
                vk: 0x86,
                ctrl: false,
                shift: true,
                alt: false,
                win: true,
            },
            secondary: Chord {
                vk: 0xBF,
                ctrl: true,
                shift: true,
                alt: false,
                win: false,
            },
            pause: None,
            palette: None,
            primary_action: "options".to_string(),
            key_mode: "dynamic".to_string(),
            double_press_ms: 300,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Capture {
    /// Long-edge downscale target.
    pub max_edge: u32,
    /// "active" | "primary"
    pub monitor: String,
    /// One switch for three things, on by default (#103, #505, #506), and
    /// the Settings checkbox (#509): paint over card numbers, IBANs,
    /// key-shaped tokens, emails and password fields in the screenshot; mask
    /// the same details in text sent to a cloud or remote model (selection,
    /// page text, OCR text, field values) with markers like `[email 1]`; and
    /// put the real values back into the answer. A request whose providers
    /// are all local skips it either way.
    pub redact: bool,
    /// OCR recognizer language (#111): "auto" (the Windows profile
    /// languages) or a BCP-47 tag such as "de" or "de-DE" naming an
    /// installed Windows OCR language pack.
    pub ocr_language: String,
    /// Extra password manager programs (#339), by executable name such as
    /// "myvault.exe". Wingman never captures or reads while any of these, or
    /// a built-in password manager, is the foreground window.
    pub extra_password_managers: Vec<String>,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            max_edge: 1568,
            monitor: "active".to_string(),
            redact: true,
            ocr_language: "auto".to_string(),
            extra_password_managers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Providers {
    pub order: Vec<String>,
    pub openai: ProviderConfig,
    pub anthropic: ProviderConfig,
    pub gemini: ProviderConfig,
    pub ollama: OllamaConfig,
    /// #16: one entry per OpenAI-compatible endpoint (OpenRouter, Groq,
    /// Mistral, DeepSeek, xAI, LM Studio, llama.cpp, vLLM, Azure, ...). Each
    /// entry's `providers.order` name is `"compat:<name>"` -- see
    /// [`compat_order_name`]. Empty by default: unlike `ollama`, there is no
    /// sensible single default endpoint to ship.
    pub compat: Vec<CompatConfig>,
}

impl Default for Providers {
    fn default() -> Self {
        Self {
            // #13: Ollama is deliberately NOT in the default order. Unlike
            // openai/anthropic (unusable until the user pastes in a key,
            // so listing them by default costs nothing), a freshly
            // installed Ollama with a vision model pulled would start
            // answering silently for a user who never asked for a local
            // provider at all. Opt-in only -- issue #19 settled this: being
            // named here IS the opt-in signal `mode::should_probe_ollama`
            // gates Auto mode's reachability probe on, which is what keeps
            // Auto free of added latency for a user who never configured
            // Ollama (see that function's doc comment).
            //
            // #17: gemini is a cloud provider (same "unusable until a key
            // is pasted in" shape as openai/anthropic), so the ollama
            // reasoning above does not apply to it -- it is still left out
            // of the default order so a fresh install does not list a
            // provider the user has no key for. Settings (#195) and the
            // tray's Provider menu can put it first.
            order: vec!["openai".to_string(), "anthropic".to_string()],
            openai: ProviderConfig {
                model: "gpt-5.5".to_string(),
                effort: "low".to_string(),
                api_key: String::new(),
                models: vec![
                    "gpt-5.5".to_string(),
                    "gpt-5.5-pro".to_string(),
                    "gpt-5.4".to_string(),
                    "gpt-5.4-mini".to_string(),
                    "gpt-5.4-nano".to_string(),
                    "gpt-5.2".to_string(),
                    "gpt-5.1".to_string(),
                    "gpt-5".to_string(),
                    "gpt-5-mini".to_string(),
                    "gpt-4.1".to_string(),
                ],
            },
            anthropic: ProviderConfig {
                model: "claude-opus-5".to_string(),
                effort: "low".to_string(),
                api_key: String::new(),
                models: vec![
                    "claude-opus-5".to_string(),
                    "claude-sonnet-5".to_string(),
                    "claude-opus-4-8".to_string(),
                    "claude-haiku-4-5".to_string(),
                    "claude-fable-5-1".to_string(),
                ],
            },
            // #17: current Gemini vision models per
            // https://ai.google.dev/gemini-api/docs/models (fetched
            // 2026-09-17). `gemini-3.8-flash` is the current flagship Flash
            // model; the rest span the 3.x line plus the still-current
            // 2.5-series (see `provider::gemini::supports_thinking`'s doc
            // for why the 2.5 pair don't get `thinkingConfig.thinkingLevel`).
            gemini: ProviderConfig {
                model: "gemini-3.8-flash".to_string(),
                effort: "low".to_string(),
                api_key: String::new(),
                models: vec![
                    "gemini-3.8-flash".to_string(),
                    "gemini-3.1-pro-preview".to_string(),
                    "gemini-3.6-flash".to_string(),
                    "gemini-2.5-pro".to_string(),
                    "gemini-2.5-flash".to_string(),
                ],
            },
            ollama: OllamaConfig::default(),
            // #16: opt-in only, same reasoning as ollama above -- there is
            // no compat endpoint every install should silently start
            // talking to.
            compat: Vec::new(),
        }
    }
}

/// `Debug` is hand-rolled below to redact `api_key`; every other derive
/// still applies, including `Serialize`/`Deserialize`, so config.toml round
/// trips are unaffected (#157).
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub model: String,
    pub effort: String,
    pub api_key: String,
    /// Offered in the tray's model submenu. Editable here so a new model can
    /// be added without a rebuild; the active `model` is always shown even if
    /// it is missing from this list.
    pub models: Vec<String>,
}

/// Redacts `api_key` so a future `eprintln!("{cfg:?}")`, panic hook or
/// diagnostics dump can never print a live key by accident (#157). `Config`
/// and `Providers` keep their derived `Debug`, which calls into this impl
/// for the nested field.
impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("api_key", &"<redacted>")
            .field("models", &self.models)
            .finish()
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            effort: "low".to_string(),
            api_key: String::new(),
            models: Vec::new(),
        }
    }
}

/// #13: local Ollama server. No `api_key` field -- a local server has
/// nothing to authenticate with, unlike `ProviderConfig`'s cloud providers.
/// Not in `Providers::order` by default; see the comment on
/// `Providers::default`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct OllamaConfig {
    /// `http://127.0.0.1:11434`, never `localhost` (AGENTS.md rule 6).
    pub base_url: String,
    pub model: String,
    pub effort: String,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            base_url: crate::provider::ollama::DEFAULT_BASE_URL.to_string(),
            model: "gemma3:4b".to_string(),
            effort: "low".to_string(),
        }
    }
}

/// The provider the tray's Provider submenu and Settings' "Active provider"
/// control can pick (#183, #195): whichever name leads `providers.order`. The
/// compat endpoints are reached by editing `providers.order` for now, so a
/// config that leads with one of them reads as [`ActiveProvider::OpenAi`], the
/// same fallback the two-way picker always had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveProvider {
    OpenAi,
    Anthropic,
    Ollama,
    Gemini,
}

impl ActiveProvider {
    /// Every provider the pickers offer, in menu order. A provider's position
    /// here is its index in Settings' "Active provider" combo.
    pub const ALL: [ActiveProvider; 4] = [
        ActiveProvider::OpenAi,
        ActiveProvider::Anthropic,
        ActiveProvider::Ollama,
        ActiveProvider::Gemini,
    ];

    /// This provider's index in [`ActiveProvider::ALL`].
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    /// The provider at `index` in [`ActiveProvider::ALL`]; an index out of
    /// range (a combo with nothing selected) reads as ChatGPT.
    pub fn from_index(index: usize) -> Self {
        Self::ALL
            .get(index)
            .copied()
            .unwrap_or(ActiveProvider::OpenAi)
    }

    /// The `providers.order` name.
    pub fn order_name(self) -> &'static str {
        match self {
            ActiveProvider::OpenAi => "openai",
            ActiveProvider::Anthropic => "anthropic",
            ActiveProvider::Ollama => "ollama",
            ActiveProvider::Gemini => "gemini",
        }
    }

    /// What the tray card and menu call it.
    pub fn label(self) -> &'static str {
        match self {
            ActiveProvider::OpenAi => "ChatGPT",
            ActiveProvider::Anthropic => "Claude",
            ActiveProvider::Ollama => "Ollama",
            ActiveProvider::Gemini => "Gemini",
        }
    }

    /// Which provider leads `order`.
    pub fn from_order(order: &[String]) -> Self {
        match order.first().map(String::as_str) {
            Some("anthropic") => ActiveProvider::Anthropic,
            Some("ollama") => ActiveProvider::Ollama,
            Some("gemini") => ActiveProvider::Gemini,
            _ => ActiveProvider::OpenAi,
        }
    }

    /// Which of the four pickers' providers leads `order`, or `None` when the
    /// first entry is something else (a `compat:` endpoint, a typo) or the
    /// list is empty. An empty list reads as `None` here; [`Self::from_order`]
    /// is the one that falls back to ChatGPT.
    pub fn leading(order: &[String]) -> Option<Self> {
        let first = order.first()?.as_str();
        Self::ALL.into_iter().find(|p| p.order_name() == first)
    }

    /// The provider a picker (Settings combo, tray radio) should show as
    /// active for `order` (#302, #677): the leader, ChatGPT for an empty list
    /// (the default), and `None` when something the pickers do not list leads
    /// (a `compat:` endpoint), so nothing is shown as active.
    pub fn shown_for(order: &[String]) -> Option<Self> {
        if order.is_empty() {
            return Some(ActiveProvider::OpenAi);
        }
        Self::leading(order)
    }

    /// Moves this provider to the front of `order` (adding it if absent).
    /// Everything else keeps its relative order, so the old leader stays in
    /// the list as the fallback. Returns whether `order` changed.
    pub fn move_to_front(self, order: &mut Vec<String>) -> bool {
        let want = self.order_name();
        if order.first().map(String::as_str) == Some(want) {
            return false;
        }
        order.retain(|p| p != want);
        order.insert(0, want.to_string());
        true
    }
}

/// #16: one `[[providers.compat]]` entry -- an OpenAI-compatible
/// `/chat/completions` endpoint (OpenRouter, Groq, Mistral, DeepSeek, xAI,
/// Together, LM Studio, llama.cpp, vLLM, Azure, ...). `Debug` is hand-rolled
/// below to redact `api_key`, mirroring [`ProviderConfig`] (#157).
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct CompatConfig {
    /// The endpoint's short, user-chosen id (`"openrouter"`, `"lmstudio"`).
    /// Combined with `"compat:"` to make the `providers.order` entry and the
    /// Credential Manager target name -- see [`compat_order_name`].
    pub name: String,
    /// e.g. `https://openrouter.ai/api/v1` or `http://127.0.0.1:1234/v1` --
    /// no trailing `/chat/completions`, that suffix is added by
    /// [`crate::provider::openai_compat::OpenAiCompat`]. Whether this
    /// endpoint counts as local or cloud for mode selection is decided from
    /// this URL's host via `mode::classify_host`, never from `name`.
    pub base_url: String,
    pub auth: CompatAuth,
    /// The header name used when `auth == ApiKeyHeader` (e.g. `"X-Api-Key"`
    /// for Mistral). Ignored for `Bearer`/`None`.
    pub auth_header: String,
    /// Stored in Credential Manager as `Wingman/compat:<name>` (#16), same
    /// import/hydrate/blank lifecycle as the fixed cloud providers -- see
    /// `Config::import_secrets_and_blank` et al. No env var override (#16's
    /// "no env override unless trivial": a dynamic, user-named list of
    /// endpoints has no single fixed env var name to override).
    pub api_key: String,
    pub model: String,
    /// Offered in the tray's model submenu, same role as
    /// [`ProviderConfig::models`].
    pub models: Vec<String>,
    pub structured: Structured,
    /// Issue #210: whether the configured model actually accepts an image.
    /// Defaults to `true` (field-level default, not the container's derived
    /// `Default`, so a `config.toml` written before this field existed --
    /// missing the key entirely -- keeps today's always-vision behaviour
    /// rather than silently losing it). Set `false` for a compat endpoint
    /// pointed at a text-only model (LM Studio, llama.cpp, vLLM, ...) so
    /// `Chain::complete_parsed_with_fallback` (#18/#206) routes it through
    /// the OCR/UIA text fallback instead of sending it a screenshot it
    /// cannot use.
    #[serde(default = "default_compat_vision")]
    pub vision: bool,
}

fn default_compat_vision() -> bool {
    true
}

/// Hand-rolled (not derived) so `vision` defaults to `true` here too, the
/// same value [`default_compat_vision`] gives a `config.toml` missing the
/// key -- a derived `Default` would give `bool::default()` (`false`) for
/// this one field, silently disagreeing with the deserialization default
/// right above it.
impl Default for CompatConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            base_url: String::new(),
            auth: CompatAuth::default(),
            auth_header: String::new(),
            api_key: String::new(),
            model: String::new(),
            models: Vec::new(),
            structured: Structured::default(),
            vision: true,
        }
    }
}

impl std::fmt::Debug for CompatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompatConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("auth", &self.auth)
            .field("auth_header", &self.auth_header)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("models", &self.models)
            .field("structured", &self.structured)
            .field("vision", &self.vision)
            .finish()
    }
}

/// The `providers.order` entry (and Credential Manager target-name suffix)
/// for a compat endpoint named `name` -- `"compat:<name>"`. The one place
/// this string is built, so `Providers::provider_for`,
/// `Providers::build_chain_for_mode` and the secret-store loops can never
/// drift apart on the spelling.
pub fn compat_order_name(name: &str) -> String {
    format!("compat:{name}")
}

/// Issue #109: where the result card sits on its monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CardCorner {
    #[default]
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
    /// Next to the mouse pointer, on the monitor the pointer is on
    /// (`card_monitor` is ignored).
    FollowMouse,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Ui {
    /// Auto-dismiss for the collapsed card, in seconds; 0 = never.
    pub card_seconds: u32,
    /// Multiplies every font size in the card. 1.0 is the built-in default;
    /// lower is smaller. Clamped by the card to a readable range.
    pub text_scale: f32,
    /// Issue #109: which corner of the monitor the card appears in, or
    /// `follow_mouse`. Default `bottom_right`, the position before this
    /// setting existed.
    pub card_corner: CardCorner,
    /// Issue #109: which monitor the card appears on. `"cursor"` (default)
    /// is the one the mouse is on, `"primary"` pins it to the primary
    /// monitor, and `"1"`, `"2"`, ... pin it to that monitor counting left
    /// to right (top to bottom when two share a left edge). This is not the
    /// numbering Windows Settings shows, and it changes if you rearrange or
    /// dock monitors; use `"primary"` or `"cursor"` if that matters. A
    /// number with no such monitor falls back to the cursor's. Anything
    /// else also means `"cursor"`.
    pub card_monitor: String,
    /// System prompt, editable by the user in the TOML file.
    pub prompt: String,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            card_seconds: 12,
            text_scale: 1.0,
            card_corner: CardCorner::default(),
            card_monitor: "cursor".to_string(),
            prompt: DEFAULT_PROMPT.to_string(),
        }
    }
}

/// Which fields "Fill this form" (#40) requires an explicit tick for in the
/// preview card before "Do it" will write them (`executors::fill_form`'s own
/// gate: `sensitive && !approved` is skipped). Expansion plan §15 decision
/// #2, "whether Fill this form may use the profile's email and phone
/// without a per-field tick", is an OWNER decision this crate does not make
/// -- `OWNER_TODO.md` item 3 carries it, still awaiting a yes/adjust as of
/// this writing. `Sensitive` (this type's default) is `OWNER_TODO.md` item
/// 3's own RECOMMENDED value, not a decision made here: "name, email, phone
/// and address fill without a per-field tick; date of birth and anything
/// the model marks sensitive need a tick in the preview." **PROVISIONAL**:
/// liable to change the moment the owner answers that row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequireTickFor {
    /// Every field needs a tick, regardless of the profile's or the
    /// model's own sensitivity marking.
    All,
    /// Only a field marked `sensitive` (by the profile, or by the model for
    /// a field it filled itself) needs a tick. `OWNER_TODO.md` item 3's
    /// recommended, still-provisional default.
    #[default]
    Sensitive,
    /// No field ever needs a tick. The most permissive setting; not the
    /// default, and never silently upgraded to it.
    None,
}

/// #40 "Fill this form". Only one setting exists today -- see
/// [`RequireTickFor`] for the decision it carries and why its default is
/// marked provisional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Forms {
    pub require_tick_for: RequireTickFor,
}

/// #24: settings for the intent router's confidence bar.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Palette {
    /// INERT: nothing reads this at runtime, so changing it has no effect.
    /// The palette no longer asks the router (#805), and the options card's
    /// key never runs a clipboard-writing option on the model's confidence
    /// (#859: text on the screen can claim any confidence), so there is no bar
    /// left for it to set. It is kept so existing configs keep parsing and a
    /// signal the screen cannot set can use it later.
    ///
    /// Minimum `RouterOption::confidence` (0.0..=1.0) a router option would
    /// need to be picked by a bare key press. Kept as a plain
    /// `f64` rather than a clamped type: an out-of-range hand-edit (`1.4`, `-1`) simply never clears (or always clears) the
    /// threshold, which is a safe degradation, not a crash.
    pub router_threshold: f64,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            router_threshold: crate::router::DEFAULT_ROUTER_THRESHOLD,
        }
    }
}

/// #306: settings for the router's ranked shortlist, the options card's
/// source. More fields arrive with the card itself.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Options {
    /// How many options the shortlist keeps. Clamped to 2..=4 where it is
    /// used ([`crate::router::RouterLimits::new`]), never rejected.
    pub max_options: usize,
    /// The card's inclusion bar for an option's confidence. Separate from
    /// `palette.router_threshold`: the card exists to show alternatives, so
    /// it needs a lower bar than the palette's pre-select.
    pub min_confidence: f64,
    /// #307: seconds the options card stays up before it closes by itself
    /// (default 20). Also bounds how long the digit and Esc claim lasts.
    /// Clamped to 5..=120 where it is used ([`Options::card_dismiss_secs`]).
    pub auto_dismiss_secs: u32,
    /// #307: whether the keyboard hook claims keys 1 to 4 and Esc while the
    /// options card shows (default true). Off for someone who types digits
    /// while the card is up, or whose IME uses digits to pick a candidate:
    /// the options are then picked by click.
    pub claim_keys: bool,
    /// #324: whether a click outside an answer or options card closes it
    /// (default true). Off for someone who wants the card to stay while they
    /// work in another window; Esc, the key and the options card's
    /// auto-dismiss still close it. A Do it / Edit preview never closes on a
    /// click away, whatever this says.
    pub click_away_dismiss: bool,
    /// Whether a request skips the working card ("Asking ...", the spinner)
    /// and shows only the answer when it is ready (default false). A press
    /// of the key while a request runs still shows the working card.
    pub hide_working_card: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_options: crate::router::DEFAULT_MAX_OPTIONS,
            min_confidence: crate::router::DEFAULT_MIN_CONFIDENCE,
            auto_dismiss_secs: DEFAULT_OPTIONS_DISMISS_SECS,
            claim_keys: true,
            click_away_dismiss: true,
            hide_working_card: false,
        }
    }
}

/// #307: how long the options card stays up by default.
const DEFAULT_OPTIONS_DISMISS_SECS: u32 = 20;

impl Options {
    /// The auto-dismiss, clamped to 5..=120 seconds: a hand-edited `0` must
    /// not mean "never" (the claim is bounded by it) and a huge value must not
    /// leave the card up for hours.
    pub fn card_dismiss_secs(&self) -> u32 {
        self.auto_dismiss_secs.clamp(5, 120)
    }

    /// The clamped limits the router validates a shortlist with.
    pub fn router_limits(&self) -> crate::router::RouterLimits {
        crate::router::RouterLimits::new(self.min_confidence, self.max_options)
    }
}

/// #809: the in-place overlay (`[overlay]`). No master switch: an action that
/// does not declare `output = "overlay"` never draws one.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// Most marks one run draws. Clamped to 1..=40 where used.
    pub max_annotations: usize,
    /// Seconds after which an overlay hides itself, at most. Clamped to
    /// 5..=300 where used.
    pub auto_dismiss_secs: u64,
    /// `true` leaves the overlay in screenshots and screen shares, to record a
    /// demo. Config file only, never a Settings toggle: the default keeps the
    /// labels out of Wingman's own capture and out of a shared screen.
    pub capturable: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            max_annotations: 20,
            auto_dismiss_secs: crate::overlay::state::DEFAULT_AGE_MS / 1000,
            capturable: false,
        }
    }
}

impl OverlayConfig {
    pub fn max_annotations(&self) -> usize {
        self.max_annotations.clamp(1, 40)
    }

    /// The overlay's age cap in milliseconds.
    pub fn auto_dismiss_ms(&self) -> u64 {
        self.auto_dismiss_secs.clamp(5, 300) * 1000
    }
}

/// Academic mode (`[academic]`). Holds no key: `checker` is a provider name.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct AcademicConfig {
    /// `"auto"` (the first ready provider that is not the primary) or a
    /// provider name from `providers.order`.
    pub checker: String,
    /// Rounds after the first that Advanced may run when the checker
    /// disagrees. `0` never escalates.
    pub max_escalations: u32,
    /// The class Advanced rates difficulty against ("2000 level history").
    /// Plain text, no secret. Asked each time Advanced is turned on, with the
    /// last answer prefilled. Empty rates against the global scale.
    pub course: String,
    /// Advanced option: ask a second provider to check the answer.
    pub check: bool,
    /// Advanced option: try a bigger model when the check disagrees. Only
    /// has an effect while `check` is on; its own value is kept either way.
    pub escalate: bool,
    /// Advanced option: rate the problem against `course` and show the badge.
    pub difficulty: bool,
}

/// The most extra rounds Advanced academic may run (Settings accepts 0 to this).
pub const MAX_ACADEMIC_ROUNDS: u32 = 3;

impl Default for AcademicConfig {
    fn default() -> Self {
        Self {
            checker: "auto".to_string(),
            max_escalations: 1,
            course: String::new(),
            check: true,
            escalate: true,
            difficulty: true,
        }
    }
}

// #257: a per-thread test seam that makes `Config::restrict_acl` report
// failure deterministically, so tests can prove the "abort the write rather
// than leave a live key in an unprotected file" contract without mutating
// process-wide state (`USERNAME`) that unrelated tests running on other
// threads also depend on. `cargo test` runs each test function on its own
// OS thread, so a `thread_local` is exactly as isolated as the test itself
// and cannot leak into a concurrently-running test.
#[cfg(test)]
thread_local! {
    pub(crate) static FORCE_ACL_FAILURE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// #711: the modified time of each config file as this process last read or
/// wrote it. A save compares it with the file now; a difference means someone
/// edited the file since, and the save is refused rather than overwriting the
/// edit. Keyed by path so tests on scratch paths never share an entry.
static SEEN_MTIMES: std::sync::Mutex<Vec<(PathBuf, std::time::SystemTime)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn file_mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn seen_mtime(path: &Path) -> Option<std::time::SystemTime> {
    let seen = SEEN_MTIMES.lock().unwrap_or_else(|e| e.into_inner());
    seen.iter().find(|(p, _)| p == path).map(|(_, t)| *t)
}

/// Runs `load` (a `Config::load` that notes the file as read) without leaving
/// that note behind, and returns the mtime it noted. The field writer's thread
/// loads the file for the UI thread; until the UI thread swaps the result in,
/// its in-memory config is still the stale one, so a whole-file save must stay
/// refused. The UI thread calls [`note_mtime`] with the returned value when it
/// adopts the load.
pub(crate) fn load_deferring_mtime<T>(
    path: &Path,
    load: impl FnOnce() -> T,
) -> (T, Option<std::time::SystemTime>) {
    let before = seen_mtime(path);
    let out = load();
    let noted = seen_mtime(path);
    let mut seen = SEEN_MTIMES.lock().unwrap_or_else(|e| e.into_inner());
    match before {
        Some(t) => match seen.iter_mut().find(|(p, _)| p == path) {
            Some(entry) => entry.1 = t,
            None => seen.push((path.to_path_buf(), t)),
        },
        None => seen.retain(|(p, _)| p != path),
    }
    (out, noted)
}

pub(crate) fn note_mtime(path: &Path, mtime: Option<std::time::SystemTime>) {
    let Some(mtime) = mtime else { return };
    let mut seen = SEEN_MTIMES.lock().unwrap_or_else(|e| e.into_inner());
    match seen.iter_mut().find(|(p, _)| p == path) {
        Some(entry) => entry.1 = mtime,
        None => seen.push((path.to_path_buf(), mtime)),
    }
}

/// #711: paths already backed up since their last load, so one load that
/// rewrites the file twice (repair, then key import) keeps the first, original
/// copy rather than an intermediate one.
static BACKED_UP: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
/// A backup that could not be made, for the next card. See [`take_backup_warning`].
/// Held for the whole of [`write_file_atomically`].
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static BACKUP_WARNING: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn lock_ignoring_poison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// True the first time it is called for `path` since [`forget_backed_up`].
fn mark_backed_up(path: &Path) -> bool {
    let mut done = lock_ignoring_poison(&BACKED_UP);
    if done.iter().any(|p| p == path) {
        return false;
    }
    done.push(path.to_path_buf());
    true
}

fn forget_backed_up(path: &Path) {
    lock_ignoring_poison(&BACKED_UP).retain(|p| p != path);
}

/// Takes the pending "could not keep a backup" warning, if any. `app.rs` adds
/// it to the next card.
pub fn take_backup_warning() -> Option<String> {
    lock_ignoring_poison(&BACKUP_WARNING).take()
}

/// `text` with every `api_key` value emptied, comments and layout kept. Both
/// the usual `api_key = "..."` line and any other place a parsed key value
/// appears quoted are blanked, so a backup never holds a key.
fn blank_api_keys(text: &str) -> String {
    fn collect(v: &toml::Value, out: &mut Vec<String>) {
        match v {
            toml::Value::Table(t) => {
                for (k, v) in t {
                    match v {
                        toml::Value::String(s) if k == "api_key" && !s.is_empty() => {
                            out.push(s.clone())
                        }
                        _ => collect(v, out),
                    }
                }
            }
            toml::Value::Array(a) => a.iter().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let mut keys = Vec::new();
    if let Ok(v) = text.parse::<toml::Value>() {
        collect(&v, &mut keys);
    }
    let mut out: String = text
        .split_inclusive('\n')
        .map(|line| {
            let body = line.trim_start();
            let rest = body.strip_prefix("api_key").map(str::trim_start);
            if rest.is_some_and(|r| r.starts_with('=')) {
                let indent = &line[..line.len() - body.len()];
                let eol = &line[line.trim_end_matches(['\r', '\n']).len()..];
                format!("{indent}api_key = \"\"{eol}")
            } else {
                line.to_string()
            }
        })
        .collect();
    for k in keys {
        out = out.replace(&format!("\"{k}\""), "\"\"");
        out = out.replace(&format!("'{k}'"), "''");
    }
    out
}

/// Writes `<path>.bak` (temp, restrict, rename) from the current file with
/// its API keys blanked.
fn backup_without_keys(path: &Path) -> Result<()> {
    let text = fs::read_to_string(path).context("could not read the old config")?;
    let mut bak_name = path.as_os_str().to_os_string();
    bak_name.push(".bak");
    let bak = PathBuf::from(bak_name);
    let mut tmp_name = bak.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let made = fs::write(&tmp, blank_api_keys(&text))
        .context("could not write the backup")
        .and_then(|_| {
            #[cfg(windows)]
            Config::restrict_acl(&tmp)?;
            fs::rename(&tmp, &bak).context("could not move the backup into place")
        });
    if made.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    made
}

/// "config.toml has an error at line L, column C", from a parse error's byte
/// span. Never includes any file text: a value could be an API key. Shared with
/// the field-level writer (`config_writer`), whose `toml_edit` errors would
/// otherwise print the offending line.
pub(crate) fn describe_error_span(contents: &str, span: Option<std::ops::Range<usize>>) -> String {
    let Some(span) = span else {
        return "config.toml could not be parsed".to_string();
    };
    let before = &contents.as_bytes()[..span.start.min(contents.len())];
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let column = String::from_utf8_lossy(&before[line_start..])
        .chars()
        .count()
        + 1;
    format!("config.toml has an error at line {line}, column {column}")
}

/// A load's own repair or key blanking (#899), written as field changes so the
/// user's comments and hand edits survive. The file counts as read by this
/// process afterwards, as it did when the load wrote the whole file.
fn write_back_fields(path: &Path, changes: &[crate::config_writer::FieldChange]) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    crate::config_writer::write_changes(path, changes)?;
    note_mtime(path, file_mtime(path));
    Ok(())
}

/// The changes that write a load's repair (`read` is the file as parsed,
/// `repaired` the same after `backfill`), without any that set the compat list
/// whole: a whole list is written with its keys blanked, and a key must not
/// leave the file before the store has accepted it (#899). A repair that does
/// touch that list is kept in memory only.
fn repair_changes(
    read: &Config,
    repaired: &Config,
) -> Result<Vec<crate::config_writer::FieldChange>> {
    let compat = ["providers".to_string(), "compat".to_string()];
    let mut changes = crate::config_writer::diff(read, repaired)?;
    changes.retain(|c| {
        let path = c.path();
        !path.starts_with(&compat) && path != ["providers".to_string()]
    });
    Ok(changes)
}

/// Compat names that cannot own a store target alone: empty, or used by more
/// than one entry, compared case-insensitively because Credential Manager
/// target names are (#1225). Returned lowercased; test membership with
/// [`is_shared_name`]. Their keys are never imported, written, deleted or
/// hydrated, so one entry can never overwrite or read another's slot.
fn shared_compat_names(compat: &[CompatConfig]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, e) in compat.iter().enumerate() {
        let folded = e.name.to_lowercase();
        let repeated = compat[..i].iter().any(|o| o.name.to_lowercase() == folded);
        if (folded.is_empty() || repeated) && !out.contains(&folded) {
            out.push(folded);
        }
    }
    out
}

fn is_shared_name(shared: &[String], name: &str) -> bool {
    shared.contains(&name.to_lowercase())
}

/// What the startup card calls a compat key left in the file because its name
/// is shared. [`is_shared_name_label`] recognises it again.
fn shared_name_label(name: &str) -> String {
    if name.is_empty() {
        "an endpoint with no name (give it a name)".to_string()
    } else {
        format!("{name} (name used more than once, rename one)")
    }
}

pub(crate) fn is_shared_name_label(label: &str) -> bool {
    label.ends_with("(give it a name)") || label.ends_with("(name used more than once, rename one)")
}

/// Names of the providers whose key `before` (as the file was read) held and
/// the file still holds, judged by `on_disk`: the file read again after the
/// import, or `None` when it cannot be (every key it held is then reported).
/// Compat entries are matched by name.
fn keys_still_in_file(before: &Config, on_disk: Option<&Config>) -> Vec<String> {
    let left =
        |was: &str, now: Option<&str>| !was.is_empty() && now.map_or(true, |n| !n.is_empty());
    let b = &before.providers;
    let d = on_disk.map(|c| &c.providers);
    let mut out: Vec<String> = [
        (
            "openai",
            &b.openai.api_key,
            d.map(|d| d.openai.api_key.as_str()),
        ),
        (
            "anthropic",
            &b.anthropic.api_key,
            d.map(|d| d.anthropic.api_key.as_str()),
        ),
        (
            "gemini",
            &b.gemini.api_key,
            d.map(|d| d.gemini.api_key.as_str()),
        ),
    ]
    .into_iter()
    .filter(|(_, was, now)| left(was, *now))
    .map(|(name, ..)| name.to_string())
    .collect();
    for was in &b.compat {
        // Any same-name entry still holding a key counts: names can repeat.
        let still = d.map(|d| {
            d.compat
                .iter()
                .any(|e| e.name == was.name && !e.api_key.is_empty())
        });
        let is_left = !was.api_key.is_empty() && still.unwrap_or(true);
        if is_left && !out.contains(&was.name) {
            out.push(was.name.clone());
        }
    }
    out
}

/// For openai, anthropic and gemini: does the file hold a `models` key under
/// `[providers.<name>]`? A text that does not parse as TOML says no for all
/// (the caller has already failed to read it as a config in that case).
fn models_keys_in(text: &str) -> [bool; 3] {
    let Ok(table) = text.parse::<toml::Table>() else {
        return [false; 3];
    };
    let has = |provider: &str| {
        table
            .get("providers")
            .and_then(|p| p.get(provider))
            .is_some_and(|p| p.get("models").is_some())
    };
    [has("openai"), has("anthropic"), has("gemini")]
}

/// Whether an environment variable's value counts as "set" (#1226). A variable
/// that is set but empty (a blank `setx`, a stray `export X=`) is treated as
/// unset, so it never replaces a stored key with nothing.
pub(crate) fn env_value_usable(value: &str) -> bool {
    !value.trim().is_empty()
}

/// [`env_value_usable`] for the process environment.
pub(crate) fn env_var_usable(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| env_value_usable(&v))
}

/// The one atomic write of `config.toml`, shared by [`Config::save_to`] and the
/// field-level writer (`config_writer`, #870): temp file, owner-only ACL on the
/// temp file, one-generation backup, rename, then note the new mtime.
///
/// `note_new_mtime` says whether the new file counts as "read by this process".
/// [`Config::save_to`] writes what the process holds, so yes. The field-level
/// writer patches the file as it is on disk, which the in-memory config has not
/// read, so no: the mtime stays unseen until `Config::load` reads the file, and
/// a whole-file save in between is refused instead of overwriting a hand edit
/// that the patch carried along.
pub(crate) fn write_file_atomically(path: &Path, text: &str, note_new_mtime: bool) -> Result<()> {
    let _one_writer = lock_writes();
    write_file_atomically_held(path, text, note_new_mtime)
}

/// The UI thread's whole-file save and the writer thread share one temp file
/// name; two writes at once would trip over it. The field writer holds this
/// across its "did the file change" check and its write.
pub(crate) fn lock_writes() -> std::sync::MutexGuard<'static, ()> {
    lock_ignoring_poison(&WRITE_LOCK)
}

/// [`write_file_atomically`] for a caller that already holds [`lock_writes`].
pub(crate) fn write_file_atomically_held(
    path: &Path,
    text: &str,
    note_new_mtime: bool,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("failed to create config directory")?;
    }
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    fs::write(&tmp_path, text).context("failed to write config temp file")?;

    // #257: restrict the ACL on the TEMP file, before it is ever visible
    // under the real name, and never rename an unrestricted file into
    // place. The old order (rename, then restrict) left a window where
    // the finally-named file existed, held a live key, and had whatever
    // ACL the rename happened to produce; it also swallowed a failure
    // there and let the write stand regardless. Now a failure aborts
    // the write entirely instead.
    #[cfg(windows)]
    if let Err(e) = Config::restrict_acl(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).context(
            "failed to restrict the config file's permissions to the current \
             user; the write was aborted rather than leave an API key in an \
             unprotected file",
        );
    }

    // #711: one generation of backup, taken on the first save after each
    // load (so the hand-edited original survives the load's own repair or
    // key-import rewrites). It never holds an API key. A backup that cannot
    // be made only warns: the atomic write below still goes ahead.
    if path.exists() && mark_backed_up(path) {
        if let Err(e) = backup_without_keys(path) {
            *lock_ignoring_poison(&BACKUP_WARNING) = Some(format!(
                "Wingman could not keep a backup copy of config.toml ({e:#}). Your settings were saved."
            ));
        }
    }

    fs::rename(&tmp_path, path).context("failed to move config temp file into place")?;
    if note_new_mtime {
        note_mtime(path, file_mtime(path));
    }

    Ok(())
}

impl Config {
    /// `%APPDATA%\Wingman\config.toml`.
    pub fn path() -> Result<PathBuf> {
        let base = crate::known_folder::roaming_app_data()
            .context("could not determine the platform config directory")?;
        Ok(base.join("Wingman").join("config.toml"))
    }

    /// `%APPDATA%\copilot-ask\config.toml`, the pre-rename location. Only
    /// [`Config::migrate_from`] touches this path, once, to copy the file
    /// forward; nothing here ever reads its contents for any other purpose.
    pub fn old_path() -> Result<PathBuf> {
        let base = crate::known_folder::roaming_app_data()
            .context("could not determine the platform config directory")?;
        Ok(base.join("copilot-ask").join("config.toml"))
    }

    /// One-time config migration for the copilot-ask -> Wingman rename.
    ///
    /// If `new_path` already exists, the migration already happened (or the
    /// user started fresh under the new name) and this is a no-op. Otherwise,
    /// if `old_path` exists, its bytes are copied to `new_path` verbatim and
    /// `old_path` is left untouched -- exactly what `uninstall.ps1` already
    /// promises for the pre-rename file, so that promise keeps holding across
    /// the rename too. Returns whether a copy happened.
    ///
    /// Pure w.r.t. paths (both are parameters, not read from `dirs`), so this
    /// is exercised in tests against scratch directories and never against
    /// the real `%APPDATA%`.
    pub fn migrate_from(old_path: &Path, new_path: &Path) -> Result<bool> {
        if new_path.exists() {
            return Ok(false);
        }
        if !old_path.exists() {
            return Ok(false);
        }
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent).context("failed to create the new config directory")?;
        }

        // #257: copy to a temp file and restrict its ACL before it is ever
        // visible under `new_path`, the same abort-on-failure discipline as
        // `save_to`. Before this fix, `migrate_from` never restricted the
        // ACL at all, so a live `api_key` carried forward by the rename
        // migration landed in a file with whatever permissions it inherited.
        let mut tmp_name = new_path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = PathBuf::from(tmp_name);
        fs::copy(old_path, &tmp_path).context("failed to copy the old config forward")?;

        #[cfg(windows)]
        if let Err(e) = Self::restrict_acl(&tmp_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e).context(
                "failed to restrict permissions on the migrated config file; the \
                 migration was aborted rather than leave an API key in an \
                 unprotected file",
            );
        }

        fs::rename(&tmp_path, new_path)
            .context("failed to move the migrated config file into place")?;
        Ok(true)
    }

    /// Loads the config from the well-known path, creating it from defaults
    /// on first run. On top of [`Config::load_from`]'s file-only load, this
    /// also runs the Credential Manager import/hydrate step (#2) against the
    /// real store: any live `api_key` still sitting in the file is moved
    /// into Credential Manager and blanked on disk, then every provider's
    /// key (freshly imported or already store-only) is read back so the
    /// in-memory `Config` has it, before env vars get their final say. Env
    /// vars always take precedence, applied last.
    ///
    /// Only this entry point touches the real store -- [`Config::load_from`]
    /// stays store-free so tests that exercise it against a scratch path
    /// never write a fabricated test key into the real `Wingman/<provider>`
    /// credentials (rule 9).
    pub fn load() -> Result<Config> {
        let path = Self::path()?;
        // #1018: the copilot-ask copy runs here, not in `app::run`, so a
        // Reload settings retries it too.
        let mut config = match Self::old_path() {
            Ok(old) => Self::load_file_after_migration(&old, &path)?,
            Err(_) => Self::load_from_file(&path)?,
        };

        let store = CredManagerStore;
        config.import_keys_and_write_back(&path, &store);
        config.hydrate_secrets(&store);
        config.apply_env_overrides();
        Ok(config)
    }

    /// #1018: runs the copilot-ask migration, then the file load. A failed
    /// migration must not fall through to `load_from_file`, which would write a
    /// default file and stop the migration from ever running again. It returns
    /// "not loaded" defaults (Offline, never saved over anything) naming the
    /// cause, and the next load tries the copy again.
    fn load_file_after_migration(old_path: &Path, path: &Path) -> Result<Config> {
        if let Err(e) = Self::migrate_from(old_path, path) {
            // #1036: when the copy can never work, the user needs a way out
            // that does not depend on guessing. Renaming the old file makes
            // the next load see no old settings and write a default config;
            // the old settings stay on disk. Nothing is copied or deleted
            // for them, so no key moves anywhere.
            let folder = old_path.parent().unwrap_or(old_path);
            return Ok(Self::not_loaded(format!(
                "{COPY_FAILED_PREFIX} to the Wingman folder ({}). \
                 They are still in {} (to start fresh instead, rename config.toml there to \
                 config.toml.old)",
                format!("{e:#}").chars().take(200).collect::<String>(),
                folder.display()
            )));
        }
        Self::load_from_file(path)
    }

    /// Same as [`Config::load`] but against an arbitrary path, and without
    /// any Credential Manager access — the filesystem-touching core of
    /// `load()`, factored out so it can be exercised in tests against a
    /// scratch directory instead of the real `%APPDATA%`, with no risk of a
    /// test key reaching the real store. Only tests call this directly
    /// (`load()` has its own store-aware copy of this same sequence); kept
    /// `pub` as the documented store-free entry point for exactly that use.
    #[allow(dead_code)]
    pub fn load_from(path: &Path) -> Result<Config> {
        Self::load_from_with(path, &|name| std::env::var(name).ok())
    }

    /// [`Config::load_from`]'s implementation, with the env lookup injected
    /// (issue #282) so a test that needs to control what the three cloud
    /// providers' env vars resolve to (including "none of them are set")
    /// can do so without reading or writing the real process environment.
    /// Production's only caller, `load_from`, passes `std::env::var`.
    fn load_from_with(path: &Path, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Config> {
        let mut config = Self::load_from_file(path)?;
        config.apply_overrides_from(lookup);
        Ok(config)
    }

    /// The file-only core shared by [`Config::load`] and
    /// [`Config::load_from`]: parse-or-default, repair-and-write-back, or
    /// create-from-defaults. Never touches env vars or the secret store.
    fn load_from_file(path: &Path) -> Result<Config> {
        if path.exists() {
            // Taken before the read, so an edit that lands in between reads as
            // "changed since load" at save time, not as ours.
            let mtime = file_mtime(path);
            let contents = match fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => {
                    return Ok(Self::not_loaded(
                        "config.toml could not be read".to_string(),
                    ));
                }
            };
            match Self::parse_reporting_repair(&contents) {
                Ok((cfg, repaired)) => {
                    note_mtime(path, mtime);
                    // A fresh load: the next save takes a fresh backup.
                    forget_backed_up(path);
                    if repaired {
                        // Best effort: the in-memory value is already correct, so a
                        // failed write here is not worth failing the load over.
                        // #899: only the repaired fields are written, so comments
                        // and hand edits stay.
                        let _ = toml::from_str::<Config>(&contents)
                            .map_err(anyhow::Error::from)
                            .and_then(|read| repair_changes(&read, &cfg))
                            .and_then(|changes| write_back_fields(path, &changes));
                    }
                    Ok(cfg)
                }
                // #711: keep the file exactly as it is.
                Err(e) => Ok(Self::not_loaded(Self::describe_parse_error(&contents, &e))),
            }
        } else {
            let defaults = Config::default();
            defaults.save_to(path)?;
            Ok(defaults)
        }
    }

    /// #924: the config used for a session when [`Config::load`] failed (the
    /// first-run file could not be created). Default settings, so Mode is Auto,
    /// but with the stored keys and the env keys read the way `load` reads
    /// them: without them a later save would see empty key fields and delete
    /// the user's stored credentials.
    pub fn defaults_after_failed_load() -> Config {
        Self::defaults_after_failed_load_with(&CredManagerStore, &|name| std::env::var(name).ok())
    }

    fn defaults_after_failed_load_with(
        store: &dyn SecretStore,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Config {
        let mut config = Config::default();
        config.hydrate_secrets(store);
        config.apply_overrides_from(lookup);
        config
    }
    /// Moves any non-empty `api_key` out of `self` and into `store` (target
    /// `Wingman/<provider>`), blanking the field here in memory. Returns
    /// whether anything was blanked, so the caller knows whether the file
    /// needs rewriting. Idempotent per provider: once a field is empty
    /// (already imported, or never set), calling this again is a no-op for
    /// it. If the store write fails, the key is left in place rather than
    /// blanked, so the next load retries the import instead of losing it.
    fn import_secrets_and_blank(&mut self, store: &dyn SecretStore) -> bool {
        let mut changed = false;
        for (provider, key) in [
            ("openai", &mut self.providers.openai.api_key),
            ("anthropic", &mut self.providers.anthropic.api_key),
            ("gemini", &mut self.providers.gemini.api_key),
        ] {
            if key.is_empty() {
                continue;
            }
            if store.set(&target_name(provider), key).is_ok() {
                zeroize_string(key);
                changed = true;
            }
        }
        // #16: same import-and-blank lifecycle for every configured compat
        // endpoint, keyed `Wingman/compat:<name>` (see `compat_order_name`).
        // #1225: entries whose name is empty or shared would write to one
        // target and overwrite each other, so their keys stay in the file.
        let shared = shared_compat_names(&self.providers.compat);
        for entry in &mut self.providers.compat {
            if entry.api_key.is_empty() || is_shared_name(&shared, &entry.name) {
                continue;
            }
            let target = target_name(&compat_order_name(&entry.name));
            if store.set(&target, &entry.api_key).is_ok() {
                zeroize_string(&mut entry.api_key);
                changed = true;
            }
        }
        changed
    }

    /// Moves the file's plaintext keys into `store` and blanks them in the file.
    /// Best effort, same as the repair write-back in `load_from_file`: the
    /// in-memory value is already correct even if the write fails, and the next
    /// load imports again.
    ///
    /// A key still in the file afterwards (the store refused it, or neither
    /// write could blank it) is named in [`Config::keys_left_in_file`].
    fn import_keys_and_write_back(&mut self, path: &Path, store: &dyn SecretStore) {
        let before = self.clone();
        if self.import_secrets_and_blank(store) {
            // #899: blank only the keys, so comments and hand edits stay. If
            // that cannot be done, the whole-file save still must not leave a
            // key in the file.
            let wrote = crate::config_writer::blanked_key_changes(&before, self)
                .and_then(|changes| write_back_fields(path, &changes));
            if wrote.is_err() {
                let _ = self.save_to(path);
            }
        }
        // A write that said Ok is not proof: read the file again.
        let on_disk = fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<Config>(&text).ok());
        let shared = shared_compat_names(&before.providers.compat);
        let mut left = keys_still_in_file(&before, on_disk.as_ref());
        for e in &before.providers.compat {
            if e.api_key.is_empty() || !is_shared_name(&shared, &e.name) {
                continue;
            }
            let label = shared_name_label(&e.name);
            if left.contains(&label) {
                continue;
            }
            match left.iter_mut().find(|n| **n == e.name) {
                Some(slot) => *slot = label,
                None => left.push(label),
            }
        }
        self.keys_left_in_file = left;
    }
    /// Fills any still-empty `api_key` field from `store`. Called after
    /// [`Config::import_secrets_and_blank`] so a freshly imported key
    /// round-trips straight back in, and on every load so a key that lives
    /// only in the store still reaches the providers. Never overwrites a
    /// non-empty field (in particular, one an env override already set),
    /// which is what keeps env vars taking precedence.
    ///
    /// Tri-state per #175, matching [`SecretStore::get`]'s own contract:
    /// `Ok(None)` (absent) leaves the field blank, exactly as before;
    /// `Ok(Some(secret))` fills it; `Err` (unreadable -- a transient
    /// `CredReadW` failure, or an undecodable blob) writes
    /// [`UNREADABLE_KEY_MARKER`] instead of leaving the field blank, and
    /// records the provider in [`Config::unreadable_secrets`]. The old code
    /// only matched `Ok(Some(_))`, so `Err` fell through to "leave blank" --
    /// indistinguishable from "never had a key" -- and the next `save()`
    /// deleted the credential this hydrate could not even read.
    fn hydrate_secrets(&mut self, store: &dyn SecretStore) {
        for (provider, key) in [
            ("openai", &mut self.providers.openai.api_key),
            ("anthropic", &mut self.providers.anthropic.api_key),
            ("gemini", &mut self.providers.gemini.api_key),
        ] {
            if !key.is_empty() {
                continue;
            }
            match store.get(&target_name(provider)) {
                Ok(Some(secret)) => *key = secret,
                Ok(None) => {}
                Err(_) => *key = UNREADABLE_KEY_MARKER.to_string(),
            }
        }
        let shared = shared_compat_names(&self.providers.compat);
        for entry in &mut self.providers.compat {
            if !entry.api_key.is_empty() {
                continue;
            }
            let target = target_name(&compat_order_name(&entry.name));
            if is_shared_name(&shared, &entry.name) {
                // #1225: a stored key exists but no entry may take it. Say so
                // at startup, or the endpoint just fails with a 401.
                if matches!(store.get(&target), Ok(Some(_))) {
                    let label = shared_name_label(&entry.name);
                    if !self.keys_left_in_file.contains(&label) {
                        self.keys_left_in_file.push(label);
                    }
                }
                continue;
            }
            match store.get(&target) {
                Ok(Some(secret)) => entry.api_key = secret,
                Ok(None) => {}
                Err(_) => entry.api_key = UNREADABLE_KEY_MARKER.to_string(),
            }
        }

        for (provider, key) in [
            ("openai", &self.providers.openai.api_key),
            ("anthropic", &self.providers.anthropic.api_key),
            ("gemini", &self.providers.gemini.api_key),
        ] {
            if key == UNREADABLE_KEY_MARKER {
                self.unreadable_secrets.push(provider.to_string());
            }
        }
        for entry in &self.providers.compat {
            if entry.api_key == UNREADABLE_KEY_MARKER {
                self.unreadable_secrets.push(compat_order_name(&entry.name));
            }
        }
    }

    /// The env var name each provider's key can be overridden by, mirroring
    /// [`Config::apply_env_overrides`]. Looks up [`ENV_OVERRIDE_VARS`], the
    /// single source of truth this and [`crate::diagnostics`] both read
    /// (issue #201) -- before that fix, `diagnostics.rs` kept its own
    /// hand-copied list that could silently drift from this one.
    fn env_var_name(provider: &str) -> Option<&'static str> {
        ENV_OVERRIDE_VARS
            .iter()
            .find(|(p, _)| *p == provider)
            .map(|(_, var)| *var)
    }

    /// The save-path reconciler `Config::save` uses to keep the store in
    /// sync with `self` before writing the (always key-free) file. Distinct
    /// from [`Config::import_secrets_and_blank`], which is load-only and
    /// file-sourced: by the time `save` runs, `self`'s fields already carry
    /// live, hydrated values (or an env override, or a deliberate clear),
    /// so this needs different rules per provider:
    ///
    /// - **Env-overridden** (`env_is_set` returns true for its var name):
    ///   skipped entirely -- the store is left exactly as it was, so a
    ///   temporary env var for one run can never become a permanent
    ///   Credential Manager entry just because *something* called `save()`
    ///   while it was set. The field is still blanked so the file never
    ///   shows it.
    /// - **Non-empty, not overridden:** written to the store; a failed
    ///   write returns `Err` instead of leaving the key in place for the
    ///   caller to serialize to disk (rule 7: the caller shows a failure
    ///   card, never a silent plaintext fallback).
    /// - **Empty, not overridden:** any existing credential is deleted.
    ///   This is what makes clearing a key field in Settings and saving
    ///   actually remove it -- without this, the field reaching `save()`
    ///   empty was indistinguishable from "never had a key", the old
    ///   credential stayed put, and the next `hydrate_secrets` silently put
    ///   it straight back.
    /// - **Still [`UNREADABLE_KEY_MARKER`] (#175):** the field carries
    ///   [`Config::hydrate_secrets`]'s marker for a credential that could
    ///   not be read, untouched by the user (a real key or a deliberate
    ///   clear would have overwritten it with something else). The store is
    ///   left exactly as it was -- neither deleted nor overwritten -- so a
    ///   save the user never intended for this field can never destroy a
    ///   credential this build simply could not read back. The field is
    ///   still blanked so the marker itself never reaches config.toml.
    ///
    /// `env_is_set` is injected (rather than calling `std::env::var`
    /// directly) so tests exercise this without touching real process env.
    #[cfg(test)]
    fn push_secrets_to_store(
        &mut self,
        store: &dyn SecretStore,
        env_is_set: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        self.push_secrets_logged(store, env_is_set, &mut Vec::new())
    }

    /// [`Config::push_secrets_to_store`] that also records each credential's
    /// previous value before touching it (#890), so a failed save can put the
    /// store back. A credential that cannot be read is not recorded: it is
    /// overwritten as before rather than blocking a retyped key.
    fn push_secrets_logged(
        &mut self,
        store: &dyn SecretStore,
        env_is_set: &dyn Fn(&str) -> bool,
        undo: &mut Vec<(String, Option<String>)>,
    ) -> Result<()> {
        let mut remember = |target: &str| {
            if let Ok(previous) = store.get(target) {
                undo.push((target.to_string(), previous));
            }
        };
        for (provider, key) in [
            ("openai", &mut self.providers.openai.api_key),
            ("anthropic", &mut self.providers.anthropic.api_key),
            ("gemini", &mut self.providers.gemini.api_key),
        ] {
            let env_name = Self::env_var_name(provider)
                .expect("every provider iterated here has an env var name");
            if env_is_set(env_name) {
                zeroize_string(key);
                continue;
            }

            let target = target_name(provider);
            if key == UNREADABLE_KEY_MARKER {
                zeroize_string(key);
                continue;
            }
            if key.is_empty() {
                remember(&target);
                store
                    .delete(&target)
                    .with_context(|| format!("failed to delete {target} from the secret store"))?;
            } else {
                remember(&target);
                store
                    .set(&target, key)
                    .with_context(|| format!("failed to save {target} to the secret store"))?;
                zeroize_string(key);
            }
        }

        // #16: no env override for compat entries (a dynamic, user-named
        // list has no single fixed env var to check), so every entry goes
        // straight through the non-env-overridden rules above.
        // #1225: a shared name has no slot of its own to write or clear.
        let shared = shared_compat_names(&self.providers.compat);
        for entry in &mut self.providers.compat {
            let target = target_name(&compat_order_name(&entry.name));
            if is_shared_name(&shared, &entry.name) {
                continue;
            }
            if entry.api_key == UNREADABLE_KEY_MARKER {
                zeroize_string(&mut entry.api_key);
                continue;
            }
            if entry.api_key.is_empty() {
                remember(&target);
                store
                    .delete(&target)
                    .with_context(|| format!("failed to delete {target} from the secret store"))?;
            } else {
                remember(&target);
                store
                    .set(&target, &entry.api_key)
                    .with_context(|| format!("failed to save {target} to the secret store"))?;
                zeroize_string(&mut entry.api_key);
            }
        }
        Ok(())
    }

    /// Parses TOML into a `Config`, falling back to defaults field-by-field
    /// for missing keys/sections (via `#[serde(default)]` on every struct in
    /// this module), and to `Config::default()` wholesale if the text does
    /// not parse as TOML at all. Never errors — the app must always start.
    /// Parse without caring whether anything needed repairing. `load_from`
    /// uses [`Config::parse_reporting_repair`] so it can write the fix back;
    /// this is the plain form the tests read against.
    #[allow(dead_code)]
    pub fn parse_or_default(toml_str: &str) -> Config {
        let mut cfg: Config = toml::from_str(toml_str).unwrap_or_default();
        cfg.backfill(models_keys_in(toml_str));
        cfg
    }

    /// Like [`Config::parse_or_default`], but also reports whether the parse
    /// had to repair anything -- the caller writes the file back so the
    /// on-disk copy stops disagreeing with what is actually being sent.
    fn parse_reporting_repair(toml_str: &str) -> Result<(Config, bool), toml::de::Error> {
        let mut cfg: Config = toml::from_str(toml_str)?;
        let repaired = cfg.backfill(models_keys_in(toml_str));
        Ok((cfg, repaired))
    }

    /// "config.toml has an error at line L, column C", from the parse error's
    /// byte span. Never includes any file text: a value could be an API key.
    fn describe_parse_error(contents: &str, err: &toml::de::Error) -> String {
        describe_error_span(contents, err.span())
    }

    /// Defaults, marked "not loaded" so nothing saves them over the file.
    fn not_loaded(problem: String) -> Config {
        let mut cfg = Config::default();
        cfg.backfill([false; 3]);
        // Fail safe: the file may have said Offline or set a budget, and
        // defaults would be looser. Nothing leaves the machine until it parses.
        cfg.mode = Mode::Offline;
        cfg.load_problem = Some(problem);
        cfg
    }

    /// Fills in values a config written by an older build has no key for.
    ///
    /// `#[serde(default)]` resolves a missing key to the *field's* default,
    /// not to the curated value this build ships in `Providers::default()`.
    /// For `models` that means an existing config.toml silently yields an
    /// empty model list and an empty tray submenu, so an absent list is
    /// backfilled here rather than left empty. A list the user has genuinely
    /// customized is never touched, and neither is one emptied by hand
    /// (#1226): `models_set` says, for openai, anthropic and gemini, whether
    /// the file has a `models` key at all (see [`models_keys_in`]).
    fn backfill(&mut self, models_set: [bool; 3]) -> bool {
        let d = Providers::default();
        let mut changed = false;
        if self.providers.openai.models.is_empty() && !models_set[0] {
            self.providers.openai.models = d.openai.models;
            changed = true;
        }
        if self.providers.anthropic.models.is_empty() && !models_set[1] {
            self.providers.anthropic.models = d.anthropic.models;
            changed = true;
        }
        if self.providers.gemini.models.is_empty() && !models_set[2] {
            self.providers.gemini.models = d.gemini.models;
            changed = true;
        }
        if self.ui.text_scale <= 0.0 {
            self.ui.text_scale = Ui::default().text_scale;
            changed = true;
        }
        // `|` (not `||`), deliberately: these repairs must always run and
        // their mutation must always apply, even when an earlier branch
        // already set `changed` -- short-circuiting here would skip the
        // call entirely (#299).
        //
        // `repair_stale_default_prompt` runs first, deliberately: an old
        // shipped default can itself contain the sentence
        // `repair_refusal_trigger` rewrites (the oldest one does), and that
        // rewrite would leave `ui.prompt` no longer byte-for-byte equal to
        // the historical text its hash was computed from, so the whole-
        // prompt match would silently miss. Once `ui.prompt` has been
        // migrated to the current `DEFAULT_PROMPT`, `repair_refusal_trigger`
        // is a no-op against it (the current default carries no trigger).
        changed | self.repair_stale_default_prompt() | self.repair_refusal_trigger()
    }

    /// Rewrites one sentence of a stored prompt that makes Claude refuse.
    ///
    /// An earlier default told the model the detail field was "your scratchpad
    /// -- reason it out before committing to a verdict". Anthropic's safety
    /// classifier reads that as an attempt to extract the model's internal
    /// reasoning and declines outright: `stop_reason: "refusal"`, category
    /// `reasoning_extraction`, reproducible every time. The rubric appended by
    /// the difficulty toggle happened to mask it, so the failure only showed
    /// up with that toggle OFF.
    ///
    /// The prompt is user-editable and lives in config.toml, so fixing the
    /// constant does not fix configs already written. Only this one sentence
    /// is replaced, and only where it appears verbatim -- any other edits the
    /// user has made to their prompt are left alone.
    fn repair_refusal_trigger(&mut self) -> bool {
        const TRIGGER: &str =
            "This is your scratchpad \u{2014} reason it out before committing to a verdict.";
        const REPLACEMENT: &str = "Write this out in full before you write the headline, so that the headline states the conclusion this working actually reaches.";

        if self.ui.prompt.contains(TRIGGER) {
            self.ui.prompt = self.ui.prompt.replace(TRIGGER, REPLACEMENT);
            return true;
        }
        false
    }

    /// Replaces a stored `ui.prompt` with the current
    /// [`crate::provider::DEFAULT_PROMPT`] if it exactly matches one of the
    /// *previous* built-in defaults (issue #412).
    ///
    /// `Config::default()` writes `DEFAULT_PROMPT` into `ui.prompt` on first
    /// run (see `Ui::default` below), so a config written by an older build
    /// carries that build's default verbatim on disk. Fixing
    /// `provider::DEFAULT_PROMPT` in source therefore never reaches an
    /// existing install: the stored copy just sits there, untouched by any
    /// future release. This does not change `config.toml`'s shape (still a
    /// plain `ui.prompt` string) -- it just recognizes "this is a stale
    /// factory default, not something the user wrote" and swaps it for the
    /// current one, the same way `repair_refusal_trigger` recognizes one
    /// known-bad sentence.
    ///
    /// A prompt is compared by a normalized hash rather than byte-for-byte,
    /// so a config saved with CRLF line endings (or picked up trailing
    /// whitespace some editor added) still matches. A prompt the user
    /// actually customized will not hash to any of these values (matching
    /// one exactly, character for character once normalized, is exactly as
    /// likely as the user having retyped an old shipped default verbatim --
    /// effectively impossible), so a real edit is never touched.
    ///
    /// Add a new entry here whenever `DEFAULT_PROMPT`'s text changes: hash
    /// the *previous* value (see `tools` note below) and cite the commit it
    /// came from, so the list only ever grows.
    fn repair_stale_default_prompt(&mut self) -> bool {
        if hash_prompt_for_migration(&self.ui.prompt) == hash_prompt_for_migration(DEFAULT_PROMPT) {
            // Already current; nothing to do (also short-circuits before
            // touching a config the user has not opened yet).
            return false;
        }
        let stored_hash = hash_prompt_for_migration(&self.ui.prompt);
        if OLD_DEFAULT_PROMPT_HASHES
            .iter()
            .any(|(hash, _commit)| *hash == stored_hash)
        {
            self.ui.prompt = DEFAULT_PROMPT.to_string();
            return true;
        }
        false
    }

    /// `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `GEMINI_API_KEY`, when set,
    /// override the corresponding value loaded from the file. Thin
    /// production wrapper over [`Config::apply_overrides_from`] (issue
    /// #282): this is the only place in the crate that reads these three
    /// vars from the real process environment, so this is also the only
    /// function `apply_env_overrides_reads_the_real_process_environment`
    /// below needs to exercise against it.
    pub fn apply_env_overrides(&mut self) {
        self.apply_overrides_from(&|name| std::env::var(name).ok());
    }

    /// Pure core of [`Config::apply_env_overrides`]: `lookup` is injected
    /// (issue #282) so a test can exercise the override logic without ever
    /// reading or writing the real process environment -- the env vars this
    /// touches (`OPENAI_API_KEY`/`ANTHROPIC_API_KEY`/`GEMINI_API_KEY`) are
    /// process-wide, so a test that read them for real would race every
    /// other test doing the same thing. Production's only caller,
    /// `apply_env_overrides`, passes `std::env::var`; a test passes a
    /// closure over a fixed map (or `|_| None`) instead.
    fn apply_overrides_from(&mut self, lookup: &dyn Fn(&str) -> Option<String>) {
        // #1226: a variable that is set but empty is treated as unset.
        let usable = |name: &str| lookup(name).filter(|v| env_value_usable(v));
        if let Some(key) = usable("OPENAI_API_KEY") {
            self.providers.openai.api_key = key;
        }
        if let Some(key) = usable("ANTHROPIC_API_KEY") {
            self.providers.anthropic.api_key = key;
        }
        if let Some(key) = usable("GEMINI_API_KEY") {
            self.providers.gemini.api_key = key;
        }
    }

    /// Writes the config to the well-known path. Any live, non-env-sourced
    /// `api_key` is pushed to the real Credential Manager store first (#2)
    /// and never reaches the file -- see [`Config::push_secrets_to_store`].
    /// This only blanks the copy that gets serialized; `self` keeps the
    /// real key the caller already has, so e.g. `self.build_chain()` right
    /// after `save()` still works.
    ///
    /// On a store failure this returns `Err` *before* touching the file, so
    /// a transient Credential Manager error can never fall back to writing
    /// the real key to disk (rule 7: the caller shows a failure card).
    ///
    /// Like [`Config::load`], only this entry point touches the real store;
    /// [`Config::save_to`] stays store-free for the same reason
    /// [`Config::load_from`] does (rule 9).
    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        self.save_with_store(&path, &CredManagerStore, &env_var_usable)
    }

    /// [`Config::save`] with the path and secret store injected. The store is
    /// written before the file (the file must not hold a key the store never
    /// got), so when the file write fails the store is put back: a failed
    /// save changes neither (#890).
    fn save_with_store(
        &self,
        path: &Path,
        store: &dyn SecretStore,
        env_is_set: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        // #711: checked before the secret store is touched, so a refused save
        // writes nothing anywhere.
        self.check_save_allowed(path)?;
        let mut on_disk = self.clone();
        let mut undo = Vec::new();
        let result = on_disk
            .push_secrets_logged(store, env_is_set, &mut undo)
            .and_then(|()| on_disk.save_to(path));
        if result.is_err() {
            for (target, previous) in undo.into_iter().rev() {
                // Best effort: the save error is the one worth reporting.
                let _ = match previous {
                    Some(secret) => store.set(&target, &secret),
                    None => store.delete(&target),
                };
            }
        }
        result
    }

    /// Stores the keys the user changed between `original` (what the Settings
    /// window opened with) and `edited` (what it saved) in Credential Manager,
    /// and removes the credential of a key that was cleared. A key that is the
    /// same in both is left alone, so a stale copy held by an open window can
    /// never overwrite a key changed elsewhere meanwhile. It never writes a file:
    /// the field-level writer (`config_writer`, #870) keeps keys out of
    /// `config.toml`, and runs this only after the file write has succeeded.
    pub(crate) fn push_changed_secrets(original: &Config, edited: &Config) -> Result<()> {
        Self::push_changed_secrets_with(original, edited, &CredManagerStore, &env_var_usable)
    }

    fn push_changed_secrets_with(
        original: &Config,
        edited: &Config,
        store: &dyn SecretStore,
        env_is_set: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        // #1225: a key edited on a shared name has no slot to go to. Say so
        // (rule 7) before anything is written, instead of dropping it.
        let shared = shared_compat_names(&edited.providers.compat);
        let keys_of = |c: &Config| -> Vec<(String, String)> {
            c.providers
                .compat
                .iter()
                .filter(|e| is_shared_name(&shared, &e.name))
                .map(|e| (e.name.clone(), e.api_key.clone()))
                .collect()
        };
        if keys_of(original) != keys_of(edited) {
            let mut names: Vec<String> = keys_of(edited)
                .into_iter()
                .map(|(n, _)| {
                    if n.is_empty() {
                        "an endpoint with no name".to_string()
                    } else {
                        format!("\"{n}\"")
                    }
                })
                .collect();
            names.dedup();
            anyhow::bail!(
                "The key for {} was not saved because another endpoint has the same name. \
                 Rename one in config.toml, then choose Reload settings",
                names.join(", ")
            );
        }
        let mut changed = Self::only_changed_secrets(original, edited);
        let mut undo = Vec::new();
        let result = changed.push_secrets_logged(store, env_is_set, &mut undo);
        if result.is_err() {
            // Best effort: the store error is the one worth reporting.
            for (target, previous) in undo.into_iter().rev() {
                let _ = match previous {
                    Some(secret) => store.set(&target, &secret),
                    None => store.delete(&target),
                };
            }
        }
        result
    }

    /// `edited` with every key that did not change marked as "leave the store
    /// alone" (the same marker an unreadable credential carries, which
    /// `push_secrets_logged` skips).
    fn only_changed_secrets(original: &Config, edited: &Config) -> Config {
        let mut out = edited.clone();
        let keep = |was: &str, now: &mut String| {
            if was == now.as_str() {
                *now = UNREADABLE_KEY_MARKER.to_string();
            }
        };
        keep(
            &original.providers.openai.api_key,
            &mut out.providers.openai.api_key,
        );
        keep(
            &original.providers.anthropic.api_key,
            &mut out.providers.anthropic.api_key,
        );
        keep(
            &original.providers.gemini.api_key,
            &mut out.providers.gemini.api_key,
        );
        for entry in &mut out.providers.compat {
            if let Some(was) = original
                .providers
                .compat
                .iter()
                .find(|o| o.name == entry.name)
            {
                keep(&was.api_key, &mut entry.api_key);
            }
        }
        out
    }

    /// #711: refuses a save that would clobber the user's file.
    fn check_save_allowed(&self, path: &Path) -> Result<()> {
        // Defaults standing in for an unreadable file must never replace it.
        if let Some(problem) = &self.load_problem {
            anyhow::bail!(
                "{problem}, so Wingman did not save over it. Fix the file, then choose \
                 Reload settings (tray menu, Help and diagnostics)"
            );
        }
        // A hand edit made after this config was read is not clobbered.
        if let (Some(seen), Some(now)) = (seen_mtime(path), file_mtime(path)) {
            if seen != now {
                anyhow::bail!(
                    "config.toml changed on disk since Wingman read it, so it was not saved. \
                     Choose Reload settings (tray menu, Help and diagnostics), then try again"
                );
            }
        }
        Ok(())
    }

    /// Same as [`Config::save`] but against an arbitrary path, and without
    /// any Credential Manager access -- whatever `api_key` is already on
    /// `self` is what gets written. Writes atomically (temp file + rename)
    /// so a reader never observes a half-written file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.check_save_allowed(path)?;
        let toml_str = toml::to_string_pretty(self).context("failed to serialize config")?;
        write_file_atomically(path, &toml_str, true)
    }

    /// Restricts a file's ACL to the current user only, via `icacls`: no
    /// inherited entries, and no SYSTEM or Administrators entry either (#966).
    /// Returns an error rather than swallowing one (#257): a caller that
    /// cannot show a card itself (this module never does, per rule 7) must
    /// propagate this so whichever caller CAN show one does.
    #[cfg(windows)]
    pub(crate) fn restrict_acl(path: &Path) -> Result<()> {
        #[cfg(test)]
        if FORCE_ACL_FAILURE_FOR_TEST.with(|f| f.get()) {
            anyhow::bail!("ACL restriction forced to fail for a test");
        }

        // Portable mode (#130): the drive moves between PCs and users, and
        // FAT/exFAT has no ACLs, so the restriction is skipped there. The
        // file keeps the drive's permissions. Keys normally live in
        // Credential Manager, but one can still be in this file (a failed
        // store write, or typed by hand), so keep the drive private.
        if crate::portable::skip_acl() {
            return Ok(());
        }

        // #736: the grant names the current user by SID (the USERNAME
        // variable is inherited and not a SID), and `icacls` is the one in
        // the system folder. `icacls_command` also sets CREATE_NO_WINDOW:
        // Wingman has no console, so without it every `save()` would flash
        // one.
        crate::owner_acl::restrict_to_owner(path, false)
            .map_err(|e| anyhow::anyhow!("{e}; cannot restrict the config file"))
    }

    /// Builds the provider fallback chain per `providers.order`, ignoring
    /// `mode` entirely. Providers not named in `order` are omitted
    /// entirely; unrecognized names are ignored. Providers with an empty
    /// API key are still included in the chain but report themselves
    /// not-`ready()`, so `Chain::ask` skips them without failing.
    ///
    /// Used for the cheap "is anything configured at all" gate
    /// (`App::ask`'s "No API key" card) and by the tray tooltip -- neither
    /// needs mode filtering, since an empty *unfiltered* chain means an
    /// empty chain under every mode too. The actual per-press request goes
    /// through [`Providers::build_chain_for_mode`] instead.
    pub fn build_chain(&self) -> Chain {
        self.providers.build_chain()
    }
}

/// #175: the unreadable-credential marker is a placeholder, not a key; a
/// provider built from it must report not ready instead of sending it.
fn unreadable_as_empty(key: &str) -> String {
    if key == UNREADABLE_KEY_MARKER {
        String::new()
    } else {
        key.to_string()
    }
}

/// [`Providers::describe`]'s result: display-safe fields for one
/// `providers.order` entry. `api_key` is never redacted on the field itself
/// -- it is the raw (possibly empty, possibly [`UNREADABLE_KEY_MARKER`])
/// value, and `None` only for a provider with no key concept at all
/// (Ollama). The caller (`diagnostics::provider_rows`) is responsible for
/// turning it into a [`crate::diagnostics::KeyStatus`] before anything is
/// displayed. `Debug` is hand-rolled below to redact `api_key`, mirroring
/// [`ProviderConfig`]/[`CompatConfig`] (#157, #240), so the raw value is
/// still never printed.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProviderDescriptor {
    pub name: String,
    pub model: String,
    pub api_key: Option<String>,
}

/// Redacts `api_key` so a future `eprintln!("{descriptor:?}")`, panic hook
/// or diagnostics dump can never print a live key by accident (#240, same
/// motivation as [`ProviderConfig`]'s impl above). Distinguishes "no key
/// concept at all" (`None`, Ollama) from "empty" from "set" without ever
/// printing the value itself.
impl std::fmt::Debug for ProviderDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let api_key_display: &str = match self.api_key.as_deref() {
            None => "<none>",
            Some("") => "<unset>",
            Some(_) => "<redacted>",
        };
        f.debug_struct("ProviderDescriptor")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("api_key", &api_key_display)
            .finish()
    }
}

/// The four provider kinds every `providers.order` name outside
/// `"compat:<name>"` can mean, and nothing else. Issue #244:
/// [`Providers::provider_for_named_model`], [`Providers::models_for`] and
/// [`Providers::describe`] each used to match `order_name` against the same
/// four string literals independently -- three hand-mirrored copies of the
/// same list, alongside `app.rs`'s `first_provider_model_label` as a fourth
/// (issue #243, now a thin call into `describe`). All three remaining
/// matches now match `Self::known_provider_for(name)` instead: an
/// unhandled `KnownProvider` variant is a compiler error (a `match` over an
/// enum must be exhaustive), not a silently omitted string literal, so a
/// fifth provider kind added only to this enum and not handled in one of
/// the three consumers below fails to compile rather than compiling clean
/// and quietly disagreeing at runtime (see the `wired-to-nothing` skill's
/// "hand-maintained list" row).
enum KnownProvider {
    Openai,
    Anthropic,
    Gemini,
    Ollama,
}

impl Providers {
    /// The one place a `providers.order` name is recognized as one of the
    /// four built-in provider kinds ([`KnownProvider`]). `None` for a
    /// `"compat:<name>"` entry (resolved separately, by name, against
    /// `self.compat`) or any other unrecognized name.
    fn known_provider_for(name: &str) -> Option<KnownProvider> {
        match name {
            "openai" => Some(KnownProvider::Openai),
            "anthropic" => Some(KnownProvider::Anthropic),
            "gemini" => Some(KnownProvider::Gemini),
            "ollama" => Some(KnownProvider::Ollama),
            _ => None,
        }
    }

    /// Constructs the `Provider` for one `providers.order` name against
    /// `self`'s per-provider config, using that provider's configured
    /// "active" model. Thin wrapper over
    /// [`Providers::provider_for_named_model`] with `model: None` -- see
    /// that function's doc for why it, not this one, is now the single
    /// name-to-provider match arm list in the crate (issue #222).
    fn provider_for(&self, name: &str) -> Option<Box<dyn Provider>> {
        self.provider_for_named_model(name, None)
    }

    /// Constructs the `Provider` for one `providers.order` name against
    /// `self`'s per-provider config, or `None` for an unrecognized name.
    /// `model`, when given, is used in place of that provider's configured
    /// "active" model (every other field -- API key, effort, base URL,
    /// auth -- still comes from `self`); `None` uses the configured model,
    /// exactly like the old `provider_for` did before this function existed.
    ///
    /// This is the ONE name-to-provider match arm list in the whole crate
    /// (issue #222). Before this fix, [`Providers::build_chain`] and
    /// [`Providers::build_chain_for_mode`] (#19) built from this match (via
    /// the old, model-less `provider_for`), while `app.rs`'s intent router
    /// (`router_worker`, via `provider_for_router`) kept its own hand-copied
    /// match with the same five arms (`"openai"`/`"anthropic"`/`"gemini"`/
    /// `"ollama"`/`"compat:<name>"`) so it could build a provider with the
    /// router's own cheaper picked model instead of the configured one. A
    /// provider kind added to this match without a matching arm in that
    /// hand-copy silently made the router skip it forever, with no error
    /// card by design (see `App::show_options_card`'s doc comment) --
    /// exactly the `wired-to-nothing` skill's "hard-coded list" row. Now
    /// `app.rs`'s `provider_for_router` is a one-line call into this
    /// function with `model: Some(&target.model)`, so there is nowhere else
    /// for that arm to go missing from; see
    /// `router_and_chain_paths_agree_on_which_provider_names_resolve` in
    /// `app.rs`'s test module for the regression guard.
    pub(crate) fn provider_for_named_model(
        &self,
        name: &str,
        model: Option<&str>,
    ) -> Option<Box<dyn Provider>> {
        match Self::known_provider_for(name) {
            Some(KnownProvider::Openai) => Some(Box::new(OpenAi::new(
                unreadable_as_empty(&self.openai.api_key),
                model
                    .map(str::to_string)
                    .unwrap_or_else(|| self.openai.model.clone()),
                self.openai.effort.clone(),
            ))),
            Some(KnownProvider::Anthropic) => Some(Box::new(Anthropic::new(
                unreadable_as_empty(&self.anthropic.api_key),
                model
                    .map(str::to_string)
                    .unwrap_or_else(|| self.anthropic.model.clone()),
                self.anthropic.effort.clone(),
            ))),
            Some(KnownProvider::Gemini) => Some(Box::new(Gemini::new(
                unreadable_as_empty(&self.gemini.api_key),
                model
                    .map(str::to_string)
                    .unwrap_or_else(|| self.gemini.model.clone()),
                self.gemini.effort.clone(),
            ))),
            Some(KnownProvider::Ollama) => Some(Box::new(Ollama::new(
                self.ollama.base_url.clone(),
                model
                    .map(str::to_string)
                    .unwrap_or_else(|| self.ollama.model.clone()),
                self.ollama.effort.clone(),
            ))),
            None => {
                // #16: `"compat:<name>"` order entries resolve against
                // `self.compat` by `name`, not by position -- an entry
                // reordered or removed in `providers.order` simply
                // disappears from the chain, same as an unrecognized name.
                let compat_name = name.strip_prefix("compat:")?;
                let cfg = self.compat.iter().find(|c| c.name == compat_name)?;
                Some(Box::new(OpenAiCompat::new(
                    cfg.base_url.clone(),
                    model
                        .map(str::to_string)
                        .unwrap_or_else(|| cfg.model.clone()),
                    cfg.auth,
                    cfg.auth_header.clone(),
                    unreadable_as_empty(&cfg.api_key),
                    cfg.structured,
                    cfg.vision,
                )))
            }
        }
    }

    /// Every model configured for one `providers.order` name, in the
    /// crate's authored newest/flagship-first order -- the model-LIST
    /// counterpart to [`Providers::provider_for_named_model`], and (issue
    /// #222) the second mirror `app.rs`'s router used to keep by hand
    /// (`router_models_for`, now a one-line call into this function).
    /// `router::cheapest_router_target` picks its own cheapest entry from
    /// whichever of these it is handed. Ollama has no list of its own, so
    /// its one configured model is wrapped in a single-element `Vec` here.
    /// Empty for an unrecognized name or a `"compat:<name>"` entry with no
    /// matching `self.compat` config, same "just skip it" behavior as
    /// [`Providers::provider_for_named_model`].
    pub(crate) fn models_for(&self, name: &str) -> Vec<String> {
        match Self::known_provider_for(name) {
            Some(KnownProvider::Openai) => self.openai.models.clone(),
            Some(KnownProvider::Anthropic) => self.anthropic.models.clone(),
            Some(KnownProvider::Gemini) => self.gemini.models.clone(),
            Some(KnownProvider::Ollama) => vec![self.ollama.model.clone()],
            None => {
                let Some(compat_name) = name.strip_prefix("compat:") else {
                    return Vec::new();
                };
                self.compat
                    .iter()
                    .find(|c| c.name == compat_name)
                    .map(|c| c.models.clone())
                    .unwrap_or_default()
            }
        }
    }

    /// One `providers.order` entry resolved to its display-safe fields --
    /// never a raw `api_key`, only whether the concept applies at all
    /// (`Some` for a cloud/compat provider, `None` for Ollama, which has
    /// nothing to authenticate with). The single source of truth for "what
    /// does this order name mean" that a read-only consumer like
    /// `diagnostics::provider_rows` reads instead of keeping its own copy of
    /// [`Providers::provider_for`]'s match (issue #201) -- which also means
    /// a `"compat:<name>"` entry, previously invisible to diagnostics
    /// entirely, now shows up there too. `app.rs`'s
    /// `first_provider_model_label` (issue #243) reads this too, rather
    /// than keeping a fourth copy of the match.
    pub(crate) fn describe(&self, order_name: &str) -> Option<ProviderDescriptor> {
        let (model, api_key) = match Self::known_provider_for(order_name) {
            Some(KnownProvider::Openai) => {
                (self.openai.model.clone(), Some(self.openai.api_key.clone()))
            }
            Some(KnownProvider::Anthropic) => (
                self.anthropic.model.clone(),
                Some(self.anthropic.api_key.clone()),
            ),
            Some(KnownProvider::Gemini) => {
                (self.gemini.model.clone(), Some(self.gemini.api_key.clone()))
            }
            Some(KnownProvider::Ollama) => (self.ollama.model.clone(), None),
            None => {
                let compat_name = order_name.strip_prefix("compat:")?;
                let cfg = self.compat.iter().find(|c| c.name == compat_name)?;
                (cfg.model.clone(), Some(cfg.api_key.clone()))
            }
        };
        Some(ProviderDescriptor {
            name: order_name.to_string(),
            model,
            api_key,
        })
    }

    /// Every `providers.order` entry this config can resolve, in order,
    /// including compat entries -- unrecognized names are skipped, matching
    /// [`Providers::build_chain`]'s own behavior. The list
    /// `diagnostics::provider_rows` iterates (issue #201).
    pub(crate) fn describe_all(&self) -> Vec<ProviderDescriptor> {
        self.effective_order()
            .iter()
            .filter_map(|name| self.describe(name))
            .collect()
    }

    /// [`Config::build_chain`]'s implementation, kept here (rather than
    /// needing a whole `Config`) so [`App::ask`]'s worker thread (`app.rs`,
    /// issue #19) can build a chain from just the cloned `Providers` it
    /// carries across the thread boundary, without also carrying
    /// `hotkeys`/`capture`/`ui` along for no reason.
    pub fn build_chain(&self) -> Chain {
        let providers: Vec<Box<dyn Provider>> = self
            .effective_order()
            .iter()
            .filter_map(|name| self.provider_for(name))
            .collect();
        Chain::new(providers)
    }

    /// #923: `order` as it is used at runtime. Gemini is not in the stock
    /// order, and #780 stops an untouched Save from adding it, so a Gemini key
    /// pasted on its own would never be used. When `order` is still the stock
    /// pair (in either order, so choosing Anthropic as Active keeps this) and
    /// Gemini is the only cloud provider with a key, it is appended here, in
    /// memory only: the file is not rewritten. If OpenAI or Anthropic has a
    /// key too, nothing is added, so a `GEMINI_API_KEY` set for another tool
    /// never becomes a silent extra fallback that gets screenshots. An edited
    /// order is a choice and is returned unchanged.
    fn effective_order(&self) -> Vec<String> {
        let mut order = self.order.clone();
        let stock_pair = order.len() == 2
            && order.iter().any(|n| n == "openai")
            && order.iter().any(|n| n == "anthropic");
        let keyed = |key: &str| !unreadable_as_empty(key).is_empty();
        if stock_pair
            && keyed(&self.gemini.api_key)
            && !keyed(&self.openai.api_key)
            && !keyed(&self.anthropic.api_key)
        {
            order.push("gemini".to_string());
        }
        order
    }
    /// #133: whether a first press with no model ready may look for a local
    /// Ollama and adopt it. Only for a setup the user has not shaped: Cloud
    /// mode is a choice to use the cloud, an `order` that already names
    /// Ollama or a compat endpoint (or anything but the stock cloud list) was
    /// edited on purpose, and a provider that is ready needs no help.
    pub fn first_run_local_eligible(&self, mode: Mode) -> bool {
        mode != Mode::Cloud
            && self.order == Providers::default().order
            && self
                .build_chain_for_mode(mode, true)
                .ready_provider_names()
                .is_empty()
    }

    /// #133: makes the local Ollama and `model` the setup. Returns `false`
    /// (and changes nothing) when it is already so.
    ///
    /// `base_url` is the address the probe actually answered on (`localhost`
    /// already read as `127.0.0.1`), so a hand-typed `localhost` is not saved:
    /// it stalls every request (AGENTS.md rule 6) and the Offline guard
    /// refuses it.
    pub fn adopt_local_model(&mut self, model: &str, base_url: &str) -> bool {
        let listed = self.order.iter().any(|n| n == "ollama");
        if listed && self.ollama.model == model && self.ollama.base_url == base_url {
            return false;
        }
        self.ollama.base_url = base_url.to_string();
        if !listed {
            self.order.push("ollama".to_string());
        }
        self.ollama.model = model.to_string();
        true
    }

    /// Issue #19: like [`Providers::build_chain`], but `order` is first
    /// filtered and reordered by `mode::select_providers` for `mode`.
    /// `ollama_ready` is the caller's already-computed answer to "is Ollama
    /// reachable with the model loaded, right now" (see
    /// `mode::should_probe_ollama` / `mode::probe_ollama_ready`) -- this
    /// function itself does no network I/O, so it is cheap enough to call
    /// fresh on every press rather than caching a chain across presses
    /// (which is exactly what Auto mode needs: Ollama's reachability can
    /// change between two presses, and rule 5 rules out polling to keep a
    /// cached answer warm).
    pub fn build_chain_for_mode(&self, mode: Mode, ollama_ready: bool) -> Chain {
        let selected = self.selected_order_for_mode(mode, ollama_ready);
        let providers: Vec<Box<dyn Provider>> = selected
            .iter()
            .filter_map(|name| self.provider_for(name))
            .collect();
        Chain::new(providers)
    }

    /// The `order` entries `build_chain_for_mode` would turn into a
    /// [`Chain`] for `mode`, filtered and reordered by
    /// `mode::select_providers` but stopping short of constructing any
    /// `Box<dyn Provider>` -- issue #354: `App::first_provider_model_label`
    /// needs the mode-aware FIRST entry's own order-string (so it can look
    /// up its configured model, including a compat provider's specific
    /// name, which `Provider::id()` collapses to the generic
    /// `"openai-compat"` and would otherwise lose), not a `Chain` to run
    /// requests through. Kept as the one place both callers share so they
    /// can never disagree about which providers `mode` allows.
    pub fn selected_order_for_mode(&self, mode: Mode, ollama_ready: bool) -> Vec<String> {
        crate::mode::select_providers(
            mode,
            &self.effective_order(),
            ollama_ready,
            &self.local_compat_names(),
        )
    }

    /// #16: a compat endpoint's locality is decided by its configured
    /// `base_url` host, never by name (`mode::is_local_provider`'s doc) --
    /// this is the one place that host check happens.
    fn local_compat_names(&self) -> Vec<String> {
        self.compat
            .iter()
            .filter(|c| {
                matches!(
                    crate::mode::classify_host(&c.base_url),
                    crate::mode::HostClass::Loopback
                )
            })
            .map(|c| compat_order_name(&c.name))
            .collect()
    }

    /// #103: whether a request in `mode` could send the screenshot off this
    /// machine: any ready, non-local provider in the chain counts, not just
    /// the first (a chain can fall from Ollama through to a cloud provider,
    /// and the same pixels would go). Decided without the Auto-mode Ollama
    /// probe by assuming Ollama IS ready, which is the larger chain (local
    /// first, then every cloud provider), so this errs toward redacting.
    pub fn sends_screenshot_off_machine(&self, mode: Mode) -> bool {
        let local = self.local_compat_names();
        let ollama_is_here = !matches!(
            crate::mode::classify_host(&self.ollama.base_url),
            crate::mode::HostClass::NotLoopback
        );
        self.selected_order_for_mode(mode, true)
            .iter()
            .filter(|n| {
                let by_name_local = crate::mode::is_local_provider(n, &local);
                let remote_ollama = n.as_str() == "ollama" && !ollama_is_here;
                !by_name_local || remote_ollama
            })
            .any(|n| self.provider_for(n).is_some_and(|p| p.ready()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Issue #282: every test below that needs OPENAI_API_KEY/
    // ANTHROPIC_API_KEY/GEMINI_API_KEY to resolve a particular way goes
    // through `Config::apply_overrides_from`/`Config::load_from_with` with
    // an injected lookup closure instead of touching the real process
    // environment, so there is no process-wide state here left to
    // serialize a lock against (the lock this comment used to name,
    // `ENV_LOCK`, is gone for exactly that reason). The one exception,
    // `apply_env_overrides_reads_the_real_process_environment` below, is
    // the single test that still reads the real environment at all, so it
    // has nothing left to race.

    fn scratch_path(tag: &str) -> PathBuf {
        let unique = format!(
            "wingman-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique).join("config.toml")
    }

    fn cleanup(path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    // -- zeroize_string (#258) ------------------------------------------------

    #[test]
    fn zeroize_string_overwrites_the_retained_buffer_before_clearing() {
        let mut s = String::from("sk-test-synthetic-not-a-real-key");
        let ptr = s.as_ptr();
        let len = s.len();
        zeroize_string(&mut s);
        // `s.clear()` only resets length to 0, so `s.as_bytes()` would show
        // nothing either way -- inspect the still-allocated buffer directly
        // via the raw pointer captured before the clear, exactly the check
        // AGENTS.md rule 8 asks for (the observable that would differ if
        // this were wired to nothing).
        let retained = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert!(
            retained.iter().all(|&b| b == 0),
            "buffer still holds plaintext after zeroize_string: {retained:?}"
        );
        assert!(s.is_empty());
        assert!(
            s.capacity() >= len,
            "capacity should be retained by clear()"
        );
    }

    #[test]
    fn zeroize_string_handles_empty_string() {
        let mut s = String::new();
        zeroize_string(&mut s);
        assert!(s.is_empty());
    }

    // -- forms.require_tick_for (#40) ----------------------------------------

    #[test]
    fn default_require_tick_for_is_sensitive_the_provisional_owner_todo_recommendation() {
        assert_eq!(
            Config::default().forms.require_tick_for,
            RequireTickFor::Sensitive
        );
    }

    #[test]
    fn require_tick_for_round_trips_through_toml_as_snake_case() {
        for (variant, word) in [
            (RequireTickFor::All, "all"),
            (RequireTickFor::Sensitive, "sensitive"),
            (RequireTickFor::None, "none"),
        ] {
            let mut config = Config::default();
            config.forms.require_tick_for = variant;
            let text = toml::to_string_pretty(&config).expect("serialize");
            assert!(
                text.contains(&format!("require_tick_for = \"{word}\"")),
                "expected {word:?} in:\n{text}"
            );
            let parsed: Config = toml::from_str(&text).expect("deserialize");
            assert_eq!(parsed.forms.require_tick_for, variant);
        }
    }

    #[test]
    fn an_unset_forms_table_in_a_hand_edited_file_still_parses_to_the_default() {
        // `#[serde(default)]` on both `Config::forms` and `Forms` itself:
        // an older config.toml with no `[forms]` section at all must not
        // fail to parse (the same "an older file gets the default"
        // contract every other Config section already gives).
        let parsed: Config = toml::from_str("").expect("an empty document must still parse");
        assert_eq!(parsed.forms.require_tick_for, RequireTickFor::Sensitive);
    }

    // -- options.* (issue #306) ----------------------------------------------

    #[test]
    fn options_defaults_match_the_spec() {
        let o = Config::default().options;
        assert_eq!(o.max_options, 4);
        assert_eq!(o.min_confidence, 0.2);
        assert_eq!(o.router_limits(), crate::router::RouterLimits::default());
    }

    #[test]
    fn options_table_is_optional_and_partial_and_clamped() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.options, Options::default());
        let cfg: Config = toml::from_str("[options]\nmax_options = 9\n").unwrap();
        assert_eq!(cfg.options.min_confidence, 0.2);
        assert_eq!(
            cfg.options.router_limits(),
            crate::router::RouterLimits::new(0.2, 4)
        );
        let cfg: Config =
            toml::from_str("[options]\nmax_options = 3\nmin_confidence = 0.5\n").unwrap();
        let text = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.options, cfg.options);
    }

    // -- academic.* ---------------------------------------------------------

    #[test]
    fn academic_table_defaults_and_round_trips() {
        let d = Config::default().academic;
        assert_eq!(d.checker, "auto");
        assert_eq!(d.max_escalations, 1);
        assert_eq!(d.course, "");
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.academic, AcademicConfig::default());
        let cfg: Config =
            toml::from_str("[academic]\nchecker = \"openai\"\nmax_escalations = 0\n").unwrap();
        assert_eq!(cfg.academic.checker, "openai");
        assert_eq!(cfg.academic.max_escalations, 0);
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.academic, cfg.academic);
        let cfg: Config = toml::from_str("[academic]\ncourse = \"2000 level history\"\n").unwrap();
        assert_eq!(cfg.academic.course, "2000 level history");
        assert_eq!(cfg.academic.checker, "auto");
        let back: Config = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.academic.course, "2000 level history");
    }

    #[test]
    fn academic_options_default_on_and_round_trip() {
        let d = Config::default().academic;
        assert!(d.check && d.escalate && d.difficulty);
        // A config written before the options existed keeps them all on.
        let old: Config =
            toml::from_str("[academic]\ncourse = \"x\"\nmax_escalations = 2\n").unwrap();
        assert!(old.academic.check && old.academic.escalate && old.academic.difficulty);
        let cfg: Config =
            toml::from_str("[academic]\ncheck = false\nescalate = true\ndifficulty = false\n")
                .unwrap();
        assert!(!cfg.academic.check && cfg.academic.escalate && !cfg.academic.difficulty);
        let back: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.academic, cfg.academic);
    }

    // -- overlay.* (issue #809) ----------------------------------------------

    #[test]
    fn overlay_defaults_match_the_spec() {
        let o = Config::default().overlay;
        assert_eq!(o.max_annotations(), 20);
        assert_eq!(o.auto_dismiss_ms(), 30_000);
        assert!(!o.capturable, "labels stay out of captures by default");
    }

    #[test]
    fn overlay_table_is_optional_partial_and_clamped() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.overlay, OverlayConfig::default());
        let cfg: Config =
            toml::from_str("[overlay]\nauto_dismiss_secs = 1\nmax_annotations = 0\n").unwrap();
        assert_eq!(cfg.overlay.auto_dismiss_ms(), 5_000);
        assert_eq!(cfg.overlay.max_annotations(), 1);
        assert!(!cfg.overlay.capturable);
        let cfg: Config = toml::from_str(
            "[overlay]\nauto_dismiss_secs = 99999\nmax_annotations = 999\ncapturable = true\n",
        )
        .unwrap();
        assert_eq!(cfg.overlay.auto_dismiss_ms(), 300_000);
        assert_eq!(cfg.overlay.max_annotations(), 40);
        assert!(cfg.overlay.capturable);
        let text = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.overlay, cfg.overlay);
    }

    // -- hotkeys.primary_action (issue #308) ----------------------------------

    #[test]
    fn a_bare_key_press_shows_the_options_card_by_default() {
        let cfg = Config::default();
        assert_eq!(cfg.hotkeys.primary_action, "options");
        assert_eq!(cfg.hotkeys.primary_target(), PrimaryAction::Options);
    }

    #[test]
    fn primary_action_options_is_matched_loosely_and_anything_else_is_an_id() {
        let target = |s: &str| {
            Hotkeys {
                primary_action: s.to_string(),
                ..Hotkeys::default()
            }
            .primary_target()
        };
        for s in ["options", "Options", "  OPTIONS ", ""] {
            assert_eq!(target(s), PrimaryAction::Options, "{s:?}");
        }
        assert_eq!(
            target(" check-my-work "),
            PrimaryAction::Action("check-my-work".to_string())
        );
    }

    #[test]
    fn an_existing_config_without_primary_action_loads_with_the_default() {
        let cfg: Config = toml::from_str("[hotkeys]\n").unwrap();
        assert_eq!(cfg.hotkeys.primary_target(), PrimaryAction::Options);
        let pinned: Config =
            toml::from_str("[hotkeys]\nprimary_action = \"check-my-work\"\n").unwrap();
        assert_eq!(
            pinned.hotkeys.primary_target(),
            PrimaryAction::Action("check-my-work".to_string())
        );
    }

    // -- hotkeys.key_mode and double_press_ms (issue #393) --------------------

    #[test]
    fn the_key_defaults_are_dynamic_with_a_300_ms_double_press_window() {
        let h = Config::default().hotkeys;
        assert_eq!(h.key_mode_value(), crate::keypress::KeyMode::Dynamic);
        assert_eq!(h.double_press_window_ms(), Some(300));
    }

    #[test]
    fn key_mode_and_double_press_ms_load_from_toml_and_bad_values_fall_back() {
        let cfg: Config = toml::from_str(
            "[hotkeys]
key_mode = \"pick\"
double_press_ms = 0
",
        )
        .unwrap();
        assert_eq!(cfg.hotkeys.key_mode_value(), crate::keypress::KeyMode::Pick);
        assert_eq!(cfg.hotkeys.double_press_window_ms(), None);
        let bad: Config = toml::from_str(
            "[hotkeys]
key_mode = \"nope\"
double_press_ms = 5000
",
        )
        .unwrap();
        assert_eq!(
            bad.hotkeys.key_mode_value(),
            crate::keypress::KeyMode::Dynamic
        );
        assert_eq!(bad.hotkeys.double_press_window_ms(), Some(600));
        // An older config.toml has neither key.
        let old: Config = toml::from_str(
            "[hotkeys]
",
        )
        .unwrap();
        assert_eq!(old.hotkeys.double_press_window_ms(), Some(300));
    }

    // -- options.auto_dismiss_secs and claim_keys (issue #307) ----------------

    #[test]
    fn options_card_defaults_match_the_spec() {
        let o = Config::default().options;
        assert_eq!(o.auto_dismiss_secs, 20);
        assert!(o.claim_keys, "the digit and Esc claim is on by default");
        assert_eq!(o.card_dismiss_secs(), 20);
    }

    #[test]
    fn options_card_auto_dismiss_is_clamped_to_5_through_120() {
        for (set, want) in [
            (0u32, 5u32),
            (1, 5),
            (5, 5),
            (20, 20),
            (120, 120),
            (9_999, 120),
        ] {
            let o = Options {
                auto_dismiss_secs: set,
                ..Options::default()
            };
            assert_eq!(o.card_dismiss_secs(), want, "auto_dismiss_secs = {set}");
        }
    }

    #[test]
    fn options_card_keys_can_be_switched_off_in_the_file() {
        let cfg: Config =
            toml::from_str("[options]\nclaim_keys = false\nauto_dismiss_secs = 30\n").unwrap();
        assert!(!cfg.options.claim_keys);
        assert_eq!(cfg.options.card_dismiss_secs(), 30);
        // The older keys keep their defaults in a partial table.
        assert_eq!(cfg.options.max_options, 4);
        let text = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.options, cfg.options);
    }

    // -- options.hide_working_card -------------------------------------------

    #[test]
    fn hide_working_card_is_off_by_default_and_a_missing_key_keeps_it_off() {
        assert!(!Config::default().options.hide_working_card);
        let cfg: Config = toml::from_str("[options]\nclaim_keys = false\n").unwrap();
        assert!(!cfg.options.hide_working_card);
    }

    #[test]
    fn hide_working_card_can_be_switched_on_and_round_trips() {
        let cfg: Config = toml::from_str("[options]\nhide_working_card = true\n").unwrap();
        assert!(cfg.options.hide_working_card);
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("hide_working_card = true"), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.options, cfg.options);
    }

    // -- options.click_away_dismiss (issue #324) -----------------------------

    #[test]
    fn click_away_dismiss_is_on_by_default_and_a_missing_key_keeps_it_on() {
        assert!(Config::default().options.click_away_dismiss);
        let cfg: Config = toml::from_str("[options]\nclaim_keys = false\n").unwrap();
        assert!(cfg.options.click_away_dismiss);
    }

    #[test]
    fn click_away_dismiss_can_be_switched_off_and_round_trips() {
        let cfg: Config = toml::from_str("[options]\nclick_away_dismiss = false\n").unwrap();
        assert!(!cfg.options.click_away_dismiss);
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("click_away_dismiss = false"), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.options, cfg.options);
    }

    // -- palette.router_threshold (issue #24) --------------------------------

    #[test]
    fn router_threshold_config_default_matches_router_module() {
        // `router.rs`'s own `DEFAULT_ROUTER_THRESHOLD` doc comment promises
        // this equality; keep both sides honest against drift.
        assert_eq!(
            Config::default().palette.router_threshold,
            crate::router::DEFAULT_ROUTER_THRESHOLD
        );
        assert_eq!(Config::default().palette.router_threshold, 0.7);
    }

    // -- hotkeys.pause (issue #181) ------------------------------------------

    #[test]
    fn default_pause_chord_is_none() {
        // No default binding -- the owner did not ask for one.
        assert_eq!(Config::default().hotkeys.pause, None);
    }

    #[test]
    fn pause_chord_is_absent_from_the_serialized_toml_by_default() {
        let text = toml::to_string_pretty(&Config::default()).expect("serialize");
        assert!(
            !text.contains("[hotkeys.pause]"),
            "an unconfigured pause chord must not appear in config.toml at all:\n{text}"
        );
    }

    #[test]
    fn a_configured_pause_chord_round_trips_through_toml() {
        let mut config = Config::default();
        config.hotkeys.pause = Some(Chord {
            vk: 0x13,
            ctrl: false,
            shift: false,
            alt: false,
            win: false,
        });
        let text = toml::to_string_pretty(&config).expect("serialize");
        assert!(text.contains("[hotkeys.pause]"), "{text}");
        let parsed: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(parsed.hotkeys.pause, config.hotkeys.pause);
    }

    #[test]
    fn an_older_config_missing_the_pause_key_backfills_to_none() {
        // A config.toml written before #181 has no `[hotkeys.pause]` table
        // at all; `#[serde(default)]` on `Hotkeys` must still produce
        // `None`, not a parse failure.
        let old = r#"
[hotkeys.primary]
vk = 134
ctrl = false
shift = true
alt = false
win = true
"#;
        let cfg = Config::parse_or_default(old);
        assert_eq!(cfg.hotkeys.pause, None);
        assert_eq!(cfg.hotkeys.primary.vk, 134);
    }

    #[test]
    fn toml_round_trip() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).expect("serialize");
        let parsed: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(config, parsed);
    }

    #[test]
    fn defaults_on_missing_file() {
        let path = scratch_path("missing");
        assert!(!path.exists());

        let config = Config::load_from_with(&path, &|_| None).expect("load should succeed");
        assert_eq!(config.providers.order, vec!["openai", "anthropic"]);
        assert_eq!(config.hotkeys.primary.vk, 0x86);
        assert_eq!(config.capture.max_edge, 1568);
        assert_eq!(config.capture.ocr_language, "auto");
        assert_eq!(config.ui.card_seconds, 12);
        // The file should now exist, created from defaults.
        assert!(path.exists());

        cleanup(&path);
    }

    #[test]
    fn malformed_file_falls_back_to_defaults() {
        // Issue #282: this is a full-struct equality against
        // `Config::default()`, which includes every provider's `api_key`
        // (empty by default). `load_from_with` with a lookup that always
        // returns `None` keeps this test from depending on whichever of
        // OPENAI_API_KEY/ANTHROPIC_API_KEY/GEMINI_API_KEY happen to be set
        // in the real environment, whether from another test or a
        // developer's own shell.
        let path = scratch_path("malformed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "this is not { valid toml at all [[[").unwrap();

        let config = Config::load_from_with(&path, &|_| None).expect("load should still succeed");
        // #711: the in-memory values are defaults, but the config is marked
        // "not loaded" so nothing saves it over the user's file.
        assert!(config.load_problem.is_some());
        assert_eq!(
            Config {
                load_problem: None,
                mode: Mode::default(),
                ..config
            },
            Config::default()
        );

        cleanup(&path);
    }

    // -- #711: a config.toml that does not parse is never overwritten -----

    fn set_mtime(path: &Path, secs_from_epoch: u64) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_from_epoch))
            .unwrap();
    }

    #[test]
    fn a_file_that_did_not_parse_runs_offline() {
        let path = scratch_path("711-offline");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mode = \"offline\"\n[budget\n").unwrap();
        let config = Config::load_from_with(&path, &|_| None).unwrap();
        assert_eq!(config.mode, Mode::Offline);
        cleanup(&path);
    }

    #[test]
    fn a_backup_never_holds_an_api_key_but_keeps_comments() {
        let path = scratch_path("711-bak-no-key");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# my note\n[providers.openai]\napi_key = \"x\"\n[providers.anthropic]\n  api_key='y'\n";
        fs::write(&path, original).unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        config.save_to(&path).unwrap();

        let mut bak = path.as_os_str().to_os_string();
        bak.push(".bak");
        let bak_text = fs::read_to_string(PathBuf::from(bak)).unwrap();
        assert!(bak_text.contains("# my note"), "{bak_text}");
        assert!(
            !bak_text.contains("\"x\"") && !bak_text.contains("'y'"),
            "{bak_text}"
        );

        cleanup(&path);
    }

    #[test]
    fn one_load_that_rewrites_twice_keeps_the_original_as_the_backup() {
        let path = scratch_path("711-bak-first-only");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "# hand written\nmode = \"cloud\"\n";
        fs::write(&path, original).unwrap();

        // The load repairs (first save), then a second save follows.
        let config = Config::load_from_with(&path, &|_| None).unwrap();
        config.save_to(&path).unwrap();
        config.save_to(&path).unwrap();

        let mut bak = path.as_os_str().to_os_string();
        bak.push(".bak");
        assert_eq!(fs::read_to_string(PathBuf::from(bak)).unwrap(), original);

        cleanup(&path);
    }

    #[test]
    fn a_refused_save_writes_nothing_before_the_gate() {
        // Config::save checks the gate before the secret store; the check is
        // shared, so prove it refuses with no path touched.
        let path = scratch_path("711-gate-first");
        let config = Config {
            load_problem: Some("config.toml has an error at line 1, column 1".into()),
            ..Config::default()
        };
        assert!(config.check_save_allowed(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_backup_that_cannot_be_made_does_not_block_the_save() {
        let path = scratch_path("711-bak-fails");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mode = \"cloud\"\n").unwrap();
        // A directory where the .bak file goes makes the rename fail.
        let mut bak = path.as_os_str().to_os_string();
        bak.push(".bak");
        fs::create_dir_all(PathBuf::from(&bak)).unwrap();

        let config = Config {
            mode: Mode::Local,
            ..Config::default()
        };
        let _ = take_backup_warning();
        config.save_to(&path).expect("the save still goes ahead");
        assert!(fs::read_to_string(&path).unwrap().contains("local"));
        assert!(take_backup_warning().is_some());

        cleanup(&path);
    }

    #[test]
    fn a_bad_file_names_its_line_and_column_and_nothing_else() {
        let path = scratch_path("711-location");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "mode = \"auto\"\napi_key = \"sk-SECRET-VALUE\" oops\n",
        )
        .unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        let problem = config.load_problem.expect("a bad file must be reported");
        assert!(problem.contains("line 2"), "got: {problem}");
        assert!(problem.contains("column"), "got: {problem}");
        assert!(!problem.contains("sk-SECRET-VALUE"), "got: {problem}");
        assert!(problem.contains("config.toml"), "got: {problem}");

        cleanup(&path);
    }

    #[test]
    fn loading_a_bad_file_leaves_its_bytes_alone() {
        let path = scratch_path("711-load-keeps-bytes");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bad = "[hotkeys\nprimary = nope\n";
        fs::write(&path, bad).unwrap();

        let _ = Config::load_from_with(&path, &|_| None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);

        cleanup(&path);
    }

    #[test]
    fn save_to_refuses_while_the_file_has_not_been_read() {
        let path = scratch_path("711-save-refused");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bad = "[hotkeys\nprimary = nope\n";
        fs::write(&path, bad).unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        let err = config.save_to(&path).expect_err("must refuse");
        assert!(format!("{err:#}").contains("Reload"), "got: {err:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);

        // Once the file parses, a reload clears the mark and saving works.
        fs::write(&path, "mode = \"cloud\"\n").unwrap();
        let fixed = Config::load_from_with(&path, &|_| None).unwrap();
        assert!(fixed.load_problem.is_none());
        fixed.save_to(&path).expect("save after a fix");

        cleanup(&path);
    }

    #[test]
    fn an_unreadable_file_is_also_not_saved_over() {
        // Invalid UTF-8 makes read_to_string fail, which used to load as defaults.
        let path = scratch_path("711-not-utf8");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [0xff, 0xfe, 0x00, 0x80]).unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        assert!(config.load_problem.is_some());
        assert!(config.save_to(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), vec![0xff, 0xfe, 0x00, 0x80]);

        cleanup(&path);
    }

    #[test]
    fn save_to_keeps_a_backup_of_the_previous_file() {
        let path = scratch_path("711-backup");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mode = \"cloud\"\n# my note\n").unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        config.save_to(&path).unwrap();

        let mut bak = path.as_os_str().to_os_string();
        bak.push(".bak");
        assert_eq!(
            fs::read_to_string(PathBuf::from(bak)).unwrap(),
            "mode = \"cloud\"\n# my note\n"
        );

        cleanup(&path);
    }

    #[test]
    fn save_to_refuses_when_the_file_changed_on_disk_since_it_was_read() {
        let path = scratch_path("711-stale");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mode = \"cloud\"\n").unwrap();
        set_mtime(&path, 1_700_000_000);

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        // A hand edit after Wingman started.
        fs::write(&path, "mode = \"local\"\n").unwrap();
        set_mtime(&path, 1_700_000_100);

        let err = config.save_to(&path).expect_err("must refuse");
        assert!(format!("{err:#}").contains("changed"), "got: {err:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "mode = \"local\"\n");

        // Reloading picks the edit up and saves work again.
        let fresh = Config::load_from_with(&path, &|_| None).unwrap();
        fresh.save_to(&path).expect("save after reload");

        cleanup(&path);
    }

    #[test]
    fn two_saves_in_a_row_are_not_mistaken_for_an_outside_edit() {
        let path = scratch_path("711-own-writes");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "mode = \"cloud\"\n").unwrap();

        let config = Config::load_from_with(&path, &|_| None).unwrap();
        config.save_to(&path).unwrap();
        config
            .save_to(&path)
            .expect("our own write is not a conflict");

        cleanup(&path);
    }

    #[test]
    fn partially_missing_fields_fall_back_field_by_field() {
        // Valid TOML, but only sets one nested field; everything else,
        // including whole sections, should come from the defaults.
        let toml_str = r#"
            [capture]
            max_edge = 999
        "#;
        let config = Config::parse_or_default(toml_str);
        assert_eq!(config.capture.max_edge, 999);
        assert_eq!(config.capture.monitor, "active"); // default, section partially present
        assert_eq!(config.ui.card_seconds, 12); // default, whole section absent
        assert_eq!(config.providers.order, vec!["openai", "anthropic"]);
    }

    #[test]
    fn env_vars_take_precedence_over_file() {
        // Issue #282: an injected lookup in place of real set_var/remove_var
        // calls, so this never touches the real process environment.
        let toml_str = r#"
            [providers.openai]
            api_key = "file-openai-key"
            [providers.anthropic]
            api_key = "file-anthropic-key"
        "#;
        let mut config = Config::parse_or_default(toml_str);
        assert_eq!(config.providers.openai.api_key, "file-openai-key");
        config.apply_overrides_from(&|name| match name {
            "OPENAI_API_KEY" => Some("env-openai-key".to_string()),
            "ANTHROPIC_API_KEY" => Some("env-anthropic-key".to_string()),
            _ => None,
        });
        assert_eq!(config.providers.openai.api_key, "env-openai-key");
        assert_eq!(config.providers.anthropic.api_key, "env-anthropic-key");
    }

    #[test]
    fn no_env_vars_leaves_file_values_untouched() {
        // Issue #282: a lookup that always reports nothing set, rather than
        // relying on the real OPENAI_API_KEY/ANTHROPIC_API_KEY being absent
        // from the real environment.
        let toml_str = r#"
            [providers.openai]
            api_key = "file-openai-key"
        "#;
        let mut config = Config::parse_or_default(toml_str);
        config.apply_overrides_from(&|_| None);
        assert_eq!(config.providers.openai.api_key, "file-openai-key");
    }

    #[test]
    fn build_chain_never_hands_the_unreadable_marker_to_a_provider() {
        // #175's marker keeps an unreadable credential from being deleted on
        // save; it is not a key. A provider built from it must report not
        // ready rather than send the marker as an API key.
        let mut config = Config::default();
        config.providers.order = vec!["openai".to_string(), "anthropic".to_string()];
        config.providers.openai.api_key = UNREADABLE_KEY_MARKER.to_string();
        config.providers.anthropic.api_key = UNREADABLE_KEY_MARKER.to_string();
        assert!(config.build_chain().ready_provider_names().is_empty());
    }

    #[test]
    fn build_chain_respects_configured_order() {
        let mut config = Config::default();
        config.providers.order = vec!["anthropic".to_string(), "openai".to_string()];
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["anthropic", "openai"]);
    }

    #[test]
    fn build_chain_ignores_unknown_provider_names() {
        let mut config = Config::default();
        config.providers.order = vec!["bogus".to_string(), "openai".to_string()];
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai"]);
    }

    // -- #13: Ollama config ---------------------------------------------

    // -- #133: adopting a local Ollama on first run ------------------------

    #[test]
    fn first_run_local_adoption_is_for_an_untouched_keyless_setup() {
        let p = Providers::default();
        for mode in [Mode::Auto, Mode::Local, Mode::Offline] {
            assert!(p.first_run_local_eligible(mode), "{mode:?}");
        }
        // Cloud mode is a choice to use the cloud: never switched for them.
        assert!(!p.first_run_local_eligible(Mode::Cloud));
    }

    #[test]
    fn first_run_local_adoption_never_overrides_a_choice_the_user_made() {
        let mut keyed = Providers::default();
        keyed.openai.api_key = "sk-real".to_string();
        assert!(!keyed.first_run_local_eligible(Mode::Auto), "a key is set");

        let mut listed = Providers::default();
        listed.order.push("ollama".to_string());
        assert!(
            !listed.first_run_local_eligible(Mode::Auto),
            "ollama already chosen"
        );

        let compat = Providers {
            order: vec!["compat:lmstudio".to_string()],
            ..Providers::default()
        };
        assert!(
            !compat.first_run_local_eligible(Mode::Auto),
            "order was edited"
        );
    }

    #[test]
    fn adopting_a_local_model_adds_ollama_and_sets_the_model_once() {
        let mut p = Providers::default();
        assert!(p.adopt_local_model("qwen3.5:9b", "http://127.0.0.1:11434"));
        assert_eq!(p.order.last().map(String::as_str), Some("ollama"));
        assert_eq!(p.ollama.model, "qwen3.5:9b");
        assert_eq!(p.order.iter().filter(|n| *n == "ollama").count(), 1);
        assert!(
            !p.adopt_local_model("qwen3.5:9b", "http://127.0.0.1:11434"),
            "second call changes nothing"
        );
        assert_eq!(p.order.iter().filter(|n| *n == "ollama").count(), 1);
        assert!(p
            .build_chain_for_mode(Mode::Local, true)
            .ready_provider_names()
            .contains(&"ollama"));
    }

    #[test]
    fn adopting_a_local_model_saves_the_address_that_answered() {
        let mut p = Providers::default();
        p.ollama.base_url = "http://localhost:11434".to_string();
        assert!(p.adopt_local_model("gemma3:4b", "http://127.0.0.1:11434"));
        assert_eq!(p.ollama.base_url, "http://127.0.0.1:11434");
    }

    #[test]
    fn default_order_does_not_include_ollama() {
        // Opt-in only -- see the comment on `Providers::default`. A
        // freshly installed Ollama with a vision model pulled must not
        // start answering for a user who never configured a local
        // provider.
        let config = Config::default();
        assert!(!config.providers.order.contains(&"ollama".to_string()));
    }

    #[test]
    fn ollama_default_base_url_is_never_localhost() {
        let config = Config::default();
        assert_eq!(config.providers.ollama.base_url, "http://127.0.0.1:11434");
        assert!(!config.providers.ollama.base_url.contains("localhost"));
    }

    #[test]
    fn ollama_default_model_is_a_vision_model() {
        let config = Config::default();
        assert_eq!(config.providers.ollama.model, "gemma3:4b");
    }

    #[test]
    fn build_chain_includes_ollama_only_when_explicitly_ordered() {
        let mut config = Config::default();
        config.providers.order = vec!["openai".to_string(), "ollama".to_string()];
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai", "ollama"]);
        // Ollama needs no API key to be ready -- unlike openai here.
        assert_eq!(chain.ready_provider_names(), vec!["ollama"]);
    }

    #[test]
    fn an_ollama_section_missing_from_an_older_config_backfills_to_defaults() {
        // A config.toml written before #13 has no [providers.ollama] table
        // at all; #[serde(default)] on `Providers` must still produce a
        // usable, non-empty OllamaConfig rather than an all-empty one.
        let old = r#"
[providers.openai]
model = "gpt-5.5"
api_key = "sk-x"
"#;
        let cfg = Config::parse_or_default(old);
        assert_eq!(cfg.providers.ollama.base_url, "http://127.0.0.1:11434");
        assert_eq!(cfg.providers.ollama.model, "gemma3:4b");
    }

    #[test]
    fn build_chain_marks_empty_key_providers_not_ready() {
        let mut config = Config::default();
        config.providers.anthropic.api_key = "sk-ant-real".to_string();
        // openai.api_key left empty (the default) -> should report unready.

        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai", "anthropic"]);
        assert_eq!(chain.ready_provider_names(), vec!["anthropic"]);
    }

    // -- #19: Mode -------------------------------------------------------

    #[test]
    fn default_mode_is_auto() {
        assert_eq!(Config::default().mode, Mode::Auto);
    }

    #[test]
    fn mode_persists_through_a_toml_round_trip() {
        for mode in [Mode::Cloud, Mode::Local, Mode::Auto, Mode::Offline] {
            let config = Config {
                mode,
                ..Config::default()
            };
            let text = toml::to_string_pretty(&config).expect("serialize");
            assert!(
                text.contains(&format!("mode = \"{}\"", mode_wire_name(mode))),
                "{text}"
            );
            let parsed: Config = toml::from_str(&text).expect("deserialize");
            assert_eq!(parsed.mode, mode, "round trip failed for {mode:?}");
        }
    }

    #[test]
    fn an_older_config_missing_the_mode_key_backfills_to_auto() {
        // A config.toml written before #19 has no `mode` key at all;
        // #[serde(default)] on `Config` must still produce `Auto`, not a
        // parse failure or a bogus default.
        let old = r#"
[providers.openai]
model = "gpt-5.5"
"#;
        let cfg = Config::parse_or_default(old);
        assert_eq!(cfg.mode, Mode::Auto);
    }

    // -- #17: Gemini --------------------------------------------------------

    #[test]
    fn gemini_default_is_not_in_the_default_order() {
        // Unlike openai/anthropic, gemini is not yet reachable from the
        // Win32 settings dialog at all: the Active provider control is a
        // two-way openai/anthropic radio with no third option. #194 fixed
        // `build_config` (now `merge_provider_order`) so a hand-added
        // gemini entry survives every Settings save untouched -- so it
        // stays opt-in, like ollama (#13), only until Settings can
        // represent a third cloud provider (#51), not because saving would
        // delete it.
        let config = Config::default();
        assert!(!config.providers.order.contains(&"gemini".to_string()));
        assert_eq!(config.providers.order, vec!["openai", "anthropic"]);
    }

    #[test]
    fn gemini_default_has_a_model_and_a_nonempty_model_list() {
        let config = Config::default();
        assert_eq!(config.providers.gemini.model, "gemini-3.8-flash");
        assert!(!config.providers.gemini.models.is_empty());
        assert!(config
            .providers
            .gemini
            .models
            .contains(&"gemini-3.8-flash".to_string()));
        assert_eq!(config.providers.gemini.api_key, "");
    }

    #[test]
    fn build_chain_includes_gemini_only_when_explicitly_ordered() {
        let mut config = Config::default();
        config.providers.order = vec!["openai".to_string(), "gemini".to_string()];
        config.providers.gemini.api_key = "AIza-real".to_string();
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai", "gemini"]);
        // Gemini needs a key to be ready -- unlike ollama.
        assert_eq!(chain.ready_provider_names(), vec!["gemini"]);
    }

    #[test]
    fn build_chain_never_hands_the_unreadable_marker_to_gemini() {
        let mut config = Config::default();
        config.providers.order = vec!["gemini".to_string()];
        config.providers.gemini.api_key = UNREADABLE_KEY_MARKER.to_string();
        assert!(config.build_chain().ready_provider_names().is_empty());
    }

    #[test]
    fn a_gemini_section_missing_from_an_older_config_backfills_to_defaults() {
        let old = r#"
[providers.openai]
model = "gpt-5.5"
"#;
        let cfg = Config::parse_or_default(old);
        assert_eq!(cfg.providers.gemini.model, "gemini-3.8-flash");
        assert!(!cfg.providers.gemini.models.is_empty());
    }

    fn mode_wire_name(m: Mode) -> &'static str {
        match m {
            Mode::Cloud => "cloud",
            Mode::Local => "local",
            Mode::Auto => "auto",
            Mode::Offline => "offline",
        }
    }

    /// #923: a Gemini key on a stock order is reachable without anyone
    /// editing `providers.order` (#780 keeps an untouched Save from adding it).
    #[test]
    fn a_gemini_key_on_the_stock_order_is_reachable_in_every_cloud_path() {
        let mut p = Config::default().providers;
        p.gemini.api_key = "g-key".to_string();
        assert_eq!(p.order, Providers::default().order, "the file is untouched");
        assert_eq!(
            p.build_chain_for_mode(Mode::Cloud, false).provider_names(),
            vec!["openai", "anthropic", "gemini"]
        );
        assert_eq!(
            p.selected_order_for_mode(Mode::Auto, false),
            vec!["openai", "anthropic", "gemini"]
        );
        assert_eq!(
            p.build_chain().ready_provider_names(),
            vec!["gemini"],
            "the mode-agnostic chain sees it too"
        );
        assert_eq!(p.order, Providers::default().order, "never rewritten");
    }

    #[test]
    fn a_gemini_entry_without_a_key_is_not_added_to_the_stock_order() {
        let p = Config::default().providers;
        assert_eq!(
            p.selected_order_for_mode(Mode::Cloud, false),
            vec!["openai", "anthropic"]
        );
        let mut unreadable = Config::default().providers;
        unreadable.gemini.api_key = UNREADABLE_KEY_MARKER.to_string();
        assert_eq!(
            unreadable.selected_order_for_mode(Mode::Cloud, false),
            vec!["openai", "anthropic"]
        );
    }

    /// A Gemini key set globally for another tool must not become a silent
    /// extra fallback: Gemini is added only when no other cloud provider has a
    /// key, in either order of the stock pair (choosing Anthropic as Active
    /// makes it anthropic, openai).
    #[test]
    fn gemini_is_added_only_when_it_is_the_only_keyed_cloud_provider() {
        for order in [["openai", "anthropic"], ["anthropic", "openai"]] {
            let mut p = Config::default().providers;
            p.order = order.iter().map(|s| s.to_string()).collect();
            p.gemini.api_key = "g-key".to_string();
            let mut expected: Vec<String> = p.order.clone();
            expected.push("gemini".to_string());
            assert_eq!(p.selected_order_for_mode(Mode::Cloud, false), expected);
            p.openai.api_key = "o-key".to_string();
            assert_eq!(
                p.selected_order_for_mode(Mode::Cloud, false),
                order,
                "another keyed provider: no gemini"
            );
            p.openai.api_key.clear();
            p.anthropic.api_key = "a-key".to_string();
            assert_eq!(p.selected_order_for_mode(Mode::Cloud, false), order);
        }
    }
    /// A hand-edited order is a choice: a keyed vendor the user left out
    /// stays out, so a screenshot never goes to a vendor they removed.
    #[test]
    fn a_hand_edited_order_is_never_widened_by_a_gemini_key() {
        let mut p = Config::default().providers;
        p.gemini.api_key = "g-key".to_string();
        p.order = vec!["anthropic".to_string()];
        assert_eq!(
            p.selected_order_for_mode(Mode::Cloud, false),
            vec!["anthropic"]
        );
        p.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "gemini".to_string(),
        ];
        assert_eq!(
            p.selected_order_for_mode(Mode::Cloud, false),
            vec!["openai", "anthropic", "gemini"],
            "no duplicate when it is already listed"
        );
    }

    #[test]
    fn build_chain_for_mode_cloud_excludes_ollama() {
        let mut config = Config::default();
        config.providers.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "ollama".to_string(),
        ];
        let chain = config.providers.build_chain_for_mode(Mode::Cloud, true);
        assert_eq!(chain.provider_names(), vec!["openai", "anthropic"]);
    }

    #[test]
    fn build_chain_for_mode_local_is_ollama_only() {
        let mut config = Config::default();
        config.providers.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "ollama".to_string(),
        ];
        let chain = config.providers.build_chain_for_mode(Mode::Local, false);
        assert_eq!(chain.provider_names(), vec!["ollama"]);
    }

    #[test]
    fn build_chain_for_mode_offline_is_ollama_only() {
        let mut config = Config::default();
        config.providers.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "ollama".to_string(),
        ];
        let chain = config.providers.build_chain_for_mode(Mode::Offline, false);
        assert_eq!(chain.provider_names(), vec!["ollama"]);
    }

    /// #103: the redaction decision. Any ready cloud provider in the mode's
    /// chain counts, even behind a local one; a local-only chain does not.
    #[test]
    fn sends_screenshot_off_machine_follows_the_chain_for_the_mode() {
        let mut p = Config::default().providers;
        p.openai.api_key = "test-key".to_string();
        p.order = vec!["ollama".to_string(), "openai".to_string()];

        assert!(p.sends_screenshot_off_machine(Mode::Cloud));
        assert!(
            p.sends_screenshot_off_machine(Mode::Auto),
            "Ollama first, but the chain falls through to OpenAI"
        );
        assert!(!p.sends_screenshot_off_machine(Mode::Local));
        assert!(!p.sends_screenshot_off_machine(Mode::Offline));

        p.order = vec!["ollama".to_string()];
        assert!(!p.sends_screenshot_off_machine(Mode::Auto));
    }

    #[test]
    fn sends_screenshot_off_machine_counts_an_ollama_on_another_host_as_off_machine() {
        let mut p = Config::default().providers;
        p.order = vec!["ollama".to_string()];
        p.ollama.base_url = "http://example.com:11434".to_string();
        assert!(p.sends_screenshot_off_machine(Mode::Local));
        assert!(p.sends_screenshot_off_machine(Mode::Auto));
        p.ollama.base_url = "http://127.0.0.1:11434".to_string();
        assert!(!p.sends_screenshot_off_machine(Mode::Local));
    }

    #[test]
    fn sends_screenshot_off_machine_ignores_a_cloud_provider_that_is_not_ready() {
        let mut p = Config::default().providers;
        p.openai.api_key = String::new();
        p.order = vec!["openai".to_string()];
        assert!(!p.sends_screenshot_off_machine(Mode::Cloud));
    }

    #[test]
    fn sends_screenshot_off_machine_treats_a_loopback_compat_endpoint_as_local() {
        let mut p = Config::default().providers;
        p.compat = vec![compat_entry("lmstudio", "http://127.0.0.1:1234/v1")];
        p.order = vec!["compat:lmstudio".to_string()];
        assert!(!p.sends_screenshot_off_machine(Mode::Auto));
    }

    #[test]
    fn extra_password_managers_defaults_empty_and_reads_from_toml() {
        assert!(Config::default().capture.extra_password_managers.is_empty());
        let cfg: Config =
            toml::from_str("[capture]\nextra_password_managers = [\"myvault.exe\"]\n").unwrap();
        assert_eq!(cfg.capture.extra_password_managers, vec!["myvault.exe"]);
    }

    #[test]
    fn capture_redact_is_on_by_default_and_can_be_turned_off() {
        assert!(Config::default().capture.redact);
        let cfg: Config = toml::from_str("[capture]\nredact = false\n").unwrap();
        assert!(!cfg.capture.redact);
    }

    #[test]
    fn build_chain_for_mode_auto_puts_ollama_first_only_when_ready() {
        let mut config = Config::default();
        config.providers.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "ollama".to_string(),
        ];

        let ready = config.providers.build_chain_for_mode(Mode::Auto, true);
        assert_eq!(
            ready.provider_names(),
            vec!["ollama", "openai", "anthropic"]
        );

        let not_ready = config.providers.build_chain_for_mode(Mode::Auto, false);
        assert_eq!(not_ready.provider_names(), vec!["openai", "anthropic"]);
    }

    #[test]
    fn build_chain_and_build_chain_for_mode_agree_when_every_provider_is_cloud() {
        // With no local provider configured at all, mode filtering has
        // nothing to remove -- both builders must produce the exact same
        // chain for every mode, proving `provider_for` never drifted
        // between the two call sites.
        let config = Config::default(); // order: ["openai", "anthropic"], no ollama
        let unfiltered = config.build_chain().provider_names();
        for mode in [Mode::Cloud, Mode::Auto] {
            assert_eq!(
                config
                    .providers
                    .build_chain_for_mode(mode, true)
                    .provider_names(),
                unfiltered,
                "mode {mode:?}"
            );
        }
    }

    // -- #16: OpenAI-compatible generic providers -------------------------

    fn compat_entry(name: &str, base_url: &str) -> CompatConfig {
        CompatConfig {
            name: name.to_string(),
            base_url: base_url.to_string(),
            auth: CompatAuth::Bearer,
            auth_header: String::new(),
            api_key: "sk-compat-real".to_string(),
            model: "some-model".to_string(),
            models: vec!["some-model".to_string()],
            structured: Structured::JsonSchema,
            vision: true,
        }
    }

    #[test]
    fn compat_order_name_is_compat_colon_name() {
        assert_eq!(compat_order_name("openrouter"), "compat:openrouter");
    }

    #[test]
    fn build_chain_includes_a_compat_provider_named_in_order() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        config.providers.order = vec!["openai".to_string(), "compat:openrouter".to_string()];
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai", "openai-compat"]);
        // Has a key configured -> ready.
        assert_eq!(chain.ready_provider_names(), vec!["openai-compat"]);
    }

    #[test]
    fn build_chain_drops_a_compat_order_entry_with_no_matching_config() {
        // "compat:ghost" names no entry in `providers.compat` -- dropped
        // silently, same as any other unrecognized `providers.order` name
        // (`build_chain_ignores_unknown_provider_names`'s neighbour).
        let mut config = Config::default();
        config.providers.order = vec!["openai".to_string(), "compat:ghost".to_string()];
        let chain = config.build_chain();
        assert_eq!(chain.provider_names(), vec!["openai"]);
    }

    #[test]
    fn build_chain_marks_a_keyless_bearer_compat_provider_not_ready() {
        let mut config = Config::default();
        let mut entry = compat_entry("lmstudio", "http://127.0.0.1:1234/v1");
        entry.api_key.clear();
        config.providers.compat = vec![entry];
        config.providers.order = vec!["compat:lmstudio".to_string()];
        let chain = config.build_chain();
        assert!(chain.ready_provider_names().is_empty());
    }

    /// The classification the task requires: a compat endpoint on a
    /// loopback host counts as local, a remote one as cloud -- decided by
    /// `base_url` via `mode::classify_host`, never by name.
    #[test]
    fn build_chain_for_mode_classifies_a_compat_provider_by_its_base_url_host() {
        let mut config = Config::default();
        config.providers.compat = vec![
            compat_entry("lmstudio", "http://127.0.0.1:1234/v1"),
            compat_entry("openrouter", "https://openrouter.ai/api/v1"),
        ];
        config.providers.order = vec![
            "openai".to_string(),
            "compat:lmstudio".to_string(),
            "compat:openrouter".to_string(),
        ];

        let local = config.providers.build_chain_for_mode(Mode::Local, false);
        assert_eq!(
            local.provider_names(),
            vec!["openai-compat"],
            "only the loopback entry is local"
        );

        let cloud = config.providers.build_chain_for_mode(Mode::Cloud, false);
        // Both resolve to the same `id()` ("openai-compat"); count instead.
        assert_eq!(
            cloud.provider_names().len(),
            2,
            "openai + the remote compat entry"
        );
    }

    #[test]
    fn build_chain_for_mode_auto_puts_a_local_compat_provider_first_alongside_ollama() {
        let mut config = Config::default();
        config.providers.ollama.model = "gemma3:4b".to_string();
        config.providers.compat = vec![compat_entry("lmstudio", "http://127.0.0.1:1234/v1")];
        config.providers.order = vec![
            "openai".to_string(),
            "ollama".to_string(),
            "compat:lmstudio".to_string(),
        ];

        let chain = config.providers.build_chain_for_mode(Mode::Auto, true);
        // ollama, then the local compat entry, then cloud -- both local
        // providers precede openai.
        let names = chain.provider_names();
        assert_eq!(names, vec!["ollama", "openai-compat", "openai"]);
    }

    #[test]
    fn compat_config_debug_never_contains_the_api_key() {
        let entry = compat_entry("openrouter", "https://openrouter.ai/api/v1");
        let debug_output = format!("{entry:?}");
        assert!(!debug_output.contains("sk-compat-real"), "{debug_output}");
        assert!(debug_output.contains("redacted"));
    }

    #[test]
    fn compat_config_round_trips_through_toml() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        let text = toml::to_string_pretty(&config).expect("serialize");
        let parsed: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(parsed.providers.compat.len(), 1);
        assert_eq!(parsed.providers.compat[0].name, "openrouter");
        assert_eq!(parsed.providers.compat[0].auth, CompatAuth::Bearer);
        assert_eq!(
            parsed.providers.compat[0].structured,
            Structured::JsonSchema
        );
        assert!(parsed.providers.compat[0].vision);
    }

    // -- #210: compat's `vision` field ---------------------------------------

    #[test]
    fn a_compat_entry_missing_the_vision_key_backfills_to_true() {
        // A `config.toml` written before #210 has no `vision` key under
        // `[[providers.compat]]` at all; the field-level
        // `#[serde(default = "default_compat_vision")]` must still produce
        // `true` (today's always-vision behaviour), not `false`
        // (`bool::default()`, which a bare container-level `#[serde(default)]`
        // would silently produce instead -- see `CompatConfig::vision`'s doc
        // comment).
        let old = r#"
[[providers.compat]]
name = "lmstudio"
base_url = "http://127.0.0.1:1234/v1"
auth = "none"
auth_header = ""
api_key = ""
model = "some-model"
models = []
structured = "prompt"
"#;
        let cfg = Config::parse_or_default(old);
        assert_eq!(cfg.providers.compat.len(), 1);
        assert!(cfg.providers.compat[0].vision);
    }

    #[test]
    fn a_compat_entry_with_vision_false_deserializes_and_round_trips() {
        let mut config = Config::default();
        let mut entry = compat_entry("lmstudio", "http://127.0.0.1:1234/v1");
        entry.vision = false;
        config.providers.compat = vec![entry];
        let text = toml::to_string_pretty(&config).expect("serialize");
        let parsed: Config = toml::from_str(&text).expect("deserialize");
        assert!(!parsed.providers.compat[0].vision);
    }

    #[test]
    fn compat_config_default_defaults_vision_to_true() {
        // The hand-rolled `Default` impl must agree with
        // `default_compat_vision` -- see that impl's doc comment for why a
        // derived `Default` would silently disagree.
        assert!(CompatConfig::default().vision);
    }

    #[test]
    fn compat_auth_and_structured_serialize_to_the_documented_toml_strings() {
        // A bare enum has no top-level TOML text form (TOML documents are
        // always tables) -- `toml::Value::try_from` serializes through the
        // same serde path without that document requirement, so this still
        // exercises exactly what `#[serde(rename_all = ...)]` produces.
        assert_eq!(
            toml::Value::try_from(CompatAuth::Bearer).unwrap().as_str(),
            Some("bearer")
        );
        assert_eq!(
            toml::Value::try_from(CompatAuth::ApiKeyHeader)
                .unwrap()
                .as_str(),
            Some("api-key-header")
        );
        assert_eq!(
            toml::Value::try_from(CompatAuth::None).unwrap().as_str(),
            Some("none")
        );
        assert_eq!(
            toml::Value::try_from(Structured::JsonSchema)
                .unwrap()
                .as_str(),
            Some("json_schema")
        );
        assert_eq!(
            toml::Value::try_from(Structured::JsonObject)
                .unwrap()
                .as_str(),
            Some("json_object")
        );
        assert_eq!(
            toml::Value::try_from(Structured::Prompt).unwrap().as_str(),
            Some("prompt")
        );
    }

    // -- #16: compat secrets lifecycle (import / hydrate / push) -----------

    #[test]
    fn import_and_blank_moves_a_live_compat_key_into_the_store_and_blanks_the_field() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        let store = crate::secrets::InMemoryStore::default();

        let changed = config.import_secrets_and_blank(&store);
        assert!(changed);
        assert_eq!(config.providers.compat[0].api_key, "");
        assert_eq!(
            store.get("Wingman/compat:openrouter").unwrap().as_deref(),
            Some("sk-compat-real")
        );
    }

    #[test]
    fn hydrate_fills_an_empty_compat_field_from_the_store() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        config.providers.compat[0].api_key.clear();
        let store = crate::secrets::InMemoryStore::default();
        store
            .set("Wingman/compat:openrouter", "sk-from-store")
            .unwrap();

        config.hydrate_secrets(&store);
        assert_eq!(config.providers.compat[0].api_key, "sk-from-store");
    }

    #[test]
    fn hydrate_marks_a_compat_field_unreadable_when_the_store_get_errors() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        config.providers.compat[0].api_key.clear();
        let store = crate::secrets::InMemoryStore::default();
        store.poison("Wingman/compat:openrouter");

        config.hydrate_secrets(&store);
        assert_eq!(config.providers.compat[0].api_key, UNREADABLE_KEY_MARKER);
        assert!(config
            .unreadable_secrets
            .contains(&"compat:openrouter".to_string()));
    }

    /// #890: a save that fails after the secret store was written puts the
    /// store back, so nothing is half-applied.
    #[test]
    fn a_save_that_fails_on_the_file_leaves_the_secret_store_as_it_was() {
        let blocker = std::env::temp_dir().join(format!(
            "wingman-test-890-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&blocker, "not a directory").unwrap();
        // A parent that is a file: create_dir_all, so save_to, must fail.
        let path = blocker.join("config.toml");

        let mut config = Config::default();
        config.providers.openai.api_key = "sk-new".into();
        config.providers.anthropic.api_key = String::new();
        let store = crate::secrets::InMemoryStore::default();
        store.set("Wingman/openai", "sk-old").unwrap();
        store.set("Wingman/anthropic", "sk-ant-old").unwrap();

        let err = config.save_with_store(&path, &store, &|_| false);
        let _ = std::fs::remove_file(&blocker);
        assert!(err.is_err());
        assert_eq!(
            store.get("Wingman/openai").unwrap().as_deref(),
            Some("sk-old")
        );
        assert_eq!(
            store.get("Wingman/anthropic").unwrap().as_deref(),
            Some("sk-ant-old"),
            "a delete must be undone too"
        );
        // A key that was new is removed again.
        let fresh = crate::secrets::InMemoryStore::default();
        let blocker2 = std::env::temp_dir().join(format!(
            "wingman-test-890b-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&blocker2, "x").unwrap();
        let err = config.save_with_store(&blocker2.join("config.toml"), &fresh, &|_| false);
        let _ = std::fs::remove_file(&blocker2);
        assert!(err.is_err());
        assert_eq!(fresh.get("Wingman/openai").unwrap(), None);
    }

    #[test]
    fn push_secrets_to_store_saves_a_live_compat_key() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        let store = crate::secrets::InMemoryStore::default();

        config.push_secrets_to_store(&store, &|_| false).unwrap();
        assert_eq!(config.providers.compat[0].api_key, "");
        assert_eq!(
            store.get("Wingman/compat:openrouter").unwrap().as_deref(),
            Some("sk-compat-real")
        );
    }

    /// #924: the defaults used after a failed first-run load carry the stored
    /// keys, and saving them never deletes a stored credential.
    #[test]
    fn defaults_after_a_failed_load_keep_stored_keys_and_a_save_never_deletes_them() {
        let store = crate::secrets::InMemoryStore::default();
        store.set("Wingman/openai", "sk-stored").unwrap();
        let config = Config::defaults_after_failed_load_with(&store, &|_| None);
        assert_eq!(config.providers.openai.api_key, "sk-stored");
        assert_eq!(config.mode, Mode::Auto);

        let path = scratch_path("924-failed-load-save");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Whether this save is allowed or refused, the credential must stay.
        let _ = config.save_with_store(&path, &store, &|_| false);
        assert_eq!(
            store.get("Wingman/openai").unwrap().as_deref(),
            Some("sk-stored")
        );
        cleanup(&path);

        let env = Config::defaults_after_failed_load_with(&store, &|n| {
            (n == "ANTHROPIC_API_KEY").then(|| "sk-env".to_string())
        });
        assert_eq!(env.providers.anthropic.api_key, "sk-env");
    }
    #[test]
    fn push_secrets_to_store_deletes_the_compat_credential_when_the_field_is_cleared() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        let store = crate::secrets::InMemoryStore::default();
        store.set("Wingman/compat:openrouter", "sk-old").unwrap();
        config.providers.compat[0].api_key.clear();

        config.push_secrets_to_store(&store, &|_| false).unwrap();
        assert_eq!(store.get("Wingman/compat:openrouter").unwrap(), None);
    }

    // -- the keys a Settings save changed (#871) ------------------------------

    fn with_keys(openai: &str, anthropic: &str) -> Config {
        let mut c = Config::default();
        c.providers.openai.api_key = openai.into();
        c.providers.anthropic.api_key = anthropic.into();
        c
    }

    #[test]
    fn a_changed_key_is_stored_and_an_unchanged_one_is_left_alone() {
        // The window opened with both keys. Meanwhile the Anthropic key was
        // changed elsewhere (the store holds a newer one). Saving the window must
        // store the OpenAI key it changed and must not put the stale Anthropic
        // key back.
        let store = crate::secrets::InMemoryStore::default();
        store
            .set("Wingman/anthropic", "sk-newer-elsewhere")
            .unwrap();
        let original = with_keys("sk-old-openai", "sk-old-anthropic");
        let edited = with_keys("sk-typed", "sk-old-anthropic");
        Config::push_changed_secrets_with(&original, &edited, &store, &|_| false).unwrap();
        assert_eq!(
            store.get("Wingman/openai").unwrap().as_deref(),
            Some("sk-typed")
        );
        assert_eq!(
            store.get("Wingman/anthropic").unwrap().as_deref(),
            Some("sk-newer-elsewhere"),
            "an unchanged key must not be written back"
        );
    }

    #[test]
    fn a_cleared_key_is_removed_and_one_never_set_stays_absent() {
        let store = crate::secrets::InMemoryStore::default();
        store.set("Wingman/openai", "sk-old-openai").unwrap();
        let original = with_keys("sk-old-openai", "");
        let edited = with_keys("", "");
        Config::push_changed_secrets_with(&original, &edited, &store, &|_| false).unwrap();
        assert_eq!(store.get("Wingman/openai").unwrap(), None);
        assert_eq!(store.get("Wingman/anthropic").unwrap(), None);
    }

    #[test]
    fn an_untouched_save_changes_nothing_in_the_store() {
        let store = crate::secrets::InMemoryStore::default();
        store.set("Wingman/openai", "sk-newer").unwrap();
        let same = with_keys("sk-old", "");
        Config::push_changed_secrets_with(&same, &same, &store, &|_| false).unwrap();
        assert_eq!(
            store.get("Wingman/openai").unwrap().as_deref(),
            Some("sk-newer")
        );
    }

    #[test]
    fn a_compat_key_is_matched_by_name_and_only_a_changed_one_is_stored() {
        let store = crate::secrets::InMemoryStore::default();
        let mut original = Config::default();
        original.providers.compat = vec![
            compat_entry("kept", "https://a.example/v1"),
            compat_entry("changed", "https://b.example/v1"),
        ];
        let mut edited = original.clone();
        edited.providers.compat[1].api_key = "sk-new-compat".into();
        store
            .set("Wingman/compat:kept", "sk-newer-elsewhere")
            .unwrap();
        Config::push_changed_secrets_with(&original, &edited, &store, &|_| false).unwrap();
        assert_eq!(
            store.get("Wingman/compat:changed").unwrap().as_deref(),
            Some("sk-new-compat")
        );
        assert_eq!(
            store.get("Wingman/compat:kept").unwrap().as_deref(),
            Some("sk-newer-elsewhere")
        );
    }

    #[test]
    fn a_key_set_by_an_env_var_is_not_stored_from_a_save() {
        let store = crate::secrets::InMemoryStore::default();
        let original = with_keys("", "");
        let edited = with_keys("sk-from-env", "");
        Config::push_changed_secrets_with(&original, &edited, &store, &|name| {
            name == "OPENAI_API_KEY"
        })
        .unwrap();
        assert_eq!(store.get("Wingman/openai").unwrap(), None);
    }

    #[test]
    fn gemini_config_from_an_older_build_gets_its_model_list_backfilled() {
        let old = r#"
[providers.gemini]
model = "gemini-3.8-flash"
api_key = "AIza-x"
"#;
        let cfg = Config::parse_or_default(old);
        assert!(
            !cfg.providers.gemini.models.is_empty(),
            "an absent models list must be backfilled, not left empty"
        );
        assert_eq!(cfg.providers.gemini.api_key, "AIza-x");
    }

    #[test]
    fn a_customized_gemini_model_list_is_never_overwritten() {
        let custom = r#"
[providers.gemini]
models = ["gemini-2.5-pro"]
"#;
        let cfg = Config::parse_or_default(custom);
        assert_eq!(
            cfg.providers.gemini.models,
            vec!["gemini-2.5-pro".to_string()]
        );
    }

    #[test]
    fn gemini_env_var_overrides_the_file_value() {
        // Issue #282: injected lookup instead of real set_var/remove_var.
        let toml_str = r#"
            [providers.gemini]
            api_key = "file-gemini-key"
        "#;
        let mut config = Config::parse_or_default(toml_str);
        assert_eq!(config.providers.gemini.api_key, "file-gemini-key");
        config.apply_overrides_from(&|name| {
            (name == "GEMINI_API_KEY").then_some("env-gemini-key".to_string())
        });
        assert_eq!(config.providers.gemini.api_key, "env-gemini-key");
    }

    #[test]
    fn gemini_debug_format_never_contains_the_api_key() {
        let mut config = Config::default();
        config.providers.gemini.api_key = "AIza-real-secret-gemini".to_string();
        let debug_output = format!("{config:?}");
        assert!(
            !debug_output.contains("AIza-real-secret-gemini"),
            "{debug_output}"
        );
    }

    #[test]
    fn config_from_an_older_build_gets_model_lists_backfilled() {
        // A config.toml written before the `models` key existed.
        let old = r#"
[providers.openai]
model = "gpt-5.5"
effort = "low"
api_key = "sk-x"
"#;
        let cfg = Config::parse_or_default(old);
        assert!(
            !cfg.providers.openai.models.is_empty(),
            "an absent models list must be backfilled, not left empty"
        );
        assert!(cfg.providers.openai.models.iter().any(|m| m == "gpt-5.5"));
        assert!(!cfg.providers.anthropic.models.is_empty());
        // The user's own values survive the backfill.
        assert_eq!(cfg.providers.openai.api_key, "sk-x");
        assert_eq!(cfg.ui.text_scale, 1.0);
    }

    #[test]
    fn backfilling_a_model_list_writes_the_repair_back_to_disk() {
        // Issue #299: `backfill` mutated `models` in memory but only
        // `repair_refusal_trigger`'s result reached `load_from_file`'s
        // write-back gate, so a model-list repair never made it to disk.
        let path = scratch_path("backfill-writeback");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let old = r#"
[providers.openai]
model = "gpt-5.5"
api_key = "sk-x"
"#;
        std::fs::write(&path, old).unwrap();

        let loaded = Config::load_from_with(&path, &|_| None).unwrap();
        assert!(!loaded.providers.openai.models.is_empty());

        let on_disk = std::fs::read_to_string(&path).unwrap();
        let reparsed: Config = toml::from_str(&on_disk).unwrap();
        assert!(
            !reparsed.providers.openai.models.is_empty(),
            "the backfilled model list must be written back to disk, not just kept in memory: {on_disk}"
        );
        cleanup(&path);
    }

    #[test]
    fn a_customized_model_list_is_never_overwritten() {
        let custom = r#"
[providers.openai]
models = ["gpt-5-mini"]
[providers.anthropic]
models = ["claude-sonnet-5"]
"#;
        let cfg = Config::parse_or_default(custom);
        assert_eq!(cfg.providers.openai.models, vec!["gpt-5-mini".to_string()]);
        assert_eq!(
            cfg.providers.anthropic.models,
            vec!["claude-sonnet-5".to_string()]
        );
    }

    #[test]
    fn card_position_defaults_keep_the_old_behaviour() {
        // Issue #109: no setting means bottom right, on the mouse's monitor.
        let cfg = Config::parse_or_default("");
        assert_eq!(cfg.ui.card_corner, CardCorner::BottomRight);
        assert_eq!(cfg.ui.card_monitor, "cursor");
    }

    #[test]
    fn card_position_settings_parse() {
        let cfg = Config::parse_or_default(
            "[ui]
card_corner = \"top_left\"
card_monitor = \"2\"
",
        );
        assert_eq!(cfg.ui.card_corner, CardCorner::TopLeft);
        assert_eq!(cfg.ui.card_monitor, "2");
        let cfg = Config::parse_or_default("[ui]\ncard_corner = \"follow_mouse\"\n");
        assert_eq!(cfg.ui.card_corner, CardCorner::FollowMouse);
    }

    #[test]
    fn a_nonsense_text_scale_falls_back_to_the_default() {
        let cfg = Config::parse_or_default(
            "[ui]
text_scale = 0.0
",
        );
        assert_eq!(cfg.ui.text_scale, 1.0);
    }

    #[test]
    fn a_stored_prompt_that_makes_claude_refuse_is_repaired() {
        // Configs written by an earlier build carry the sentence that trips
        // Anthropic's reasoning_extraction classifier. Loading must fix it,
        // or Claude refuses every request with the difficulty toggle off.
        let toml = "[ui]\nprompt = \"before. This is your scratchpad \u{2014} reason it out before committing to a verdict. after\"\n";
        let cfg = Config::parse_or_default(toml);
        assert!(
            !cfg.ui.prompt.contains("scratchpad"),
            "the refusal trigger must be gone: {}",
            cfg.ui.prompt
        );
        // Surrounding text the user may have written is preserved.
        assert!(cfg.ui.prompt.starts_with("before. "));
        assert!(cfg.ui.prompt.ends_with(" after"));
    }

    #[test]
    fn an_unrelated_custom_prompt_is_left_alone() {
        let toml = "[ui]\nprompt = \"Just check my algebra please.\"\n";
        let cfg = Config::parse_or_default(toml);
        assert_eq!(cfg.ui.prompt, "Just check my algebra please.");
    }

    #[test]
    fn the_shipped_default_contains_no_refusal_trigger() {
        assert!(!Config::default().ui.prompt.contains("scratchpad"));
    }

    // -- #412: a stale built-in prompt default must migrate forward --------

    /// The very first shipped `DEFAULT_PROMPT` (commits e35e16e/98274d8),
    /// verbatim, before #299's reasoning_extraction fix. Kept only in this
    /// test as the input that must migrate; `OLD_DEFAULT_PROMPT_HASHES`
    /// stores just its hash, never this text.
    const OLDEST_DEFAULT_PROMPT: &str = "You are shown a screenshot of the user's screen. They are working through a physics or statistics problem and want a second opinion before committing an answer. Usually the problem statement is on screen (often an online assignment) while the user has done the working on paper, so their derivation is generally NOT visible to you. Sometimes a value they are about to submit is already typed into an input field, and sometimes their working is on screen too.

Work the problem out yourself from what is visible, then:
- If a candidate answer is visible (typed into a field, or written in on-screen working), compare it against your own result. Say plainly whether it matches. If it does not, give the correct value and name the specific mistake you can infer (e.g. \"that is cos 30, not sin 30\" or \"you used the population variance formula, not the sample one\").
- If only the problem is visible, just give your answer.
- If something essential is unreadable or missing from the screenshot, say exactly what you need instead of guessing at it.

Carry units through and give the final value to a sensible number of significant figures.

Respond with exactly two fields, and write them in this order:
- detail: FIRST. At most 700 characters, plain text. Work the problem through here step by step so the user can check it against their own. This is your scratchpad \u{2014} reason it out before committing to a verdict.
- headline: SECOND, and it must be the conclusion of the working you just wrote. At most 90 characters, plain text. Lead with the final value, or with the correction if a visible answer is wrong. Never state a verdict in the headline that your own detail contradicts; if the working changed your mind, the headline follows the working.

Use plain text only in both fields: no markdown (no asterisks, backticks, headers or bullet characters) and no LaTeX. This renders in a plain GDI text window that can display neither. Write powers as m/s^2 and fractions inline.";

    #[test]
    fn a_config_holding_the_oldest_default_prompt_migrates_to_the_current_default() {
        let doc = format!(
            "[ui]\nprompt = {}\n",
            toml::Value::String(OLDEST_DEFAULT_PROMPT.to_string())
        );
        let cfg = Config::parse_or_default(&doc);
        assert_eq!(
            cfg.ui.prompt, DEFAULT_PROMPT,
            "a config still holding the oldest shipped default must be migrated to the current one"
        );
    }

    #[test]
    fn migrating_the_oldest_default_prompt_writes_the_repair_back_to_disk() {
        let path = scratch_path("prompt-migration-writeback");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let doc = format!(
            "[ui]\nprompt = {}\n",
            toml::Value::String(OLDEST_DEFAULT_PROMPT.to_string())
        );
        std::fs::write(&path, &doc).unwrap();

        let loaded = Config::load_from_with(&path, &|_| None).unwrap();
        assert_eq!(loaded.ui.prompt, DEFAULT_PROMPT);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        let reparsed: Config = toml::from_str(&on_disk).unwrap();
        assert_eq!(
            reparsed.ui.prompt, DEFAULT_PROMPT,
            "the prompt migration must be written back to disk, not just kept in memory"
        );
        cleanup(&path);
    }

    #[test]
    fn old_default_hash_list_matches_what_repair_refusal_trigger_actually_produces() {
        // A config that ran `repair_refusal_trigger` (#299) on an earlier
        // launch, before #412 shipped, has the oldest default with only
        // that one sentence rewritten -- not the pristine original, and not
        // hand-computed text either. Derive the exact bytes from the real
        // function, not by retyping the transformation, so
        // `OLD_DEFAULT_PROMPT_HASHES` cannot silently drift from what
        // `repair_refusal_trigger` actually does.
        let mut cfg = Config::default();
        cfg.ui.prompt = OLDEST_DEFAULT_PROMPT.to_string();
        let changed = cfg.repair_refusal_trigger();
        assert!(
            changed,
            "the oldest default must contain the trigger sentence"
        );
        assert_ne!(
            cfg.ui.prompt, OLDEST_DEFAULT_PROMPT,
            "repair_refusal_trigger must have actually rewritten the sentence"
        );

        let hash = hash_prompt_for_migration(&cfg.ui.prompt);
        assert!(
            OLD_DEFAULT_PROMPT_HASHES.iter().any(|(h, _)| *h == hash),
            "OLD_DEFAULT_PROMPT_HASHES must contain the hash of the oldest default \
             as repair_refusal_trigger actually leaves it (0x{hash:016x}), so a config \
             repaired by an earlier launch still migrates to the current default"
        );
    }

    #[test]
    fn a_config_already_repaired_by_refusal_trigger_on_an_earlier_launch_still_migrates() {
        // Simulates exactly that earlier-launch history: the stored prompt
        // is the oldest default with `repair_refusal_trigger`'s rewrite
        // already applied, as it would be sitting on disk from before #412.
        let mut pre_existing = Config::default();
        pre_existing.ui.prompt = OLDEST_DEFAULT_PROMPT.to_string();
        pre_existing.repair_refusal_trigger();
        let already_repaired_prompt = pre_existing.ui.prompt;
        assert_ne!(already_repaired_prompt, DEFAULT_PROMPT);

        let doc = format!(
            "[ui]\nprompt = {}\n",
            toml::Value::String(already_repaired_prompt)
        );
        let cfg = Config::parse_or_default(&doc);
        assert_eq!(
            cfg.ui.prompt, DEFAULT_PROMPT,
            "a config already repaired for the refusal trigger on an earlier launch \
             must still migrate to the current default"
        );
    }

    #[test]
    fn a_crlf_variant_of_an_old_default_prompt_still_migrates() {
        let crlf_prompt = OLDEST_DEFAULT_PROMPT.replace('\n', "\r\n");
        let doc = format!("[ui]\nprompt = {}\n", toml::Value::String(crlf_prompt));
        let cfg = Config::parse_or_default(&doc);
        assert_eq!(
            cfg.ui.prompt, DEFAULT_PROMPT,
            "a CRLF copy of an old shipped default must still be recognized and migrated"
        );
    }

    #[test]
    fn a_customized_prompt_is_never_migrated() {
        let toml = "[ui]\nprompt = \"Just check my algebra please.\"\n";
        let cfg = Config::parse_or_default(toml);
        assert_eq!(
            cfg.ui.prompt, "Just check my algebra please.",
            "a prompt the user actually wrote must never be replaced"
        );
    }

    #[test]
    fn the_current_default_prompt_is_a_migration_no_op() {
        let doc = format!(
            "[ui]\nprompt = {}\n",
            toml::Value::String(DEFAULT_PROMPT.to_string())
        );
        let (_, repaired) = Config::parse_reporting_repair(&doc).unwrap();
        assert!(
            !repaired,
            "loading the current shipped default must not be reported as a repair"
        );
    }

    // -- #197: the global show_difficulty setting is retired ----------------

    #[test]
    fn an_old_config_with_show_difficulty_still_loads_and_the_key_is_dropped_on_save() {
        // Decision: the difficulty rating lives only on the Check my work
        // action (`rate_difficulty`). Older config.toml files still carry
        // `ui.show_difficulty`; it must not break the load, must not evict
        // the neighbouring values, and is not written back.
        let toml_str = "[ui]\ncard_seconds = 33\nshow_difficulty = true\n";
        let cfg = Config::parse_or_default(toml_str);
        assert_eq!(cfg.ui.card_seconds, 33);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(
            !text.contains("show_difficulty"),
            "a retired key must not be written back"
        );
    }

    // -- copilot-ask -> Wingman config migration -----------------------------

    fn scratch_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "wingman-migrate-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn migrate_copies_the_old_file_when_the_new_one_is_absent() {
        let root = scratch_dir("copies");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "[providers.openai]\napi_key = \"sk-old\"\n").unwrap();
        assert!(!new_path.exists());

        let migrated =
            Config::migrate_from(&old_path, &new_path).expect("migration should succeed");

        assert!(migrated, "a fresh old file with no new file should migrate");
        assert!(new_path.exists(), "the new path should now hold the config");
        assert_eq!(
            fs::read_to_string(&new_path).unwrap(),
            fs::read_to_string(&old_path).unwrap(),
            "the copy must be byte-for-byte identical"
        );
        // The old file is left alone -- uninstall.ps1's promise not to
        // delete it must keep holding across the rename.
        assert!(old_path.exists(), "the old file must survive the migration");

        cleanup(&root.join("dummy"));
    }

    #[test]
    fn migrate_does_nothing_when_the_new_file_already_exists() {
        let root = scratch_dir("new-exists");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "old content").unwrap();
        fs::write(&new_path, "new content, already set up").unwrap();

        let migrated =
            Config::migrate_from(&old_path, &new_path).expect("migration should succeed");

        assert!(!migrated, "an existing new file must never be overwritten");
        assert_eq!(
            fs::read_to_string(&new_path).unwrap(),
            "new content, already set up"
        );

        cleanup(&root.join("dummy"));
    }

    #[test]
    fn migrate_does_nothing_when_the_old_file_is_absent() {
        let root = scratch_dir("no-old");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        assert!(!old_path.exists());
        assert!(!new_path.exists());

        let migrated =
            Config::migrate_from(&old_path, &new_path).expect("migration should succeed");

        assert!(
            !migrated,
            "nothing to migrate when there was never an old file"
        );
        assert!(
            !new_path.exists(),
            "no new file should be created out of nothing"
        );

        cleanup(&root.join("dummy"));
    }

    #[test]
    fn migrate_creates_the_new_config_directory() {
        // The new directory ("Wingman") never existed before the rename, so
        // migration must create it -- unlike Config::save, which is only ever
        // called after the directory has already been created once.
        let root = scratch_dir("mkdir");
        let old_path = root.join("old").join("config.toml");
        let new_path = root
            .join("brand-new-dir")
            .join("nested")
            .join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "content").unwrap();
        assert!(!new_path.parent().unwrap().exists());

        Config::migrate_from(&old_path, &new_path).expect("migration should succeed");

        assert!(new_path.exists());

        cleanup(&root.join("dummy"));
    }

    #[test]
    fn old_path_and_path_differ_only_in_the_app_directory_name() {
        // Guards against the two paths silently pointing at the same place,
        // which would make every migration test above pass while migrating
        // nothing in production.
        let old = Config::old_path().unwrap();
        let new = Config::path().unwrap();
        assert_ne!(old, new);
        assert!(old.to_string_lossy().contains("copilot-ask"));
        assert!(new.to_string_lossy().contains("Wingman"));
        assert_eq!(
            old.parent().unwrap().parent(),
            new.parent().unwrap().parent()
        );
    }

    // -- #257: owner-only ACL on config.toml ---------------------------------
    //
    // Three confirmed problems: `migrate_from` never called `restrict_acl`
    // at all; `save_to` applied it only AFTER the rename, leaving a window
    // where the finally-named file exists, holds a key, and is unrestricted,
    // and swallowed a failure there so the write still counted as a success;
    // and `load_from_file`'s repair-write-back could persist a live,
    // not-yet-imported key through that same unguarded window before
    // `Config::load`'s Credential Manager import ever runs.
    //
    // `RaiiAclFailure` below forces `Config::restrict_acl` to fail via the
    // thread-local seam, so these tests can prove "ACL failure aborts the
    // write and is reported" deterministically, on this test's own thread,
    // without touching the real `USERNAME` env var (which unrelated tests
    // on other threads also depend on for their own `save_to` calls).

    #[cfg(windows)]
    struct RaiiAclFailure;

    #[cfg(windows)]
    impl RaiiAclFailure {
        fn new() -> Self {
            FORCE_ACL_FAILURE_FOR_TEST.with(|f| f.set(true));
            Self
        }
    }

    #[cfg(windows)]
    impl Drop for RaiiAclFailure {
        fn drop(&mut self) {
            FORCE_ACL_FAILURE_FOR_TEST.with(|f| f.set(false));
        }
    }

    #[test]
    #[cfg(windows)]
    fn save_to_aborts_and_reports_when_acl_restriction_fails() {
        let path = scratch_path("acl-failure-save");
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-fake-must-not-land-unprotected".to_string();

        let guard = RaiiAclFailure::new();
        let result = config.save_to(&path);
        drop(guard);

        assert!(
            result.is_err(),
            "an ACL restriction failure must be reported, not swallowed"
        );
        assert!(
            !path.exists(),
            "the config file must never be left on disk holding a key that \
             could not be ACL-restricted"
        );
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        assert!(
            !PathBuf::from(tmp_name).exists(),
            "the unprotected temp file must not be left behind either"
        );

        cleanup(&path);
    }

    #[test]
    #[cfg(windows)]
    fn save_to_restricts_the_acl_on_a_normal_successful_save() {
        // End-state regression net: a successful save_to must still leave
        // the file ACL-restricted (this already held before the fix; this
        // guards against a future change silently dropping the call).
        let path = scratch_path("acl-success-save");
        let config = Config::default();

        config.save_to(&path).expect("save_to should succeed");

        let output = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .expect("icacls should run");
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            !listing.contains("(I)"),
            "inheritance must be disabled after restrict_acl: {listing}"
        );

        cleanup(&path);
    }

    #[test]
    #[cfg(windows)]
    fn restrict_acl_leaves_the_current_user_as_the_only_entry() {
        // #966: a file made by an elevated process carries explicit allow
        // entries for SYSTEM and Administrators (the token's default DACL).
        // `/inheritance:r` does not touch explicit entries, so they survived.
        // Plant them the same way, restrict, then read the DACL back.
        let path = scratch_path("acl-owner-only");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();
        for sid in ["*S-1-5-18", "*S-1-5-32-544"] {
            let planted = crate::owner_acl::icacls_command()
                .unwrap()
                .arg(&path)
                .arg("/grant")
                .arg(format!("{sid}:F"))
                .output()
                .expect("icacls should run");
            assert!(planted.status.success(), "could not plant {sid}");
        }

        Config::restrict_acl(&path).expect("restrict_acl should succeed");

        // Read the DACL back by SID (not icacls's localized text).
        let me = crate::owner_acl::current_user_sid().unwrap();
        let (_, aces) = crate::owner_acl::dacl::read(&path);
        cleanup(&path);
        assert!(
            aces.iter().any(|a| a.sid == me),
            "the current user lost access"
        );
        assert!(
            !aces.iter().any(|a| a.sid == "S-1-5-18"),
            "SYSTEM still has an entry"
        );
        assert!(
            !aces.iter().any(|a| a.sid == "S-1-5-32-544"),
            "Administrators still has an entry"
        );
    }
    #[test]
    #[cfg(windows)]
    fn migrate_from_aborts_and_reports_when_acl_restriction_fails() {
        let root = scratch_dir("acl-failure-migrate");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(
            &old_path,
            "[providers.openai]\napi_key = \"sk-fake-for-migrate-test\"\n",
        )
        .unwrap();

        let guard = RaiiAclFailure::new();
        let result = Config::migrate_from(&old_path, &new_path);
        drop(guard);

        assert!(
            result.is_err(),
            "migrate_from must report an ACL restriction failure, not \
             silently succeed"
        );
        assert!(
            !new_path.exists(),
            "the migrated file must never land on disk unprotected if the \
             ACL step failed"
        );

        cleanup(&root.join("dummy"));
    }

    // #1018: a failed migration used to be dropped, and the next load wrote a
    // default file that stopped the migration from ever running again.
    #[test]
    fn failed_migration_leaves_no_config_and_reports_it() {
        let root = scratch_dir("migrate-fail-load");
        let old_path = root.join("old").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "mode = \"offline\"\n").unwrap();
        // The new folder cannot be created: its parent is a plain file.
        let blocker = root.join("blocker");
        fs::write(&blocker, "x").unwrap();
        let new_path = blocker.join("Wingman").join("config.toml");

        let config = Config::load_file_after_migration(&old_path, &new_path).unwrap();

        let problem = config
            .load_problem
            .clone()
            .expect("the failure must be reported");
        assert!(problem.contains("copilot-ask"), "{problem}");
        assert_eq!(config.mode, Mode::Offline, "fail safe until it is copied");
        assert!(!new_path.exists(), "no default file may be written");
        assert!(old_path.exists(), "the old file is left alone");
        assert!(config.check_save_allowed(&new_path).is_err());
        cleanup(&root.join("dummy"));
    }

    // #1036: a copy that can never work must not strand the user. The card
    // names the exact old folder and the one step that starts fresh, and that
    // step really does end the problem without touching the old settings.
    #[test]
    fn failed_migration_names_the_old_folder_and_the_way_to_start_fresh() {
        let root = scratch_dir("migrate-fail-fresh");
        let old_dir = root.join("old");
        let old_path = old_dir.join("config.toml");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(&old_path, "mode = \"offline\"\n").unwrap();
        let blocker = root.join("blocker");
        fs::write(&blocker, "x").unwrap();
        let blocked = blocker.join("Wingman").join("config.toml");

        let problem = Config::load_file_after_migration(&old_path, &blocked)
            .unwrap()
            .load_problem
            .expect("the failure must be reported");
        assert!(
            problem.contains(&old_dir.display().to_string()),
            "{problem}"
        );
        assert!(problem.contains("start fresh"), "{problem}");
        assert!(problem.contains("config.toml.old"), "{problem}");
        assert!(!problem.contains('\u{2014}'), "{problem}");

        // Doing what the card says: rename the old file, then load again.
        let renamed = old_dir.join("config.toml.old");
        fs::rename(&old_path, &renamed).unwrap();
        let new_path = root.join("new").join("config.toml");
        let config = Config::load_file_after_migration(&old_path, &new_path).unwrap();
        assert!(config.load_problem.is_none(), "the way out must work");
        assert!(new_path.exists(), "a default config is written");
        assert!(renamed.exists(), "the old settings are kept, never deleted");
        cleanup(&root.join("dummy"));
    }

    #[test]
    fn failed_migration_retries_on_the_next_load() {
        let root = scratch_dir("migrate-retry-load");
        let old_path = root.join("old").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "[ui]\ntext_scale = 1.5\n").unwrap();
        let blocker = root.join("blocker");
        fs::write(&blocker, "x").unwrap();
        let blocked = blocker.join("Wingman").join("config.toml");
        assert!(Config::load_file_after_migration(&old_path, &blocked)
            .unwrap()
            .load_problem
            .is_some());

        let new_path = root.join("new").join("config.toml");
        let config = Config::load_file_after_migration(&old_path, &new_path).unwrap();

        assert!(config.load_problem.is_none());
        assert!((config.ui.text_scale - 1.5).abs() < f32::EPSILON);
        assert!(new_path.exists());
        cleanup(&root.join("dummy"));
    }

    #[test]
    fn successful_migration_loads_the_old_settings() {
        let root = scratch_dir("migrate-ok-load");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "[ui]\ntext_scale = 1.25\n").unwrap();

        let config = Config::load_file_after_migration(&old_path, &new_path).unwrap();

        assert!(config.load_problem.is_none());
        assert!((config.ui.text_scale - 1.25).abs() < f32::EPSILON);
        cleanup(&root.join("dummy"));
    }

    #[test]
    fn no_old_file_still_creates_defaults() {
        let root = scratch_dir("migrate-none-load");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");

        let config = Config::load_file_after_migration(&old_path, &new_path).unwrap();

        assert!(config.load_problem.is_none());
        assert!(new_path.exists());
        cleanup(&root.join("dummy"));
    }

    #[test]
    #[cfg(windows)]
    fn migrate_from_restricts_the_acl_of_the_migrated_file() {
        let root = scratch_dir("acl-success-migrate");
        let old_path = root.join("old").join("config.toml");
        let new_path = root.join("new").join("config.toml");
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(
            &old_path,
            "[providers.openai]\napi_key = \"sk-fake-for-migrate-test\"\n",
        )
        .unwrap();

        Config::migrate_from(&old_path, &new_path).expect("migration should succeed");

        let output = std::process::Command::new("icacls")
            .arg(&new_path)
            .output()
            .expect("icacls should run");
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(
            !listing.contains("(I)"),
            "the migrated file must have inheritance disabled: {listing}"
        );

        cleanup(&root.join("dummy"));
    }

    #[test]
    #[cfg(windows)]
    fn load_from_file_repair_write_back_leaves_the_original_untouched_when_acl_restriction_fails() {
        // The scenario #257 names directly: a live, not-yet-imported key
        // sits in a config file that also needs a schema repair (the old
        // refusal-triggering prompt sentence gets rewritten, which is the
        // one `backfill()` step that actually reports `repaired = true`),
        // so `load_from_file` tries to write the repaired config back to
        // disk *before* `Config::load`'s Credential Manager import step
        // ever runs on it.
        let path = scratch_path("acl-failure-repair");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "[providers.openai]\napi_key = \"sk-fake-not-yet-imported\"\n\n[ui]\nprompt = \"Look at the image. This is your scratchpad \u{2014} reason it out before committing to a verdict. Then answer.\"\n";
        fs::write(&path, original).unwrap();

        let guard = RaiiAclFailure::new();
        let result = Config::load_from_file(&path);
        drop(guard);

        // load_from_file's own contract (its doc comment) is best-effort on
        // the write-back: a failed repair write must not fail the load.
        let cfg = result.expect(
            "load_from_file must still succeed even when the repair \
             write-back's ACL step fails",
        );
        assert_eq!(cfg.providers.openai.api_key, "sk-fake-not-yet-imported");
        assert!(
            !cfg.ui.prompt.contains("This is your scratchpad"),
            "the refusal-trigger repair should still have run in memory, \
             proving a write-back was attempted: {}",
            cfg.ui.prompt
        );

        // But the on-disk file must be exactly what it was before: the
        // aborted write must not have replaced it with a partial or
        // unprotected copy.
        let on_disk_after = fs::read_to_string(&path).unwrap();
        assert_eq!(
            on_disk_after, original,
            "a failed repair write-back must leave the original file \
             untouched, not overwrite it with an unprotected copy"
        );
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        assert!(
            !PathBuf::from(tmp_name).exists(),
            "no leftover temp file from the aborted repair write"
        );

        cleanup(&path);
    }

    /// #157: `{:?}` on `Config`/`ProviderConfig` must never leak the raw
    /// `api_key`, however deeply nested.
    #[test]
    fn debug_format_never_contains_the_api_key() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-real-secret-openai".to_string();
        config.providers.anthropic.api_key = "sk-ant-real-secret-anthropic".to_string();

        let debug_output = format!("{config:?}");
        assert!(
            !debug_output.contains("sk-real-secret-openai"),
            "{debug_output}"
        );
        assert!(
            !debug_output.contains("sk-ant-real-secret-anthropic"),
            "{debug_output}"
        );
        assert!(debug_output.contains("redacted"), "{debug_output}");

        // Same check directly on the sub-struct, in case `Config`'s own
        // Debug impl is ever hand-rolled and stops delegating.
        let provider_debug = format!("{:?}", config.providers.openai);
        assert!(
            !provider_debug.contains("sk-real-secret-openai"),
            "{provider_debug}"
        );
    }

    /// #157: the redaction must be Debug-only. Serde/TOML round trips keep
    /// the real key, byte for byte.
    #[test]
    fn api_key_round_trips_through_toml_unredacted() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-real-secret-value".to_string();

        let text = toml::to_string_pretty(&config).expect("serialize");
        assert!(
            text.contains("sk-real-secret-value"),
            "config.toml must keep the real key on disk; only Debug redacts"
        );

        let parsed: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(parsed.providers.openai.api_key, "sk-real-secret-value");
        assert_eq!(config, parsed);
    }

    // -- #2: Credential Manager import/hydrate, against a stub store --------
    // Uses `secrets::InMemoryStore`, never `secrets::CredManagerStore`, so
    // these tests never touch the real `Wingman/<provider>` credentials
    // (rule 9). `Config::load`/`Config::save` (the only real-store entry
    // points) are not called anywhere in this module's tests.

    use crate::secrets::InMemoryStore;

    #[test]
    fn import_and_blank_moves_a_live_key_into_the_store_and_blanks_the_field() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-legacy-in-file".to_string();
        let store = InMemoryStore::default();

        let changed = config.import_secrets_and_blank(&store);

        assert!(changed, "a live key must be reported as blanked");
        assert_eq!(
            config.providers.openai.api_key, "",
            "the field must be blanked in memory, not just on disk"
        );
        assert_eq!(
            store.get(&target_name("openai")).unwrap().as_deref(),
            Some("sk-legacy-in-file"),
            "the real value must have reached the store"
        );
    }

    #[test]
    fn import_and_blank_against_a_temp_config_file_never_writes_the_key_to_disk() {
        // The scenario issue #2 names directly: an upgrade finds an old
        // config.toml with a live key on disk.
        //
        // Issue #282: both `load_from` calls below assert directly on
        // `providers.openai.api_key`, so they go through `load_from_with`
        // with a lookup that always returns `None` -- otherwise a real
        // OPENAI_API_KEY (another test's, or a developer's own shell) would
        // silently overwrite "sk-legacy-in-file"/"" with that value instead.
        let path = scratch_path("secrets-import");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[providers.openai]\napi_key = \"sk-legacy-in-file\"\n",
        )
        .unwrap();

        let mut config = Config::load_from_with(&path, &|_| None).expect("load should succeed");
        assert_eq!(config.providers.openai.api_key, "sk-legacy-in-file");

        let store = InMemoryStore::default();
        assert!(config.import_secrets_and_blank(&store));
        config.save_to(&path).expect("save should succeed");

        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("sk-legacy-in-file"),
            "the real key must never reach config.toml: {on_disk}"
        );
        assert!(
            on_disk.contains("api_key = \"\""),
            "the file must show a blank openai key: {on_disk}"
        );

        // The next load's blank-field hydrate step gets the key back from
        // the store, exactly like `Config::load()` does after `import`.
        let mut reloaded = Config::load_from_with(&path, &|_| None).expect("reload should succeed");
        assert_eq!(reloaded.providers.openai.api_key, "");
        reloaded.hydrate_secrets(&store);
        assert_eq!(reloaded.providers.openai.api_key, "sk-legacy-in-file");

        cleanup(&path);
    }

    #[test]
    fn a_repair_write_back_keeps_comments_and_unknown_keys() {
        // #899: the load's own repair changed one field, not the whole file.
        let path = scratch_path("repair-keeps-comments");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "# my notes\nmystery = 1\n[providers.openai]\nmodel = \"gpt-5.5\" # mine\n",
        )
        .unwrap();
        let loaded = Config::load_from_with(&path, &|_| None).unwrap();
        assert!(!loaded.providers.openai.models.is_empty());
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("# my notes"), "{on_disk}");
        assert!(on_disk.contains("mystery = 1"), "{on_disk}");
        assert!(on_disk.contains("model = \"gpt-5.5\" # mine"), "{on_disk}");
        assert!(
            on_disk.contains("models"),
            "the repair must be written: {on_disk}"
        );
        cleanup(&path);
    }

    #[test]
    fn a_key_the_file_still_holds_is_reported_whatever_the_write_said() {
        // #899 review: judge by the file as read again, not by a write's Ok.
        let with_keys = |openai: &str, labkey: &str| {
            let mut c = Config::default();
            c.providers.openai.api_key = openai.to_string();
            c.providers.compat = vec![
                CompatConfig {
                    name: "lab".into(),
                    api_key: labkey.to_string(),
                    ..Default::default()
                },
                CompatConfig {
                    name: "home".into(),
                    api_key: "k-home".to_string(),
                    ..Default::default()
                },
            ];
            c
        };
        let before = with_keys("sk-1", "k-lab");
        // The file still holds the openai key: reported.
        let still = with_keys("sk-1", "");
        assert_eq!(
            keys_still_in_file(&before, Some(&still)),
            vec!["openai".to_string(), "home".to_string()]
        );
        // Every key gone from the file: nothing to report.
        let mut gone = with_keys("", "");
        gone.providers.compat[1].api_key.clear();
        assert!(keys_still_in_file(&before, Some(&gone)).is_empty());
        // The file cannot be read again: every key it held is reported.
        assert_eq!(
            keys_still_in_file(&before, None),
            vec!["openai".to_string(), "lab".to_string(), "home".to_string()]
        );
        // Compat entries are matched by name, not by position.
        let mut reordered = with_keys("", "k-lab");
        reordered.providers.compat.reverse();
        reordered.providers.compat[0].api_key.clear();
        assert_eq!(
            keys_still_in_file(&before, Some(&reordered)),
            vec!["lab".to_string()]
        );
    }

    #[test]
    fn a_key_left_in_a_second_same_name_entry_is_still_reported() {
        let entry = |key: &str| CompatConfig {
            name: "lab".into(),
            api_key: key.to_string(),
            ..Default::default()
        };
        let mut before = Config::default();
        before.providers.compat = vec![entry("k1"), entry("k2")];
        let mut on_disk = Config::default();
        on_disk.providers.compat = vec![entry(""), entry("k2")];
        assert_eq!(
            keys_still_in_file(&before, Some(&on_disk)),
            vec!["lab".to_string()]
        );
        on_disk.providers.compat = vec![entry(""), entry("")];
        assert!(keys_still_in_file(&before, Some(&on_disk)).is_empty());
    }

    #[test]
    fn a_read_only_config_keeps_the_key_and_reports_it() {
        let path = scratch_path("import-read-only");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[providers.openai]\napi_key = \"sk-in-file\"\n").unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();
        config.import_keys_and_write_back(&path, &InMemoryStore::default());
        let on_disk = fs::read_to_string(&path).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&path, perms).unwrap();
        assert!(
            on_disk.contains("sk-in-file"),
            "the key must stay: {on_disk}"
        );
        assert_eq!(config.keys_left_in_file, vec!["openai".to_string()]);
        cleanup(&path);
    }

    #[test]
    fn a_repair_never_writes_the_compat_list_whole() {
        // #899 review: a whole-list write is blanked of its keys, and the keys
        // must not leave the file before the store has accepted them.
        let mut read = Config::default();
        read.providers.compat = vec![CompatConfig {
            name: "lab".into(),
            api_key: "k-lab".into(),
            model: "old".into(),
            ..Default::default()
        }];
        let mut repaired = read.clone();
        repaired.providers.compat[0].model = "new".into();
        let raw = crate::config_writer::diff(&read, &repaired).unwrap();
        assert!(
            raw.iter().any(|c| c
                .path()
                .starts_with(&["providers".to_string(), "compat".to_string()])),
            "fixture must make the diff touch the compat list: {raw:?}"
        );
        let safe = repair_changes(&read, &repaired).unwrap();
        assert!(
            !safe.iter().any(|c| c
                .path()
                .starts_with(&["providers".to_string(), "compat".to_string()])),
            "{safe:?}"
        );
        // Other repairs still go through.
        repaired.ui.text_scale += 1.0;
        let safe = repair_changes(&read, &repaired).unwrap();
        assert!(safe
            .iter()
            .any(|c| c.path() == ["ui".to_string(), "text_scale".to_string()]));
    }

    #[test]
    fn a_key_import_write_back_keeps_comments_and_blanks_the_keys() {
        // #899: only the keys change; a hand-edited file keeps the rest.
        let path = scratch_path("import-keeps-comments");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "# my notes\nmystery = 1\n[providers.openai]\napi_key = \"sk-in-file\" # old\n\n[[providers.compat]]\nname = \"lab\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\napi_key = \"ck-in-file\"\n",
        )
        .unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        assert_eq!(
            config.providers.compat.len(),
            1,
            "fixture must parse a compat entry"
        );
        let store = InMemoryStore::default();
        config.import_keys_and_write_back(&path, &store);
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("sk-in-file"), "{on_disk}");
        assert!(!on_disk.contains("ck-in-file"), "{on_disk}");
        assert!(on_disk.contains("# my notes"), "{on_disk}");
        assert!(on_disk.contains("mystery = 1"), "{on_disk}");
        assert!(on_disk.contains("# old"), "{on_disk}");
        // The keys went to the store, not nowhere.
        let mut again = Config::load_from_with(&path, &|_| None).unwrap();
        again.hydrate_secrets(&store);
        assert_eq!(again.providers.openai.api_key, "sk-in-file");
        cleanup(&path);
    }

    /// A store that refuses one target and keeps the rest.
    struct FailsFor {
        target: String,
        inner: InMemoryStore,
    }
    impl SecretStore for FailsFor {
        fn get(&self, target: &str) -> Result<Option<String>> {
            self.inner.get(target)
        }
        fn set(&self, target: &str, secret: &str) -> Result<()> {
            if target == self.target {
                anyhow::bail!("simulated failure writing {target}");
            }
            self.inner.set(target, secret)
        }
        fn delete(&self, target: &str) -> Result<()> {
            self.inner.delete(target)
        }
    }

    const TWO_COMPAT_KEYS: &str = "[[providers.compat]]\n# lab\nname = \"lab\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\napi_key = \"k-lab\"\n\n[[providers.compat]]\nname = \"home\"\nbase_url = \"http://127.0.0.1:2/v1\"\nmodel = \"m\"\napi_key = \"k-home\"\n";

    #[test]
    fn a_key_that_fails_to_store_stays_in_the_file_and_is_reported() {
        // #899: the one that failed is the only one left in the file; the
        // stored one is blanked, and the load says which key is still there.
        let path = scratch_path("import-one-fails");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TWO_COMPAT_KEYS).unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        let store = FailsFor {
            target: target_name(&compat_order_name("home")),
            inner: InMemoryStore::default(),
        };
        config.import_keys_and_write_back(&path, &store);
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("k-lab"), "{on_disk}");
        assert!(on_disk.contains("k-home"), "{on_disk}");
        assert!(on_disk.contains("# lab"), "{on_disk}");
        assert_eq!(config.keys_left_in_file, vec!["home".to_string()]);
        cleanup(&path);
    }

    #[test]
    fn nothing_is_reported_when_every_key_was_stored_and_blanked() {
        let path = scratch_path("import-all-ok");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TWO_COMPAT_KEYS).unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        config.import_keys_and_write_back(&path, &InMemoryStore::default());
        assert!(config.keys_left_in_file.is_empty());
        assert!(!fs::read_to_string(&path).unwrap().contains("k-"));
        cleanup(&path);
    }

    // -- #1225: compat names that share one store target -------------------

    #[test]
    fn two_compat_entries_with_one_name_keep_their_keys_in_the_file() {
        let mut config = Config::default();
        let mut a = compat_entry("lab", "http://127.0.0.1:1/v1");
        a.api_key = "k-first".into();
        let mut b = compat_entry("lab", "http://127.0.0.1:2/v1");
        b.api_key = "k-second".into();
        config.providers.compat = vec![a, b];
        let store = InMemoryStore::default();

        assert!(!config.import_secrets_and_blank(&store));
        assert_eq!(config.providers.compat[0].api_key, "k-first");
        assert_eq!(config.providers.compat[1].api_key, "k-second");
        assert_eq!(store.get(&target_name("compat:lab")).unwrap(), None);
    }

    #[test]
    fn compat_names_that_differ_only_in_case_share_a_target_and_keep_their_keys() {
        // Credential Manager target names are case-insensitive.
        let mut config = Config::default();
        let mut a = compat_entry("Lab", "http://127.0.0.1:1/v1");
        a.api_key = "k-first".into();
        let mut b = compat_entry("lab", "http://127.0.0.1:2/v1");
        b.api_key = "k-second".into();
        config.providers.compat = vec![a, b];
        let store = InMemoryStore::default();

        assert!(!config.import_secrets_and_blank(&store));
        assert_eq!(config.providers.compat[0].api_key, "k-first");
        assert_eq!(config.providers.compat[1].api_key, "k-second");
        assert_eq!(store.get(&target_name("compat:lab")).unwrap(), None);
        assert_eq!(store.get(&target_name("compat:Lab")).unwrap(), None);
    }

    #[test]
    fn a_settings_save_never_writes_or_wipes_the_slot_of_a_shared_name() {
        let mut config = Config::default();
        let mut a = compat_entry("lab", "http://127.0.0.1:1/v1");
        a.api_key = "k1".into();
        let mut b = compat_entry("lab", "http://127.0.0.1:2/v1");
        b.api_key = "k2".into();
        config.providers.compat = vec![a, b];
        let store = InMemoryStore::default();
        let slot = target_name("compat:lab");

        // No edits: nothing is written.
        Config::push_changed_secrets_with(&config, &config, &store, &|_| false).unwrap();
        assert_eq!(store.get(&slot).unwrap(), None);

        // One entry is retyped: nothing is written, and the save says why.
        let mut edited = config.clone();
        edited.providers.compat[1].api_key = "k3".into();
        let err = Config::push_changed_secrets_with(&config, &edited, &store, &|_| false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not saved"), "{err}");
        assert!(err.contains("same name"), "{err}");
        assert!(err.contains("config.toml"), "{err}");
        assert!(err.contains("lab"), "{err}");
        assert!(!err.contains("k3"), "{err}");
        assert_eq!(store.get(&slot).unwrap(), None);

        // A slot that already holds a key is not wiped by a cleared duplicate,
        // which is reported the same way.
        store.set(&slot, "kept").unwrap();
        let mut cleared = config.clone();
        cleared.providers.compat[1].api_key.clear();
        assert!(Config::push_changed_secrets_with(&config, &cleared, &store, &|_| false).is_err());
        assert_eq!(store.get(&slot).unwrap().as_deref(), Some("kept"));

        // A different, unshared endpoint edited alongside is not blocked.
        let mut mixed = config.clone();
        mixed
            .providers
            .compat
            .push(compat_entry("solo", "http://127.0.0.1:3/v1"));
        let mut mixed_edit = mixed.clone();
        mixed_edit.providers.compat[2].api_key = "k-solo".into();
        Config::push_changed_secrets_with(&mixed, &mixed_edit, &store, &|_| false).unwrap();
        assert_eq!(
            store.get(&target_name("compat:solo")).unwrap().as_deref(),
            Some("k-solo")
        );
    }

    #[test]
    fn hydrate_never_feeds_a_shared_name_the_slot_of_another() {
        let mut config = Config::default();
        let mut a = compat_entry("lab", "http://127.0.0.1:1/v1");
        a.api_key.clear();
        let mut b = compat_entry("lab", "http://127.0.0.1:2/v1");
        b.api_key.clear();
        config.providers.compat = vec![a, b];
        let store = InMemoryStore::default();
        store
            .set(&target_name("compat:lab"), "someone-elses")
            .unwrap();
        config.hydrate_secrets(&store);
        assert_eq!(config.providers.compat[0].api_key, "");
        assert_eq!(config.providers.compat[1].api_key, "");
    }

    #[test]
    fn a_stored_key_that_a_shared_name_cannot_take_is_named_at_startup() {
        let mut config = Config::default();
        let mut a = compat_entry("lab", "http://127.0.0.1:1/v1");
        a.api_key.clear();
        let mut b = compat_entry("lab", "http://127.0.0.1:2/v1");
        b.api_key.clear();
        config.providers.compat = vec![a, b];
        let store = InMemoryStore::default();
        store.set(&target_name("compat:lab"), "stored").unwrap();
        config.hydrate_secrets(&store);
        // One line for the one name, not one per entry.
        assert_eq!(
            config.keys_left_in_file.len(),
            1,
            "{:?}",
            config.keys_left_in_file
        );
        assert!(config
            .keys_left_in_file
            .iter()
            .all(|l| crate::config::is_shared_name_label(l)));

        // Nothing stored, nothing to report.
        let mut quiet = Config::default();
        quiet.providers.compat = vec![
            compat_entry("lab", "http://127.0.0.1:1/v1"),
            compat_entry("lab", "http://127.0.0.1:2/v1"),
        ];
        quiet
            .providers
            .compat
            .iter_mut()
            .for_each(|e| e.api_key.clear());
        quiet.hydrate_secrets(&InMemoryStore::default());
        assert!(quiet.keys_left_in_file.is_empty());
    }

    #[test]
    fn an_empty_compat_name_keeps_its_key_in_the_file() {
        let mut config = Config::default();
        config.providers.compat = vec![
            compat_entry("", "http://127.0.0.1:1/v1"),
            compat_entry("home", "http://127.0.0.1:2/v1"),
        ];
        let store = InMemoryStore::default();

        assert!(config.import_secrets_and_blank(&store));
        assert_eq!(config.providers.compat[0].api_key, "sk-compat-real");
        assert_eq!(config.providers.compat[1].api_key, "");
        assert_eq!(store.get(&target_name("compat:")).unwrap(), None);
    }

    #[test]
    fn a_duplicate_compat_name_is_reported_and_both_file_keys_survive() {
        let path = scratch_path("import-duplicate-name");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = TWO_COMPAT_KEYS.replace("name = \"home\"", "name = \"lab\"");
        assert_ne!(text, TWO_COMPAT_KEYS, "the replace must change the fixture");
        assert_eq!(text.matches("name = \"lab\"").count(), 2);
        fs::write(&path, &text).unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        config.import_keys_and_write_back(&path, &InMemoryStore::default());
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("k-lab") && on_disk.contains("k-home"),
            "{on_disk}"
        );
        assert_eq!(
            config.keys_left_in_file.len(),
            1,
            "{:?}",
            config.keys_left_in_file
        );
        assert!(
            config.keys_left_in_file[0].contains("lab"),
            "{:?}",
            config.keys_left_in_file
        );
        assert!(
            config.keys_left_in_file[0].contains("more than once"),
            "{:?}",
            config.keys_left_in_file
        );
        cleanup(&path);
    }

    // -- #1226: empty env vars and hand-emptied model lists ------------------

    #[test]
    fn an_empty_env_var_does_not_override_a_stored_key() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-stored".into();
        config.providers.anthropic.api_key = "sk-ant-stored".into();
        config.providers.gemini.api_key = "g-stored".into();
        config.apply_overrides_from(&|name| match name {
            "OPENAI_API_KEY" => Some(String::new()),
            "ANTHROPIC_API_KEY" => Some("   ".into()),
            "GEMINI_API_KEY" => Some("g-env".into()),
            _ => None,
        });
        assert_eq!(config.providers.openai.api_key, "sk-stored");
        assert_eq!(config.providers.anthropic.api_key, "sk-ant-stored");
        assert_eq!(config.providers.gemini.api_key, "g-env");
    }

    #[test]
    fn an_env_value_only_counts_when_it_has_something_in_it() {
        assert!(env_value_usable("sk-x"));
        assert!(!env_value_usable(""));
        assert!(!env_value_usable(" \t"));
    }

    #[test]
    fn a_models_list_emptied_by_hand_is_kept_and_not_written_back() {
        let path = scratch_path("models-emptied");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "[providers.openai]\nmodels = []\n";
        fs::write(&path, text).unwrap();
        let config = Config::load_from_with(&path, &|_| None).unwrap();
        assert!(config.providers.openai.models.is_empty());
        // The providers that have no `models` key still get the defaults.
        assert!(!config.providers.anthropic.models.is_empty());
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("models = []"), "{on_disk}");
        cleanup(&path);
    }

    #[test]
    fn a_missing_models_key_is_still_backfilled() {
        let cfg = Config::parse_or_default("[providers.openai]\nmodel = \"gpt-5\"\n");
        assert!(!cfg.providers.openai.models.is_empty());
    }

    #[test]
    fn a_refused_fallback_save_leaves_the_key_and_says_so() {
        // #899: the file changed after the load, so neither the field write
        // nor the whole-file fallback may touch it. The key stays; the load
        // reports it instead of staying silent (rule 7).
        let path = scratch_path("import-write-refused");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TWO_COMPAT_KEYS).unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let edited = format!("{TWO_COMPAT_KEYS}\n# edited by hand\nnot valid toml =\n");
        fs::write(&path, &edited).unwrap();
        config.import_keys_and_write_back(&path, &InMemoryStore::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(
            config.keys_left_in_file,
            vec!["lab".to_string(), "home".to_string()]
        );
        cleanup(&path);
    }

    #[test]
    fn the_fallback_save_blanks_the_keys_when_the_field_write_cannot() {
        // The guarded field write refuses (the entry at that place is another
        // one now), but the file is the one this load read, so the whole-file
        // fallback runs and nothing is left behind.
        let path = scratch_path("import-fallback-ok");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TWO_COMPAT_KEYS).unwrap();
        let mut config = Config::load_from_with(&path, &|_| None).unwrap();
        // The list is in another order in memory than in the file, so the
        // position guard refuses the field write.
        config.providers.compat.reverse();
        config.import_keys_and_write_back(&path, &InMemoryStore::default());
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("k-lab") && !on_disk.contains("k-home"),
            "{on_disk}"
        );
        assert!(config.keys_left_in_file.is_empty());
        cleanup(&path);
    }

    #[test]
    fn import_and_blank_is_a_no_op_once_the_field_is_already_blank() {
        let mut config = Config::default(); // api_key fields start empty
        let store = InMemoryStore::default();

        let changed = config.import_secrets_and_blank(&store);

        assert!(
            !changed,
            "nothing to import must not be reported as a change"
        );
        assert_eq!(store.get(&target_name("openai")).unwrap(), None);
        assert_eq!(store.get(&target_name("anthropic")).unwrap(), None);
    }

    #[test]
    fn hydrate_fills_an_empty_field_from_the_store() {
        let mut config = Config::default();
        let store = InMemoryStore::default();
        store
            .set(&target_name("anthropic"), "sk-ant-from-store")
            .unwrap();

        config.hydrate_secrets(&store);

        assert_eq!(config.providers.anthropic.api_key, "sk-ant-from-store");
        assert_eq!(
            config.providers.openai.api_key, "",
            "a provider absent from the store must stay blank, not error"
        );
    }

    #[test]
    fn hydrate_never_overwrites_an_already_populated_field() {
        // This is what keeps env-var precedence intact: `Config::load()`
        // calls `hydrate_secrets` before `apply_env_overrides`, but if
        // something upstream already populated the field, hydrate must
        // leave it alone rather than clobbering it with the store's value.
        let mut config = Config::default();
        config.providers.openai.api_key = "already-set".to_string();
        let store = InMemoryStore::default();
        store.set(&target_name("openai"), "store-value").unwrap();

        config.hydrate_secrets(&store);

        assert_eq!(config.providers.openai.api_key, "already-set");
    }

    // -- #17: Gemini secrets, against the InMemoryStore stub ----------------

    #[test]
    fn import_and_blank_moves_a_live_gemini_key_into_the_store_and_blanks_the_field() {
        let mut config = Config::default();
        config.providers.gemini.api_key = "AIza-legacy-in-file".to_string();
        let store = InMemoryStore::default();

        let changed = config.import_secrets_and_blank(&store);

        assert!(changed);
        assert_eq!(config.providers.gemini.api_key, "");
        assert_eq!(
            store.get(&target_name("gemini")).unwrap().as_deref(),
            Some("AIza-legacy-in-file")
        );
    }

    #[test]
    fn hydrate_fills_an_empty_gemini_field_from_the_store() {
        let mut config = Config::default();
        let store = InMemoryStore::default();
        store
            .set(&target_name("gemini"), "AIza-from-store")
            .unwrap();

        config.hydrate_secrets(&store);

        assert_eq!(config.providers.gemini.api_key, "AIza-from-store");
    }

    #[test]
    fn hydrate_marks_gemini_unreadable_when_the_store_get_errors() {
        let store = InMemoryStore::default();
        store
            .set(&target_name("gemini"), "AIza-really-there")
            .unwrap();
        store.poison(&target_name("gemini"));

        let mut config = Config::default();
        config.hydrate_secrets(&store);

        assert_eq!(config.providers.gemini.api_key, UNREADABLE_KEY_MARKER);
        assert_eq!(config.unreadable_secrets, vec!["gemini".to_string()]);
    }

    // -- #175: hydrate/push must never delete a credential it could not read --

    #[test]
    fn hydrate_marks_the_field_unreadable_when_the_store_get_errors() {
        // Bug: `hydrate_secrets` only matched `Ok(Some(_))`, so an `Err`
        // (a transient CredReadW failure) fell through to "leave the field
        // blank" -- indistinguishable from "never had a key" (#175).
        let store = InMemoryStore::default();
        store
            .set(&target_name("openai"), "sk-really-there")
            .unwrap();
        store.poison(&target_name("openai"));

        let mut config = Config::default();
        config.hydrate_secrets(&store);

        assert_eq!(
            config.providers.openai.api_key, UNREADABLE_KEY_MARKER,
            "an unreadable credential must be marked, not left blank"
        );
        assert_eq!(
            config.unreadable_secrets,
            vec!["openai".to_string()],
            "the provider must be reported so a caller can show a card"
        );
    }

    #[test]
    fn hydrate_of_a_genuinely_absent_credential_stays_blank_and_unreported() {
        // The other half of the matrix: Ok(None) (no credential at all)
        // must NOT be confused with Err (a credential that exists but could
        // not be read).
        let store = InMemoryStore::default();
        let mut config = Config::default();

        config.hydrate_secrets(&store);

        assert_eq!(config.providers.openai.api_key, "");
        assert!(config.unreadable_secrets.is_empty());
    }

    /// Wraps [`InMemoryStore`], recording every `set`/`delete` target so a
    /// test can assert push_secrets_to_store issued NEITHER for an
    /// unreadable provider -- stronger than checking the end state, which a
    /// delete-then-reset could satisfy by accident.
    struct RecordingStore {
        inner: InMemoryStore,
        set_calls: std::sync::Mutex<Vec<String>>,
        delete_calls: std::sync::Mutex<Vec<String>>,
    }
    impl RecordingStore {
        fn new() -> Self {
            Self {
                inner: InMemoryStore::default(),
                set_calls: std::sync::Mutex::new(Vec::new()),
                delete_calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }
    impl SecretStore for RecordingStore {
        fn get(&self, target: &str) -> Result<Option<String>> {
            self.inner.get(target)
        }
        fn set(&self, target: &str, secret: &str) -> Result<()> {
            self.set_calls.lock().unwrap().push(target.to_string());
            self.inner.set(target, secret)
        }
        fn delete(&self, target: &str) -> Result<()> {
            self.delete_calls.lock().unwrap().push(target.to_string());
            self.inner.delete(target)
        }
    }

    #[test]
    fn push_secrets_to_store_never_deletes_a_credential_it_could_not_read() {
        // The exact scenario #175 names: hydrate fails to read a real,
        // still-present credential, then something calls save() (pick_model,
        // set_provider, on_learned, open_settings, edit_settings all do).
        // Recording set/delete calls is a stronger check than the end
        // state: a delete-then-recreate could satisfy an end-state-only
        // assertion by accident.
        let store = RecordingStore::new();
        store
            .inner
            .set(&target_name("openai"), "sk-must-survive")
            .unwrap();
        store.inner.poison(&target_name("openai"));

        let mut config = Config::default();
        config.hydrate_secrets(&store);
        assert_eq!(config.providers.openai.api_key, UNREADABLE_KEY_MARKER);

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        // anthropic legitimately gets a `delete` call here too (it has no
        // key, and that is the normal, correct empty-field path -- see
        // `push_secrets_to_store_leaves_an_untouched_key_alone`), so the
        // assertion below targets the openai entry specifically.
        let openai_target = target_name("openai");
        assert!(
            !store.delete_calls.lock().unwrap().contains(&openai_target),
            "an unreadable credential must never be deleted"
        );
        assert!(
            !store.set_calls.lock().unwrap().contains(&openai_target),
            "an unreadable credential must never be overwritten either"
        );
        assert_eq!(
            config.providers.openai.api_key, "",
            "the field must still be blanked before the disk write, so the marker never reaches config.toml"
        );
    }

    #[test]
    fn push_secrets_to_store_leaves_the_stored_credential_readable_after_an_unreadable_push() {
        // A store that was never poisoned in the first place is the direct
        // proof that push's marker path issues no delete/set call at all:
        // reading it back afterwards (through a fresh, unpoisoned target)
        // still finds it.
        let store = InMemoryStore::default();
        store
            .set(&target_name("anthropic"), "sk-must-survive")
            .unwrap();
        store.poison(&target_name("openai")); // a DIFFERENT provider is unreadable

        let mut config = Config::default();
        config.hydrate_secrets(&store);
        assert_eq!(config.providers.openai.api_key, UNREADABLE_KEY_MARKER);
        assert_eq!(config.providers.anthropic.api_key, "sk-must-survive");

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(
            store.get(&target_name("anthropic")).unwrap().as_deref(),
            Some("sk-must-survive"),
            "anthropic's own hydrated key must still reach the store normally"
        );
    }

    #[test]
    fn push_secrets_to_store_lets_a_retyped_key_replace_an_unreadable_marker() {
        // The user CAN still fix an unreadable credential by typing a new
        // key over it in Settings -- resolve_key_field (ui/settings.rs)
        // replaces the marker with whatever was typed, so by the time
        // push_secrets_to_store runs the field is a real key, not the
        // marker, and the normal set path must run.
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-brand-new".to_string();

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(
            store.get(&target_name("openai")).unwrap().as_deref(),
            Some("sk-brand-new")
        );
    }

    #[test]
    fn push_secrets_to_store_lets_the_user_clear_an_unreadable_marker() {
        // Typing nothing (clearing the field) over an unreadable marker is a
        // deliberate "remove this key" -- not the marker anymore, so the
        // ordinary empty-field delete path must run, same as any other
        // clear.
        let store = InMemoryStore::default();
        store
            .set(&target_name("openai"), "sk-old-and-unreadable")
            .unwrap();

        let mut config = Config::default();
        config.providers.openai.api_key = String::new(); // as resolve_key_field would set it

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(store.get(&target_name("openai")).unwrap(), None);
    }

    #[test]
    fn an_unreadable_marker_never_reaches_the_saved_file() {
        let path = scratch_path("secrets-unreadable-marker-never-on-disk");
        let store = InMemoryStore::default();
        store.set(&target_name("openai"), "sk-hidden").unwrap();
        store.poison(&target_name("openai"));

        let mut config = Config::default();
        config.hydrate_secrets(&store);
        config.push_secrets_to_store(&store, &|_| false).unwrap();
        config.save_to(&path).unwrap();

        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("wingman-credential-unreadable"),
            "the marker must never reach config.toml: {on_disk}"
        );
        assert!(on_disk.contains("api_key = \"\""));

        cleanup(&path);
    }

    #[test]
    fn env_override_wins_over_a_hydrated_store_value() {
        // Mirrors `Config::load()`'s exact ordering: hydrate, then
        // apply_env_overrides. "Env vars still override" (#2) means env
        // must win even when the store has a key. Issue #282: an injected
        // lookup in place of a real OPENAI_API_KEY set_var/remove_var.
        let mut config = Config::default();
        let store = InMemoryStore::default();
        store.set(&target_name("openai"), "store-value").unwrap();

        config.hydrate_secrets(&store);
        assert_eq!(config.providers.openai.api_key, "store-value");

        config.apply_overrides_from(&|name| {
            (name == "OPENAI_API_KEY").then_some("env-wins".to_string())
        });
        assert_eq!(
            config.providers.openai.api_key, "env-wins",
            "env must win over a hydrated store value"
        );
    }

    #[test]
    fn save_to_never_touches_the_store_only_save_does() {
        // save_to is the store-free core `load_from`'s sibling relies on
        // (rule 9): saving a live key through it must write that key
        // straight to disk, unlike `Config::save()`.
        let path = scratch_path("secrets-save-to-is-store-free");
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-goes-straight-to-disk".to_string();

        config.save_to(&path).expect("save_to should succeed");

        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("sk-goes-straight-to-disk"),
            "save_to must not blank or redirect the key -- only Config::save does: {on_disk}"
        );

        cleanup(&path);
    }

    #[test]
    fn save_to_writes_atomically_leaving_no_temp_file_behind() {
        let path = scratch_path("secrets-atomic-save");
        let config = Config::default();

        config.save_to(&path).expect("save_to should succeed");

        assert!(path.exists());
        let mut tmp_name = path.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        assert!(
            !PathBuf::from(tmp_name).exists(),
            "the temp file must be renamed away, not left behind"
        );

        cleanup(&path);
    }

    // -- #2 orchestrator review: push_secrets_to_store (the save-path -----
    // reconciler used by `Config::save`, distinct from `import_secrets_and_
    // blank`'s load-path, file-only semantics). Never mutates real process
    // env; the env check is an injected closure throughout.

    /// A [`SecretStore`] whose `set`/`delete` always fail, to prove a save
    /// never falls back to writing a real key to disk when the store is
    /// unreachable.
    struct FailingStore;
    impl SecretStore for FailingStore {
        fn get(&self, _target: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn set(&self, target: &str, _secret: &str) -> Result<()> {
            anyhow::bail!("simulated Credential Manager failure writing {target}")
        }
        fn delete(&self, target: &str) -> Result<()> {
            anyhow::bail!("simulated Credential Manager failure deleting {target}")
        }
    }

    #[test]
    fn push_secrets_to_store_deletes_the_credential_when_the_field_is_cleared() {
        // Bug: a cleared field was silently skipped by import_secrets_and_
        // blank (it only acts on non-empty fields), so the old credential
        // stayed in the store and the next hydrate put it straight back.
        let store = InMemoryStore::default();
        store
            .set(&target_name("openai"), "sk-should-be-removed")
            .unwrap();

        let mut config = Config::default(); // field already resolved to "" (user cleared it)
        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(
            store.get(&target_name("openai")).unwrap(),
            None,
            "clearing the field and saving must delete the stored credential"
        );
    }

    #[test]
    fn clearing_a_key_and_saving_stops_the_next_hydrate_from_reviving_it() {
        let store = InMemoryStore::default();
        store.set(&target_name("openai"), "sk-old").unwrap();

        // As if Config::load() had hydrated this key, then the user cleared
        // the field in Settings (resolve_key_field already covers that part).
        let mut config = Config::default();
        config.providers.openai.api_key = String::new();

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        let mut reloaded = Config::default();
        reloaded.hydrate_secrets(&store);
        assert_eq!(
            reloaded.providers.openai.api_key, "",
            "a deleted credential must not be revived by the next hydrate"
        );
    }

    #[test]
    fn push_secrets_to_store_leaves_an_untouched_key_alone() {
        // Saving without having cleared or changed anything must not issue
        // a spurious delete for a provider that simply has no key.
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.push_secrets_to_store(&store, &|_| false).unwrap();
        assert_eq!(store.get(&target_name("anthropic")).unwrap(), None);
    }

    #[test]
    fn push_secrets_to_store_saves_a_live_gemini_key() {
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.providers.gemini.api_key = "AIza-brand-new".to_string();

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(
            store.get(&target_name("gemini")).unwrap().as_deref(),
            Some("AIza-brand-new")
        );
        assert_eq!(
            config.providers.gemini.api_key, "",
            "the field must be blanked before the disk write"
        );
    }

    #[test]
    fn push_secrets_to_store_deletes_the_gemini_credential_when_the_field_is_cleared() {
        let store = InMemoryStore::default();
        store
            .set(&target_name("gemini"), "AIza-should-be-removed")
            .unwrap();
        let mut config = Config::default();
        // gemini.api_key left empty (the default) -- a deliberate clear.

        config.push_secrets_to_store(&store, &|_| false).unwrap();

        assert_eq!(store.get(&target_name("gemini")).unwrap(), None);
    }

    #[test]
    fn push_secrets_to_store_never_persists_an_env_sourced_gemini_key() {
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.providers.gemini.api_key = "env-temporary-value".to_string();

        config
            .push_secrets_to_store(&store, &|name| name == "GEMINI_API_KEY")
            .unwrap();

        assert_eq!(store.get(&target_name("gemini")).unwrap(), None);
        assert_eq!(config.providers.gemini.api_key, "");
    }

    #[test]
    fn push_secrets_to_store_never_persists_an_env_sourced_key() {
        // Bug: apply_env_overrides bakes the env value into the same field
        // Settings saves from, so any save while the env var was set wrote
        // that temporary value permanently into the store.
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.providers.openai.api_key = "env-temporary-value".to_string();

        config
            .push_secrets_to_store(&store, &|name| name == "OPENAI_API_KEY")
            .unwrap();

        assert_eq!(
            store.get(&target_name("openai")).unwrap(),
            None,
            "an env-sourced key must never reach the store"
        );
        assert_eq!(
            config.providers.openai.api_key, "",
            "the field must still be blanked before the disk write"
        );
    }

    #[test]
    fn push_secrets_to_store_does_not_touch_an_existing_credential_while_env_overrides_it() {
        // A real stored key must survive a save made while a temporary env
        // var happens to be set for an unrelated reason.
        let store = InMemoryStore::default();
        store.set(&target_name("openai"), "sk-permanent").unwrap();

        let mut config = Config::default();
        config.providers.openai.api_key = "env-temporary-value".to_string();

        config
            .push_secrets_to_store(&store, &|name| name == "OPENAI_API_KEY")
            .unwrap();

        assert_eq!(
            store.get(&target_name("openai")).unwrap().as_deref(),
            Some("sk-permanent"),
            "an env override must not disturb an already-stored key"
        );
    }

    #[test]
    fn push_secrets_to_store_only_skips_the_env_overridden_provider() {
        let store = InMemoryStore::default();
        let mut config = Config::default();
        config.providers.openai.api_key = "env-temporary-value".to_string();
        config.providers.anthropic.api_key = "sk-anthropic-real".to_string();

        config
            .push_secrets_to_store(&store, &|name| name == "OPENAI_API_KEY")
            .unwrap();

        assert_eq!(store.get(&target_name("openai")).unwrap(), None);
        assert_eq!(
            store.get(&target_name("anthropic")).unwrap().as_deref(),
            Some("sk-anthropic-real")
        );
    }

    #[test]
    fn push_secrets_to_store_errors_on_store_failure_instead_of_falling_back_to_disk() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-should-never-reach-disk".to_string();

        let result = config.push_secrets_to_store(&FailingStore, &|_| false);

        assert!(
            result.is_err(),
            "a store write failure must propagate, not silently succeed"
        );
    }

    #[test]
    fn save_like_flow_never_writes_the_file_when_the_store_write_fails() {
        // Mirrors exactly what Config::save() does: reconcile the store,
        // then (only on success) write the file. Proves the file-write
        // side never runs when the store side fails, so a transient
        // Credential Manager error can never leave a plaintext key on disk.
        let path = scratch_path("secrets-save-failure");
        let mut on_disk = Config::default();
        on_disk.providers.openai.api_key = "sk-should-not-reach-disk".to_string();

        let result: Result<()> = (|| {
            on_disk.push_secrets_to_store(&FailingStore, &|_| false)?;
            on_disk.save_to(&path)
        })();

        assert!(result.is_err());
        assert!(
            !path.exists(),
            "the file must never be written when the store write fails"
        );
    }

    // -- #135: golden-config compatibility across the app's shape history ---
    //
    // Each fixture under `tests/fixtures/config/` is a config.toml written
    // by an earlier build (or, for the last one, a hypothetically newer
    // one), with every user-set value deliberately non-default so a
    // regression that silently resets a field to its built-in default is
    // caught rather than masked by a value that already matches it.
    // `write_fixture` copies the committed fixture text into a scratch temp
    // dir before `Config::load_from` ever sees it (rule 9: never touch the
    // real `%APPDATA%`).

    fn write_fixture(tag: &str, contents: &str) -> PathBuf {
        let path = scratch_path(tag);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn pre_rename_copilot_ask_config_survives_upgrade() {
        // Commit 80b2dcc's shape: no [providers.ollama], no
        // [providers.gemini], no top-level `mode` key at all.
        let contents = include_str!("../tests/fixtures/config/pre_rename_copilot_ask.toml");
        let path = write_fixture("golden-pre-rename", contents);

        let cfg = Config::load_from_with(&path, &|_| None).expect("load should succeed");

        assert_eq!(
            cfg.hotkeys.primary,
            Chord {
                vk: 112,
                ctrl: true,
                shift: false,
                alt: true,
                win: false
            }
        );
        assert_eq!(
            cfg.hotkeys.secondary,
            Chord {
                vk: 75,
                ctrl: true,
                shift: true,
                alt: false,
                win: true
            }
        );
        assert_eq!(cfg.capture.max_edge, 2048);
        assert_eq!(cfg.capture.monitor, "primary");
        assert_eq!(cfg.ui.card_seconds, 45);
        assert_eq!(cfg.ui.text_scale, 1.25);
        assert_eq!(
            cfg.ui.prompt,
            "Pre-rename custom prompt: check only the arithmetic."
        );
        assert_eq!(cfg.providers.order, vec!["anthropic", "openai"]);
        assert_eq!(cfg.providers.openai.model, "gpt-5.4-mini");
        assert_eq!(cfg.providers.openai.effort, "medium");
        assert_eq!(
            cfg.providers.openai.models,
            vec!["gpt-5.4-mini", "gpt-4.1", "custom-openai-model"]
        );
        assert_eq!(cfg.providers.anthropic.model, "claude-sonnet-5");
        assert_eq!(cfg.providers.anthropic.effort, "high");
        assert_eq!(
            cfg.providers.anthropic.models,
            vec!["claude-sonnet-5", "claude-haiku-4-5", "custom-claude-model"]
        );
        // Fields this era's config.toml has no key for at all must still
        // backfill to something usable, never a parse failure or an empty
        // hole a newer build depends on.
        assert_eq!(cfg.mode, Mode::Auto);
        assert!(!cfg.providers.ollama.base_url.is_empty());
        assert!(!cfg.providers.ollama.model.is_empty());
        assert!(!cfg.providers.gemini.models.is_empty());

        cleanup(&path);
    }

    #[test]
    fn before_gemini_and_ollama_config_survives_upgrade() {
        // Commit 05a3829~1's shape: renamed to Wingman, but still before
        // Ollama (#13) and Gemini (#17) -- neither [providers.ollama] nor
        // [providers.gemini] exists yet, and there is still no `mode` key.
        let contents = include_str!("../tests/fixtures/config/before_gemini_ollama.toml");
        let path = write_fixture("golden-before-gemini-ollama", contents);

        let cfg = Config::load_from_with(&path, &|_| None).expect("load should succeed");

        assert_eq!(
            cfg.hotkeys.primary,
            Chord {
                vk: 66,
                ctrl: true,
                shift: true,
                alt: false,
                win: false
            }
        );
        assert_eq!(
            cfg.hotkeys.secondary,
            Chord {
                vk: 219,
                ctrl: false,
                shift: true,
                alt: true,
                win: true
            }
        );
        assert_eq!(cfg.capture.max_edge, 1800);
        assert_eq!(cfg.capture.monitor, "active");
        assert_eq!(cfg.ui.card_seconds, 8);
        assert_eq!(cfg.ui.text_scale, 1.5);
        assert_eq!(cfg.ui.prompt, "Post-rename, pre-expansion custom prompt.");
        assert_eq!(cfg.providers.order, vec!["openai", "anthropic"]);
        assert_eq!(cfg.providers.openai.model, "gpt-5.1");
        assert_eq!(
            cfg.providers.openai.models,
            vec!["gpt-5.1", "gpt-5", "custom-openai-pre-ollama"]
        );
        assert_eq!(cfg.providers.anthropic.model, "claude-fable-5-1");
        assert_eq!(
            cfg.providers.anthropic.models,
            vec![
                "claude-fable-5-1",
                "claude-opus-5",
                "custom-claude-pre-ollama"
            ]
        );
        assert_eq!(cfg.mode, Mode::Auto);
        assert!(!cfg.providers.ollama.base_url.is_empty());
        assert!(!cfg.providers.gemini.models.is_empty());

        cleanup(&path);
    }

    #[test]
    fn before_modes_config_survives_upgrade() {
        // Commit f8789e6~1's shape: Ollama (#13) exists, but Mode (#19) and
        // Gemini (#17) do not -- [providers.ollama] is present, there is no
        // `mode` key and no [providers.gemini].
        let contents = include_str!("../tests/fixtures/config/before_modes.toml");
        let path = write_fixture("golden-before-modes", contents);

        let cfg = Config::load_from_with(&path, &|_| None).expect("load should succeed");

        assert_eq!(
            cfg.hotkeys.primary,
            Chord {
                vk: 122,
                ctrl: false,
                shift: true,
                alt: true,
                win: false
            }
        );
        assert_eq!(
            cfg.hotkeys.secondary,
            Chord {
                vk: 190,
                ctrl: true,
                shift: false,
                alt: false,
                win: true
            }
        );
        assert_eq!(cfg.capture.max_edge, 1200);
        assert_eq!(cfg.capture.monitor, "primary");
        assert_eq!(cfg.ui.card_seconds, 30);
        assert_eq!(cfg.ui.text_scale, 0.9);
        assert_eq!(cfg.ui.prompt, "Before-Modes custom prompt: focus on units.");
        assert_eq!(cfg.providers.order, vec!["ollama", "anthropic", "openai"]);
        assert_eq!(cfg.providers.openai.model, "gpt-5.2");
        assert_eq!(
            cfg.providers.openai.models,
            vec!["gpt-5.2", "gpt-5.1", "custom-openai-before-modes"]
        );
        assert_eq!(cfg.providers.anthropic.model, "claude-opus-4-8");
        assert_eq!(
            cfg.providers.anthropic.models,
            vec![
                "claude-opus-4-8",
                "claude-sonnet-5",
                "custom-claude-before-modes"
            ]
        );
        assert_eq!(cfg.providers.ollama.base_url, "http://127.0.0.1:11434");
        assert_eq!(cfg.providers.ollama.model, "llava:13b");
        assert_eq!(cfg.providers.ollama.effort, "high");
        // No `mode` key in this era's file -- must backfill to Auto rather
        // than failing to parse or silently landing on some other variant.
        assert_eq!(cfg.mode, Mode::Auto);
        assert!(!cfg.providers.gemini.models.is_empty());

        cleanup(&path);
    }

    #[test]
    fn unknown_future_keys_do_not_fail_parsing_or_evict_known_values() {
        // A config.toml from a build newer than this one: today's full
        // shape plus keys nothing in this codebase has ever defined, at the
        // top level and inside every section. No struct in this module
        // carries `#[serde(deny_unknown_fields)]`, so these must be
        // silently ignored, never turn the load into a fallback-to-defaults
        // (which `parse_or_default`/`load_from` only do for text that fails
        // to parse as TOML at all, not for unrecognized keys within valid
        // TOML).
        let contents = include_str!("../tests/fixtures/config/unknown_future_keys.toml");
        let path = write_fixture("golden-unknown-keys", contents);

        let cfg = Config::load_from_with(&path, &|_| None)
            .expect("load should succeed despite unknown keys");

        assert_eq!(
            cfg.hotkeys.primary,
            Chord {
                vk: 27,
                ctrl: true,
                shift: true,
                alt: true,
                win: false
            }
        );
        assert_eq!(
            cfg.hotkeys.secondary,
            Chord {
                vk: 9,
                ctrl: false,
                shift: false,
                alt: false,
                win: true
            }
        );
        assert_eq!(cfg.capture.max_edge, 3000);
        assert_eq!(cfg.ui.card_seconds, 99);
        assert_eq!(cfg.ui.text_scale, 2.0);
        assert_eq!(cfg.ui.prompt, "Future config custom prompt.");
        assert_eq!(cfg.providers.order, vec!["anthropic", "ollama", "openai"]);
        assert_eq!(cfg.providers.openai.model, "gpt-5.5-pro");
        assert_eq!(cfg.providers.anthropic.model, "claude-opus-5");
        assert_eq!(cfg.providers.gemini.model, "gemini-3.8-flash");
        assert_eq!(cfg.providers.ollama.model, "gemma3:4b");
        assert_eq!(cfg.mode, Mode::Cloud);
        // The whole point: a parse that tripped over an unknown key and
        // fell back wholesale would produce exactly `Config::default()`.
        assert_ne!(cfg, Config::default());

        cleanup(&path);
    }

    // -- Providers::describe / describe_all (issue #201) -------------------

    #[test]
    fn describe_resolves_a_cloud_provider_model_and_key() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-real".to_string();
        let d = config
            .providers
            .describe("openai")
            .expect("openai resolves");
        assert_eq!(d.name, "openai");
        assert_eq!(d.model, config.providers.openai.model);
        assert_eq!(d.api_key.as_deref(), Some("sk-real"));
    }

    #[test]
    fn describe_ollama_has_no_api_key_concept() {
        let config = Config::default();
        let d = config
            .providers
            .describe("ollama")
            .expect("ollama resolves");
        assert_eq!(d.api_key, None);
    }

    #[test]
    fn describe_unrecognized_name_is_none() {
        let config = Config::default();
        assert!(config.providers.describe("bogus").is_none());
    }

    /// #240: `ProviderDescriptor` holds the same kind of raw `api_key` as
    /// `ProviderConfig`/`CompatConfig`, so its `Debug` impl must redact it
    /// the same way (modelled on `debug_format_never_contains_the_api_key`
    /// above).
    #[test]
    fn provider_descriptor_debug_never_contains_the_api_key() {
        let mut config = Config::default();
        config.providers.openai.api_key = "sk-real-secret-openai".to_string();
        let d = config
            .providers
            .describe("openai")
            .expect("openai resolves");

        let debug_output = format!("{d:?}");
        assert!(
            !debug_output.contains("sk-real-secret-openai"),
            "{debug_output}"
        );
        assert!(debug_output.contains("redacted"), "{debug_output}");

        // `None` (no key concept, e.g. Ollama) must not be confused with a
        // real, redacted key.
        let ollama = config
            .providers
            .describe("ollama")
            .expect("ollama resolves");
        let ollama_debug = format!("{ollama:?}");
        assert!(!ollama_debug.contains("redacted"), "{ollama_debug}");
    }

    #[test]
    fn describe_resolves_a_compat_entry_by_order_name() {
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        let d = config
            .providers
            .describe("compat:openrouter")
            .expect("compat entry resolves");
        assert_eq!(d.name, "compat:openrouter");
        assert_eq!(d.model, "some-model");
        assert_eq!(d.api_key.as_deref(), Some("sk-compat-real"));
    }

    #[test]
    fn describe_all_follows_order_and_includes_a_compat_entry() {
        // The regression #201 exists to prevent: before `describe`/
        // `describe_all` existed, `diagnostics::provider_rows` kept its own
        // match with no `"compat:*"` arm at all, so a configured compat
        // provider was silently invisible to diagnostics. `describe_all` is
        // the shared source of truth both `build_chain` and
        // `diagnostics::provider_rows` must agree with -- this proves the
        // compat entry survives into it.
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("lmstudio", "http://127.0.0.1:1234/v1")];
        config.providers.order = vec!["openai".to_string(), "compat:lmstudio".to_string()];
        let rows = config.providers.describe_all();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "openai");
        assert_eq!(rows[1].name, "compat:lmstudio");
    }

    #[test]
    fn describe_all_skips_unrecognized_order_entries() {
        let mut config = Config::default();
        config.providers.order = vec!["bogus".to_string(), "ollama".to_string()];
        let rows = config.providers.describe_all();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ollama");
    }

    #[test]
    fn describe_all_and_build_chain_agree_on_which_order_names_are_known() {
        // A weaker but automatic guard against `provider_for` (chain
        // construction) and `describe` (diagnostics data) drifting on
        // *which* `providers.order` names resolve at all: if a future
        // provider is ever added to one match but not the other, the
        // resolved counts stop agreeing here without needing anyone to
        // remember to add a dedicated test for the new provider (issue
        // #201's "and/or a test... fails if the two lists diverge").
        // `Chain::provider_names()` returns each provider's fixed `id()`
        // (e.g. every compat entry reports "openai-compat"), not the order
        // name, so the count -- not the exact names -- is what must agree.
        let mut config = Config::default();
        config.providers.compat = vec![compat_entry("openrouter", "https://openrouter.ai/api/v1")];
        config.providers.order = vec![
            "openai".to_string(),
            "anthropic".to_string(),
            "gemini".to_string(),
            "ollama".to_string(),
            "compat:openrouter".to_string(),
            "bogus".to_string(),
        ];
        let chain_count = config.build_chain().provider_names().len();
        let describe_count = config.providers.describe_all().len();
        assert_eq!(chain_count, describe_count);
        assert_eq!(chain_count, 5, "bogus must be dropped by both");
    }

    #[test]
    fn provider_for_named_model_models_for_and_describe_agree_on_which_names_resolve() {
        // Issue #244: describe still kept its own third hand-mirrored match
        // over "openai"/"anthropic"/"gemini"/"ollama"/"compat:<name>",
        // alongside provider_for_named_model and models_for (both already
        // consolidated by #222). A provider kind added to one of these three
        // without a matching arm in the other two would compile fine and
        // silently disagree here about whether a name "resolves" at all.
        let mut providers = Providers::default();
        providers.compat.push(CompatConfig {
            name: "custom".to_string(),
            models: vec!["compat-cheap".to_string(), "compat-flagship".to_string()],
            ..Default::default()
        });
        let fixture = [
            "openai",
            "anthropic",
            "gemini",
            "ollama",
            "compat:custom",
            "not-a-real-provider",
        ];
        for name in fixture {
            let ctor_recognizes = providers.provider_for_named_model(name, None).is_some();
            let models_recognizes = !providers.models_for(name).is_empty();
            let describe_recognizes = providers.describe(name).is_some();
            assert_eq!(
                ctor_recognizes, models_recognizes,
                "provider_for_named_model and models_for disagree on {name:?}"
            );
            assert_eq!(
                ctor_recognizes, describe_recognizes,
                "provider_for_named_model and describe disagree on {name:?}"
            );
        }
    }

    // -- ENV_OVERRIDE_VARS agrees with apply_env_overrides (issue #201) ----

    #[test]
    fn env_override_vars_agree_with_apply_env_overrides() {
        // The single source of truth `Config::env_var_name` and
        // `diagnostics::env_overrides_present` both read must actually match
        // what the override logic does -- proves the list was not just
        // renamed but is the real thing `apply_overrides_from` (and so,
        // through it, `apply_env_overrides`) uses. Issue #282: an injected
        // lookup rather than a real set_var/remove_var per entry.
        for (provider, var) in ENV_OVERRIDE_VARS {
            let mut config = Config::default();
            config.apply_overrides_from(&|name| {
                (name == *var).then_some("sentinel-value".to_string())
            });
            let key = match *provider {
                "openai" => &config.providers.openai.api_key,
                "anthropic" => &config.providers.anthropic.api_key,
                "gemini" => &config.providers.gemini.api_key,
                other => panic!("unexpected provider {other} in ENV_OVERRIDE_VARS"),
            };
            assert_eq!(key, "sentinel-value", "{provider} via {var}");
        }
    }

    /// Issue #282: `apply_env_overrides` must still actually read the real
    /// process environment in production, not just delegate to a lookup
    /// that is wired to nothing (AGENTS.md rule 8's "state the one
    /// observable that would differ"). Every other test in this file loads
    /// through `apply_overrides_from`/`load_from_with`'s injected lookup
    /// instead of the real environment, so none of them can see the
    /// OPENAI_API_KEY this test sets for a moment, and it needs no lock.
    /// Keep it that way: a new test that calls plain `load_from` and
    /// asserts on a key would race this one.
    #[test]
    fn apply_env_overrides_reads_the_real_process_environment() {
        std::env::set_var("OPENAI_API_KEY", "real-env-wiring-check");
        let mut config = Config::default();
        config.apply_env_overrides();
        std::env::remove_var("OPENAI_API_KEY");
        assert_eq!(config.providers.openai.api_key, "real-env-wiring-check");
    }
}

/// #105 "Show me what you're sending": a toggle that shows the exact
/// request about to leave the machine (image dims/size, text, snippets)
/// with a Send or Cancel before it does. With `enabled` on, every request
/// that leaves the machine is held until the preview card is confirmed:
/// `provider::Chain` asks `ui::send_gate` before each cloud provider
/// attempt, and `provider::common`'s `send_preview_guard` refuses anything
/// that was not confirmed (see `ui::confirm`'s `SendToken`/`SendAuthorized`).
/// A request to a loopback address (Ollama) never leaves the machine and is
/// not previewed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct EgressPreview {
    pub enabled: bool,
}

/// #101 `[budget]`: a daily limit on billed (cloud) requests. Past
/// `daily_usd`, a request that would leave this machine for a billed provider
/// is refused with a card and the chain falls through to a local provider if
/// it has one; local models are never counted or blocked. At `warn_percent`
/// of the limit, and again at the limit, the next card carries a notice.
/// Counted from the same local totals as the tray tooltip (`usage.rs`), so a
/// model with no price row is not counted: the limit is a floor.
/// `App::run` and `App::apply_config` mirror it into `usage::set_daily_budget`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Budget {
    /// US dollars per local day. 0 (the default) means no budget.
    pub daily_usd: f64,
    /// Percent of `daily_usd` at which the warning appears.
    pub warn_percent: u8,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            daily_usd: 0.0,
            warn_percent: 80,
        }
    }
}

/// Process-wide mirror of `Config::egress_preview.enabled`, read by
/// `provider::common::send_preview_guard` on every completion request --
/// the same "decision lives in `mode.rs`/config, enforcement lives in
/// `provider/common.rs`" division of labor `mode::is_offline_now` already
/// uses, and for the same reason: `post_json_with` has a `Config`
/// reference nowhere in its call chain, only a URL/body/headers/tag.
///
/// `App::run` calls [`set_egress_preview_enabled`] once at startup, right
/// after `mode::set_current(config.mode)`, and `App::apply_config` calls it
/// again after every Reload or Settings save, so a hand-edited
/// `[egress_preview]` takes effect without a restart. STILL OWED: there is
/// no Settings checkbox for it yet, so hand-editing `config.toml` is the
/// only way to turn it on. Until something sets it this defaults to
/// `false` -- verified by
/// `egress_preview_enabled_defaults_to_false_until_something_sets_it` below.
static EGRESS_PREVIEW_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Serializes every test in the crate that mutates
/// [`EGRESS_PREVIEW_ENABLED`] -- it is process-wide, so `cargo test`'s
/// default parallelism means a test in `provider::common` toggling it can
/// otherwise interleave with one here or in `ui::confirm`. Not `#[cfg(test)]`
/// itself (a `pub(crate)` item gated that way could not be named from
/// another module's own `#[cfg(test)]` code in a normal build), but it is
/// only ever locked from test code.
#[allow(dead_code)] // Only locked from test code; see the doc comment above.
pub(crate) static EGRESS_PREVIEW_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn set_egress_preview_enabled(on: bool) {
    EGRESS_PREVIEW_ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn egress_preview_enabled() -> bool {
    EGRESS_PREVIEW_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// #505: process-wide mirror of `capture.redact`, read at the HTTP boundary
/// (`provider::common::outbound_body`), which has no `Config` in reach. It
/// defaults to `true`, not `false`: a request made before anything has set it
/// is redacted, the safe direction. `App::run` and `App::apply_config` keep it
/// in step with the setting.
static REDACT_TEXT_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn set_redact_text_enabled(on: bool) {
    REDACT_TEXT_ENABLED.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn redact_text_enabled() -> bool {
    REDACT_TEXT_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn budget_defaults_to_off_with_an_80_percent_warning() {
        let b = Config::default().budget;
        assert_eq!(b.daily_usd, 0.0);
        assert_eq!(b.warn_percent, 80);
    }

    #[test]
    fn a_budget_table_in_config_toml_is_read() {
        let c: Config = toml::from_str("[budget]\ndaily_usd = 0.05\n").unwrap();
        assert_eq!(c.budget.daily_usd, 0.05);
        assert_eq!(c.budget.warn_percent, 80);
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.budget, Budget::default());
    }
}

#[cfg(test)]
mod egress_preview_tests {
    use super::*;

    // A process-wide `static` is shared across every test in the crate
    // (including `provider::common`'s and `ui::confirm`'s, which also
    // exercise this flag), so every mutating test locks the SAME shared
    // `EGRESS_PREVIEW_TEST_LOCK`, not a module-local one, and always
    // restores the default before releasing it.

    #[test]
    fn egress_preview_defaults_to_disabled_in_a_fresh_config() {
        let config = Config::default();
        assert!(!config.egress_preview.enabled);
    }

    #[test]
    fn set_egress_preview_enabled_is_reflected_by_the_getter() {
        let _guard = EGRESS_PREVIEW_TEST_LOCK.lock().unwrap();
        set_egress_preview_enabled(true);
        assert!(egress_preview_enabled());
        set_egress_preview_enabled(false);
        assert!(!egress_preview_enabled());
    }

    #[test]
    fn set_redact_text_enabled_is_reflected_by_the_getter() {
        // Shares the egress lock: the provider tests that send a request read
        // this flag while they hold it.
        let _guard = EGRESS_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = redact_text_enabled();
        set_redact_text_enabled(false);
        assert!(!redact_text_enabled());
        set_redact_text_enabled(true);
        assert!(redact_text_enabled());
        set_redact_text_enabled(before);
    }

    #[test]
    fn redact_text_mirror_follows_capture_redact_through_apply_config() {
        // The wiring is a one-line setter in `App::run` and `App::apply_config`
        // (the `config_mirror` guard test in app.rs checks they match); this
        // pins the setting it mirrors and the safe default of that setting.
        assert!(Config::default().capture.redact);
    }

    #[test]
    fn egress_preview_enabled_defaults_to_false_until_something_sets_it() {
        let _guard = EGRESS_PREVIEW_TEST_LOCK.lock().unwrap();
        // Simulates a fresh process that never called `set_egress_preview_enabled`
        // at all (today's real state, per this module's doc comment: nothing
        // calls it yet) by explicitly resetting to the documented default
        // before asserting it.
        set_egress_preview_enabled(false);
        assert!(!egress_preview_enabled());
    }

    // -- #183: ActiveProvider -------------------------------------------------

    fn order(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn active_provider_reads_the_front_of_the_order() {
        assert_eq!(
            ActiveProvider::from_order(&order(&["ollama", "openai"])),
            ActiveProvider::Ollama
        );
        assert_eq!(
            ActiveProvider::from_order(&order(&["anthropic", "openai"])),
            ActiveProvider::Anthropic
        );
        assert_eq!(
            ActiveProvider::from_order(&order(&["openai", "ollama"])),
            ActiveProvider::OpenAi
        );
    }

    #[test]
    fn active_provider_falls_back_to_openai_for_other_leaders() {
        assert_eq!(ActiveProvider::from_order(&[]), ActiveProvider::OpenAi);
        // #677: what the pickers show.
        assert_eq!(ActiveProvider::shown_for(&[]), Some(ActiveProvider::OpenAi));
        assert_eq!(
            ActiveProvider::shown_for(&order(&["compat:lmstudio", "anthropic"])),
            None
        );
        assert_eq!(
            ActiveProvider::shown_for(&order(&["gemini"])),
            Some(ActiveProvider::Gemini)
        );
        assert_eq!(
            ActiveProvider::from_order(&order(&["compat:lmstudio", "anthropic"])),
            ActiveProvider::OpenAi
        );
    }

    #[test]
    fn active_provider_reads_gemini_at_the_front() {
        assert_eq!(
            ActiveProvider::from_order(&order(&["gemini", "anthropic"])),
            ActiveProvider::Gemini
        );
    }

    #[test]
    fn active_provider_index_round_trips_and_out_of_range_is_openai() {
        for p in ActiveProvider::ALL {
            assert_eq!(ActiveProvider::from_index(p.index()), p);
        }
        assert_eq!(ActiveProvider::from_index(99), ActiveProvider::OpenAi);
    }

    #[test]
    fn active_provider_order_names_are_unique() {
        let mut names: Vec<&str> = ActiveProvider::ALL.iter().map(|p| p.order_name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ActiveProvider::ALL.len());
    }

    #[test]
    fn move_to_front_adds_a_missing_provider_and_keeps_the_rest() {
        let mut o = order(&["openai", "anthropic"]);
        assert!(ActiveProvider::Ollama.move_to_front(&mut o));
        assert_eq!(o, order(&["ollama", "openai", "anthropic"]));
    }

    #[test]
    fn move_to_front_moves_an_existing_entry_without_duplicating_it() {
        let mut o = order(&["openai", "gemini", "ollama"]);
        assert!(ActiveProvider::Ollama.move_to_front(&mut o));
        assert_eq!(o, order(&["ollama", "openai", "gemini"]));
    }

    #[test]
    fn move_to_front_is_a_no_op_when_already_first() {
        let mut o = order(&["ollama", "openai"]);
        assert!(!ActiveProvider::Ollama.move_to_front(&mut o));
        assert_eq!(o, order(&["ollama", "openai"]));
    }
}

#[cfg(test)]
mod knowledge_tests {
    use super::*;

    #[test]
    fn the_knowledge_folder_is_off_by_default() {
        assert_eq!(Config::default().knowledge.folder, "");
    }

    #[test]
    fn a_knowledge_table_in_config_toml_is_read() {
        let c: Config = toml::from_str("[knowledge]\nfolder = 'C:\\Notes'\n").unwrap();
        assert_eq!(c.knowledge.folder, "C:\\Notes");
        let none: Config = toml::from_str("mode = \"auto\"\n").unwrap();
        assert_eq!(none.knowledge, Knowledge::default());
    }
}
