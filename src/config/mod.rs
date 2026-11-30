//! Tmail-owned configuration (plan §17).
//!
//! Himalaya 3 refuses unknown configuration keys, so tmail no longer shares
//! one TOML file with it. Tmail reads its own `[tmail]` section from its own
//! file (`~/.config/tmail/config.toml` by default) and the selected account
//! plus its `mailbox.alias` table from the Himalaya account file, which the
//! backend adapter forwards with `-c` to resolve mailbox roles (ADR 0001:
//! the UI never guesses folder names). Legacy shared files are migrated
//! with `tmail --migrate` (see [`migrate`]).
//!
//! Loading is forgiving in shape (an invalid value falls back to its
//! default so the app can still run) but never silent: every detected
//! problem — parse failure, missing account, invalid refresh/page/autosave
//! values, unusable editor command, invalid downloads path — is collected
//! as an actionable issue. `load_with_issues` reports them all together at
//! startup (plan §17/§19 Phase 10); issues never echo file content, and any
//! detail that could carry a secret is run through the sanitizer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub mod migrate;
pub mod write;

use crate::domain::draft::DEFAULT_AUTOSAVE_DELAY_MS;
use crate::domain::paths::{expand_tilde, home_dir};
use crate::domain::sanitize::sanitize;
use crate::domain::signature::DEFAULT_SIGNATURE_DELIM;

/// Default page size when the config does not provide a usable one
/// (plan §16/§17: explicit pagination, default 50).
/// Default `[tmail.mail].page_size` for manual pagination (ticket kjfq).
pub const DEFAULT_PAGE_SIZE: usize = 50;
/// Default `[tmail.mail].page_size_auto` (ticket kjfq): size pages to the
/// terminal so the whole page fits the list without scrolling.
pub const DEFAULT_PAGE_SIZE_AUTO: bool = true;

/// Default periodic refresh interval in seconds (plan §11/§19 Phase 9);
/// `[tmail.mail].refresh_interval_seconds = 0` disables the timer.
pub const DEFAULT_REFRESH_INTERVAL_SECONDS: u64 = 60;

/// Default `[tmail.mail].max_concurrent_backend_calls`: how many backend
/// (`himalaya`) child processes Tmail may run at once (issue 1v38). With
/// the derived split (see [`foreground_permits`]) the default gives three
/// interactive and three background slots — the background pool runs list
/// previews one-and-a-half times faster than the old hard-coded budget of
/// four did, while staying well under the per-user session caps mail
/// servers impose (Gmail ~15).
pub const DEFAULT_MAX_CONCURRENT_BACKEND_CALLS: usize = 6;
/// Lower bound of `[tmail.mail].max_concurrent_backend_calls`: the budget
/// splits into an interactive and a background pool, so it needs at least
/// two slots — a background pool of zero would park previews and the
/// timer refresh forever (they can only queue on their own pool).
pub const MIN_CONCURRENT_BACKEND_CALLS: usize = 2;

/// Upper bound of `[tmail.mail].max_concurrent_backend_calls` (issue 1v38):
/// each slot is one `himalaya` child process = one mail-server session,
/// and servers cap concurrent sessions per user (Gmail ~15). Higher
/// budgets risk confusing auth errors rather than more speed.
pub const MAX_CONCURRENT_BACKEND_CALLS: usize = 16;

/// The interactive share of a backend-call budget: half the slots, rounded
/// up — pressing Enter never waits behind a thicker queue than exactly the
/// background remainder it chose to have.
pub const fn foreground_permits(total: usize) -> usize {
    total.div_ceil(2)
}

/// The background share of a backend-call budget: whatever remains after
/// [`foreground_permits`] — decorations (list previews, timer refresh)
/// queue here so they never eat an interactive slot. Precondition: the
/// total validated by [`MIN_CONCURRENT_BACKEND_CALLS`] ≥ 2 (otherwise the
/// background pool is empty and decorative work parks).
pub const fn background_permits(total: usize) -> usize {
    total - foreground_permits(total)
}

/// The rolling list-preview window derived from a backend-call budget:
/// twice the [`background_permits`] share (ticket 49eq). The background
/// pool runs one half-generation while the other is already queued, so a
/// permit frees with the next fetch ready to dispatch — previews never
/// wait for the reducer's completion round trip. With the documented
/// default budget of 6 this is the window the hard-coded version shipped
/// (6 in flight against 3 permits).
pub const fn max_in_flight_previews(total: usize) -> usize {
    2 * background_permits(total)
}

/// Bounds of `[tmail.composer].autosave_delay_ms`: below the floor every
/// keystroke would race a save; above the ceiling the debounce is not a
/// debounce any more (plan §17: invalid autosave values are reported).
pub const AUTOSAVE_DELAY_MIN_MS: u64 = 100;
pub const AUTOSAVE_DELAY_MAX_MS: u64 = 600_000;

/// The theme names Tmail knows (plan §17/§18): the dark reference theme and
/// a light variant.
pub const THEME_NAMES: [&str; 3] = ["default", "light", "nord"];

/// The `[tmail.theme]` color tokens a user may override (ticket wrs7), as
/// hex strings like `"#4e86dd"`. Kept beside the config parser because the
/// token list is part of the file's grammar; [`crate::ui::theme::Theme`]
/// applies them (a test pins the two lists together).
pub const THEME_TOKENS: [&str; 20] = [
    "background",
    "surface",
    "border",
    "text",
    "text_soft",
    "muted",
    "dim",
    "snippet",
    "sidebar_bg",
    "label_dim",
    "accent2",
    "accent3",
    "accent",
    "marker",
    "marker_bar",
    "accent_bg",
    "bulk_selected_bg",
    "warning",
    "error",
    "selection",
];

/// Defaults for `[tmail.cache]` (ticket haeb): 50 viewed messages, 10 MiB
/// total. The page/mailbox caches are tiny and not user-limited.
pub const DEFAULT_CACHE_MAX_MESSAGES: usize = 50;
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Message-list density (`[tmail].view_mode`), Gmail-style. `Compact` is
/// the reference one-line-per-message list; `Comfortable` interleaves a
/// faint horizontal separator under every row, so each message costs two
/// terminal lines: fewer messages fit on screen and the list gains
/// negative space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Compact,
    Comfortable,
}

impl ViewMode {
    /// Parse a `[tmail].view_mode` value; `None` when the name is unknown
    /// (the caller reports the problem and falls back to the default).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "compact" => Some(Self::Compact),
            "comfortable" => Some(Self::Comfortable),
            _ => None,
        }
    }

    /// Terminal lines each message occupies in the list: one content line
    /// in compact, content plus a separator line in comfortable.
    pub fn row_height(self) -> usize {
        match self {
            Self::Compact => 1,
            Self::Comfortable => 2,
        }
    }
}

/// New-mail notification behavior for the periodic background refresh
/// (`[tmail].notifications`, ticket b28p). Only mail that arrived since the
/// last update notifies, and only while the terminal window is unfocused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Notifications {
    /// No notifications; identical to the pre-feature behavior.
    #[default]
    Off,
    /// Ring the terminal bell (`\x07`).
    Bell,
    /// Show a desktop notification through `notify-rust`.
    On,
}

impl Notifications {
    /// Parse a `[tmail].notifications` value; `None` when the name is
    /// unknown (the caller reports the problem and falls back to the
    /// default).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "bell" => Some(Self::Bell),
            "on" => Some(Self::On),
            _ => None,
        }
    }
}

/// Parse a config-file color: `#rgb` or `#rrggbb` (case-insensitive hex).
/// Returns the normalized `#rrggbb` form, or `None` when the value is not
/// a color Tmail can use.
pub fn parse_hex_color(value: &str) -> Option<String> {
    let hex = value.strip_prefix('#')?;
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let doubled: String = hex
                .chars()
                .flat_map(|c| {
                    let low = c.to_ascii_lowercase();
                    [low, low]
                })
                .collect();
            Some(format!("#{doubled}"))
        }
        6 => Some(format!("#{}", hex.to_ascii_lowercase())),
        _ => None,
    }
}

/// Every problem found while reading a config file, in file order. Issues
/// are user-facing, actionable, and secret-free. A plain list: loaders only
/// append, and the startup summary only iterates.
pub type LoadIssues = Vec<String>;

/// One account found in the config file's `[accounts]` table (ticket c0n0):
/// the runtime account switcher lists these. The label prefers `email` —
/// display names are commonly shared between accounts (a user request), so
/// the unique address is the identity; `display-name` and then the raw
/// name fall back when no email is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEntry {
    /// The `[accounts.<name>]` key — the value `[tmail].account` selects.
    pub name: String,
    /// `[accounts.<name>].email`, when configured.
    pub email: Option<String>,
    /// `[accounts.<name>].display-name`, when configured.
    pub display_name: Option<String>,
    /// Whether the account carries `default = true` (the one himalaya
    /// would pick without an explicit selection).
    pub is_default: bool,
}

impl AccountEntry {
    /// The label the UI shows for this account: the email, else the
    /// display name, else the raw account name.
    pub fn label(&self) -> &str {
        self.email
            .as_deref()
            .or(self.display_name.as_deref())
            .unwrap_or(&self.name)
    }
}

/// Every account in the config file at `path`, alphabetically by name
/// (ticket c0n0). A missing, unreadable, or unparsable file yields an
/// empty list — the same conservative direction [`accounts_present`] takes.
pub fn list_accounts(path: &Path) -> Vec<AccountEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
        return Vec::new();
    };
    doc.get("accounts")
        .and_then(toml::Value::as_table)
        .map(|table| {
            table
                .iter()
                .map(|(name, account)| AccountEntry {
                    name: name.clone(),
                    email: account
                        .get("email")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned),
                    display_name: account
                        .get("display-name")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned),
                    is_default: account.get("default").and_then(toml::Value::as_bool) == Some(true),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Resolved, validated configuration. The flat TOML sections bunch into
/// named groups mirroring the file ([`MailConfig`],
/// [`ComposerConfig`], [`ThemeConfig`], [`CacheConfig`], [`UiConfig`]);
/// the root keeps the shared-file identity (path, account, aliases) and
/// the per-app oddball keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Himalaya config file forwarded with `-c`, when one was resolved.
    /// It carries the `[accounts.*]` blocks only; tmail-owned settings
    /// live in [`Config::tmail_path`].
    pub path: Option<PathBuf>,
    /// Every Himalaya config layer to forward as `-c`, lowest precedence
    /// first (Himalaya 3 deep-merges them). Empty when none exists and no
    /// `[tmail].himalaya_config` is set.
    pub himalaya_paths: Vec<PathBuf>,
    /// Tmail's own config file (`~/.config/tmail/config.toml` by
    /// default), holding the `[tmail…]` tables. It is never forwarded to
    /// Himalaya.
    pub tmail_path: Option<PathBuf>,
    /// `[tmail].account`: the himalaya account Tmail drives. `None` lets
    /// himalaya pick its default account (and disables alias-based role
    /// resolution, which is per-account).
    pub account: Option<String>,
    /// `[accounts.<account>.mailbox.alias]` entries: role key → mailbox
    /// name. Non-string values are ignored.
    pub aliases: HashMap<String, String>,
    /// `[accounts.<account>].email`: the configured account address, used
    /// as the `From` identity of drafts (Phase 6).
    pub account_email: Option<String>,
    /// `[accounts.<account>].display-name`, when configured.
    pub account_display_name: Option<String>,
    /// The signature seeded into new, reply, and forward drafts:
    /// `[accounts.<account>].signature`, falling back to the root
    /// `signature` (himalaya's global fallback). `None` means no
    /// signature configured.
    pub account_signature: Option<String>,
    /// The signature delimiter written before the signature:
    /// `[accounts.<account>].signature-delim`, falling back to the root
    /// `signature-delim`, then the RFC 3676 §4.3 `"-- \n"` line.
    pub signature_delim: String,
    /// `[tmail.attachments].downloads_dir` (plan §17), as written — a
    /// leading `~` is expanded by the backend when the directory is used.
    /// `None` falls back to the platform default (`$HOME/Downloads`).
    pub downloads_dir: Option<PathBuf>,
    /// `[tmail].mouse` (plan §10): enable mouse capture and click/wheel
    /// translation. Off by default: capture changes what terminal text
    /// selection does, so it stays opt-in.
    pub mouse: bool,
    /// `[tmail].view_mode` list density (Gmail-style): `compact` (default)
    /// or `comfortable`. Comfortable draws a faint horizontal separator
    /// under every message row, doubling the row height.
    pub view_mode: ViewMode,
    /// `[tmail].status_timeout` (ticket h1d7): seconds a status message
    /// stays up before it fades out and clears. `0` (the default) keeps a
    /// message until the next one replaces it.
    pub status_timeout: u64,
    /// `[tmail].notifications` (ticket b28p): off, terminal bell, or
    /// desktop notification for mail the periodic background refresh
    /// finds. Off by default.
    pub notifications: Notifications,
    /// `[tmail.keybindings.<context>]` (configurable keybindings): each
    /// context table's `(action, keys)` entries. Values stay raw here —
    /// action names, key specs, conflicts, and the structural non-empty
    /// rule are validated by `input::keymap::KeyMap::build`, which turns
    /// its findings into fatal errors or startup warnings.
    pub keybindings: Vec<KeybindingTable>,
    /// `[tmail.mail]` — pagination and background refresh.
    pub mail: MailConfig,
    /// `[tmail.composer]`.
    pub composer: ComposerConfig,
    /// `[tmail.theme]` + `[tmail.themes.<name>]`.
    pub theme: ThemeConfig,
    /// `[tmail.cache]`.
    pub cache: CacheConfig,
    /// `[tmail.ui]`.
    pub ui: UiConfig,
}

/// `[tmail.mail]`: page size, refresh cadence, and the backend-call
/// budget (nothing here is per-account, so Tmail reads it from the root
/// `[tmail]` table the same way for every account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailConfig {
    /// `[tmail.mail].page_size`, defaulting to [`DEFAULT_PAGE_SIZE`]; a
    /// non-positive or absent value falls back to the default. Ignored
    /// while [`MailConfig::page_size_auto`] is on.
    pub page_size: usize,
    /// `[tmail.mail].page_size_auto` (ticket kjfq): size each page to the
    /// number of message rows the terminal can show, so the page fits the
    /// list without scrolling. On by default; overrides `page_size`.
    pub page_size_auto: bool,
    /// `[tmail.mail].refresh_interval_seconds` (plan §11/§19 Phase 9):
    /// the periodic background-refresh interval; `0` disables the timer.
    /// Absent defaults to 60; a negative value disables (treated as 0).
    pub refresh_interval_seconds: u64,
    /// `[tmail.mail].max_concurrent_backend_calls` (issue 1v38, default
    /// [`DEFAULT_MAX_CONCURRENT_BACKEND_CALLS`]): how many backend child
    /// processes run at once, split by [`foreground_permits`] into an
    /// interactive and a background pool. The rolling list-preview window
    /// is twice the background share (see [`max_in_flight_previews`]).
    /// Absent uses the default; a value
    /// outside [`MIN_CONCURRENT_BACKEND_CALLS`]…[`MAX_CONCURRENT_BACKEND_CALLS`]
    /// reports an issue and falls back to the default.
    pub max_concurrent_backend_calls: usize,
}

/// `[tmail.composer]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerConfig {
    /// `[tmail.composer].editor` (plan §14/§17): `"builtin"`, `"$EDITOR"`,
    /// or an explicit command. The external-editor flow itself is Phase 11;
    /// v1 validates the value so a broken entry is reported up front.
    pub editor: String,
    /// `[tmail.composer].editor` resolved into an argv (Phase 11.4):
    /// `None` is the builtin editor; `Some` is program + arguments,
    /// spawned directly, never a shell. Resolution: `"builtin"` → `None`;
    /// `"$EDITOR"` → the environment value split on whitespace; anything
    /// else is the value itself split on whitespace.
    pub editor_command: Option<Vec<String>>,
    /// `[tmail.composer].autosave_delay_ms` (plan §14): the draft autosave
    /// debounce for the builtin editor.
    pub autosave_delay_ms: u64,
}

/// `[tmail.theme]` selection plus user-table palettes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeConfig {
    /// `[tmail.theme].name` (plan §17/§18); see [`THEME_NAMES`].
    pub name: String,
    /// `[tmail.theme]` color overrides (ticket wrs7): `(token, "#rrggbb")`
    /// pairs, validated at parse time and applied over the named theme in
    /// file order.
    pub overrides: Vec<(String, String)>,
    /// `[tmail.themes.<name>]` user themes (ticket z0s4): additional named
    /// palettes for runtime switching, each a `(token, "#rrggbb")` table
    /// applied over the dark reference palette. Cycle order is the
    /// parser's table iteration order (alphabetical by name); a theme
    /// shadowing a built-in name replaces it.
    pub tables: Vec<(String, Vec<(String, String)>)>,
}

/// `[tmail.cache]` (ticket haeb).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    /// Maximum number of cached viewed messages (LRU-evicted). `0`
    /// disables message caching.
    pub max_messages: usize,
    /// Total size cap in bytes for the viewed-message cache.
    pub max_bytes: u64,
}

/// `[tmail.ui]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiConfig {
    /// `[tmail.ui].clock` (ticket w7f5): show the top-right date/time
    /// clock. Off by default.
    pub clock: bool,
}

/// One `[tmail.keybindings.<context>]` table: the context name and its
/// `(action, key specs)` entries in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingTable {
    /// `global`, `list`, or `reader`.
    pub context: String,
    /// `(action name, key specs)`; one spec per key, in file order.
    pub entries: Vec<(String, Vec<String>)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            path: None,
            himalaya_paths: Vec::new(),
            tmail_path: None,
            account: None,
            aliases: HashMap::new(),
            account_email: None,
            account_display_name: None,
            account_signature: None,
            signature_delim: DEFAULT_SIGNATURE_DELIM.to_owned(),
            downloads_dir: None,
            mouse: false,
            view_mode: ViewMode::Compact,
            status_timeout: 0,
            notifications: Notifications::Off,
            keybindings: Vec::new(),
            mail: MailConfig {
                page_size: DEFAULT_PAGE_SIZE,
                page_size_auto: DEFAULT_PAGE_SIZE_AUTO,
                refresh_interval_seconds: DEFAULT_REFRESH_INTERVAL_SECONDS,
                max_concurrent_backend_calls: DEFAULT_MAX_CONCURRENT_BACKEND_CALLS,
            },
            composer: ComposerConfig {
                editor: String::from("builtin"),
                editor_command: None,
                autosave_delay_ms: DEFAULT_AUTOSAVE_DELAY_MS,
            },
            theme: ThemeConfig {
                name: String::from("default"),
                overrides: Vec::new(),
                tables: Vec::new(),
            },
            cache: CacheConfig {
                max_messages: DEFAULT_CACHE_MAX_MESSAGES,
                max_bytes: DEFAULT_CACHE_MAX_BYTES,
            },
            ui: UiConfig { clock: false },
        }
    }
}

/// The command the startup refusal names when a legacy shared config is
/// still in place. `main` keeps the matching issue visible even under
/// `--configure`, where other configuration problems are the wizard's job.
pub const MIGRATE_HINT: &str = "tmail --migrate";

impl Config {
    /// Load the configuration from the two files tmail reads: its own
    /// settings file (the CLI path, then `TMAIL_CONFIG`, then the XDG
    /// location) and the Himalaya account file (`[tmail].himalaya_config`,
    /// else the well-known Himalaya locations). A file that exists but
    /// cannot be parsed still pins its path while Tmail runs on defaults —
    /// and the parse failure is reported as an issue.
    pub fn load_with_issues(cli_path: Option<&Path>) -> (Self, LoadIssues) {
        Self::load_with_account_override(cli_path, None)
    }

    /// [`Config::load_with_issues`] with an explicit account selection
    /// (ticket c0n0): the runtime account switcher restarts the session
    /// with the account the user confirmed. `Some(name)` overrides
    /// `[tmail].account` — the file is re-read from disk, so edits made
    /// since startup (or by the wizard) apply — and the alias/email/
    /// display-name resolution targets that account.
    pub fn load_with_account_override(
        cli_path: Option<&Path>,
        account_override: Option<&str>,
    ) -> (Self, LoadIssues) {
        let mut issues = LoadIssues::default();
        let (tmail_path, _) = resolve_tmail_path(cli_path);

        let tmail_doc = read_doc(tmail_path.as_deref(), "tmail config", &mut issues);
        let himalaya_paths = match configured_himalaya_path(tmail_doc.as_ref()) {
            Some(path) => vec![path],
            None => existing_himalaya_paths(),
        };

        // Himalaya 3 deep-merges every layer, lowest precedence first, so
        // the account tmail resolves may be spread over several files.
        // Read them in order and merge; report a broken layer but keep
        // the others.
        let mut himalaya_doc: Option<toml::Value> = None;
        let mut legacy: Option<&Path> = None;
        for path in &himalaya_paths {
            let Some(doc) = read_doc(Some(path), "Himalaya config", &mut issues) else {
                continue;
            };
            if doc.get("tmail").is_some() && legacy.is_none() {
                legacy = Some(path.as_path());
            }
            match &mut himalaya_doc {
                Some(base) => merge_toml(base, doc),
                None => himalaya_doc = Some(doc),
            }
        }

        // Himalaya 3 refuses the `[tmail]` key, and a still-shared file
        // means the user has settings tmail would otherwise silently
        // ignore: refuse with the one command that fixes it.
        let legacy = legacy.or_else(|| {
            tmail_doc
                .as_ref()
                .filter(|doc| doc.get("tmail").is_some() && doc.get("accounts").is_some())
                .and(tmail_path.as_deref())
        });
        if let Some(path) = legacy {
            issues.push(format!(
                "the configuration at {} still holds a [tmail] table, which Himalaya 3 \
                 refuses; move it to tmail's own config with `{MIGRATE_HINT} {}`",
                path.display(),
                path.display()
            ));
        }

        let (config, mut parsed) = parse_docs(
            tmail_doc.as_ref(),
            himalaya_doc.as_ref(),
            tmail_path,
            himalaya_paths,
            account_override,
        );
        issues.append(&mut parsed);
        (config, issues)
    }

    /// Load with the startup issues discarded (tests).
    pub fn load(cli_path: Option<&Path>) -> Self {
        Self::load_with_issues(cli_path).0
    }
}

/// Whether the tmail config path was named explicitly (CLI argument or
/// `TMAIL_CONFIG`). Only those are read when missing: an absent default
/// candidate simply means tmail has no settings file yet.
fn resolve_tmail_path(cli_path: Option<&Path>) -> (Option<PathBuf>, bool) {
    if let Some(path) = cli_path {
        return (Some(path.to_path_buf()), true);
    }
    if let Some(path) = std::env::var_os("TMAIL_CONFIG") {
        return (Some(PathBuf::from(path)), true);
    }
    (tmail_candidates().into_iter().find(|p| p.exists()), false)
}

/// The path the configuration wizard saves accounts to (ADR 0003 §3.1):
/// the resolved Himalaya config, or the first well-known candidate when
/// none exists yet (the wizard creates it with mode 0600).
pub fn default_himalaya_save_path(config: &Config) -> Option<PathBuf> {
    config
        .path
        .clone()
        .or_else(|| himalaya_layer_paths().into_iter().next())
}

/// The path tmail's own config is saved to by `--migrate`: the resolved or
/// explicit tmail path, else the first well-known candidate even though it
/// does not exist yet.
pub fn default_tmail_save_path(cli_path: Option<&Path>) -> Option<PathBuf> {
    resolve_tmail_path(cli_path)
        .0
        .or_else(|| tmail_candidates().into_iter().next())
}

/// The Himalaya config file that exists, if any: what `--migrate` reads
/// when no path is given (the lowest-precedence layer; a `[tmail]` table
/// in another layer is named by the startup refusal so the user can pass
/// that path instead).
pub fn existing_himalaya_path() -> Option<PathBuf> {
    let paths = existing_himalaya_paths();
    paths
        .iter()
        .find(|path| file_holds_tmail_table(path))
        .cloned()
        .or_else(|| paths.into_iter().next())
}

/// Whether the config file at `path` still carries a legacy `[tmail]`
/// table (unreadable or unparsable files report `false`: the loader
/// reports those separately).
fn file_holds_tmail_table(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .is_some_and(|doc| doc.get("tmail").is_some())
}

/// Every existing Himalaya layer, lowest precedence first.
pub fn existing_himalaya_paths() -> Vec<PathBuf> {
    himalaya_layer_paths()
        .into_iter()
        .filter(|path| path.exists())
        .collect()
}

/// Whether any of the given Himalaya layers holds at least one account.
pub fn accounts_present_in(paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| accounts_present(path))
}

/// Read and parse one config file. A missing default candidate is not an
/// issue (there is simply no file yet); a missing explicit path, an
/// unreadable file, and invalid TOML are reported with the file's role
/// (`tmail config` / `Himalaya config`) so the user knows which file to
/// fix. `None` when there is no usable document.
fn read_doc(path: Option<&Path>, role: &str, issues: &mut LoadIssues) -> Option<toml::Value> {
    let path = path?;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            issues.push(format!(
                "{role} {} could not be read: {err}",
                path.display()
            ));
            return None;
        }
    };
    match toml::from_str::<toml::Value>(&text) {
        Ok(doc) => Some(doc),
        Err(err) => {
            // The error text can quote a fragment of the offending line;
            // run it through the sanitizer so a secret can never surface.
            issues.push(format!(
                "{role} {} is not valid TOML: {}",
                path.display(),
                sanitize(&err.to_string())
            ));
            None
        }
    }
}

/// Whether the config file at `path` holds at least one account
/// (ADR 0003 §3.1: the first-run wizard triggers when no file was found,
/// or when the file's `[accounts]` table is missing or empty). A missing
/// or unreadable file reports `false`.
pub fn accounts_present(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
        return false;
    };
    doc.get("accounts")
        .and_then(toml::Value::as_table)
        .map(|table| !table.is_empty())
        .unwrap_or(false)
}

/// Tmail's own config locations, in preference order: `$XDG_CONFIG_HOME`
/// first, then the XDG default, then the platform user-config directory
/// (what the `dirs` conventions resolve on macOS and Windows).
fn tmail_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(xdg).join("tmail/config.toml"));
    }
    let Some(home) = crate::domain::paths::home_dir() else {
        return candidates;
    };
    candidates.push(home.join(".config/tmail/config.toml"));
    if cfg!(target_os = "macos") {
        candidates.push(home.join("Library/Application Support/tmail/config.toml"));
    } else if cfg!(windows) {
        candidates.push(home.join("AppData/Roaming/tmail/config.toml"));
    }
    candidates
}

/// The Himalaya config layers, lowest precedence first, deduplicated:
/// the platform user-config directory (what the `dirs` conventions and
/// thus the Himalaya CLI resolve), the XDG `~/.config` path, and the
/// `~/.himalayarc` override. Himalaya 3 deep-merges every existing layer.
pub(crate) fn himalaya_layer_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = platform_config_dir() {
        paths.push(dir.join("himalaya/config.toml"));
    }
    if let Some(home) = crate::domain::paths::home_dir() {
        paths.push(home.join(".config/himalaya/config.toml"));
        paths.push(home.join(".himalayarc"));
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    paths
        .into_iter()
        .filter(|path| {
            let normalized = normalize_path(path);
            if seen.contains(&normalized) {
                false
            } else {
                seen.push(normalized);
                true
            }
        })
        .collect()
}

/// The platform user-config directory, matching the `dirs` conventions
/// the Himalaya CLI uses: `~/Library/Application Support` on macOS,
/// `$XDG_CONFIG_HOME` or `~/.config` on the other Unixes, `%APPDATA%` on
/// Windows.
fn platform_config_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        return crate::domain::paths::home_dir()
            .map(|home| home.join("Library/Application Support"));
    }
    if cfg!(windows) {
        return std::env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::domain::paths::home_dir().map(|home| home.join(".config")))
}

/// A path made comparable: canonical when it exists, absolute otherwise.
fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Deep-merge `overlay` onto `base`: tables merge key by key, every other
/// value is replaced. This mirrors the Himalaya CLI's own layer merge and
/// never reorders the base's keys.
fn merge_toml(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(slot) => merge_toml(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// The `[tmail].himalaya_config` path, when the tmail file names one. A
/// leading `~` is expanded here (never through a shell); a missing path is
/// still returned so the backend forwards it and the real error surfaces.
fn configured_himalaya_path(tmail_doc: Option<&toml::Value>) -> Option<PathBuf> {
    let raw = tmail_doc?
        .get("tmail")?
        .get("himalaya_config")?
        .as_str()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    Some(expand_home(&path).unwrap_or(path))
}

/// Parse the shared TOML into a [`Config`], tolerating any Himalaya
/// content. Kept for tests and the wizard's validation, which build a
/// single document carrying both the `[tmail]` and `[accounts]` tables;
/// production loading goes through [`parse_docs`] and two files.
pub fn parse(text: &str, path: Option<PathBuf>) -> Config {
    parse_with_issues(text, path).0
}
/// The value at `path` under `[tmail]` (`&["ui", "clock"]` walks
/// `[tmail.ui].clock`): the shared traversal of the field parsers.
fn tmail_value<'a>(tmail: Option<&'a toml::Value>, path: &[&str]) -> Option<&'a toml::Value> {
    let mut node = tmail;
    for key in path {
        node = node.and_then(|value| value.get(key));
    }
    node
}

/// The same walk, ending in the value's own table (map order preserved).
fn tmail_table<'a>(tmail: Option<&'a toml::Value>, path: &[&str]) -> Option<&'a toml::Table> {
    tmail_value(tmail, path).and_then(toml::Value::as_table)
}

/// One boolean setting with a `default`: a present value must be
/// `true`/`false`, anything else is reported (`"must be true or false;
/// using <default>"`) and the default applies; an absent key is silent.
/// The skeleton shared by `mouse`, `[tmail.ui].clock`, and
/// `[tmail.mail].page_size_auto`.
fn get_bool(
    value: Option<&toml::Value>,
    default: bool,
    label: &str,
    issues: &mut LoadIssues,
) -> bool {
    match value.map(toml::Value::as_bool) {
        None => default, // absent key: no issue
        Some(Some(on)) => on,
        Some(None) => {
            issues.push(format!("{label} must be true or false; using {default}"));
            default
        }
    }
}

/// One non-negative integer setting: `Ok(Some(n))` when present and
/// valid, `Ok(None)` when the key is absent, and invalid values reported
/// via `issues` and returned as `Err(())` (the caller keeps its default).
fn get_nonneg_int(
    value: Option<&toml::Value>,
    not_integer: String,
    invalid: impl FnOnce(i64) -> String,
    issues: &mut LoadIssues,
) -> Result<Option<i64>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.as_integer() {
        Some(n) if n >= 0 => Ok(Some(n)),
        Some(n) => {
            issues.push(invalid(n));
            Err(())
        }
        None => {
            issues.push(not_integer);
            Err(())
        }
    }
}

/// Parse the shared TOML, collecting every detected problem. An invalid
/// value still falls back to its default so the rest of the file is
/// honored; the issue list is what startup reports (plan §17: all issues
/// together, sanitized).
pub fn parse_with_issues(text: &str, path: Option<PathBuf>) -> (Config, LoadIssues) {
    parse_with_account(text, path, None)
}

/// [`parse_with_issues`] with an explicit account selection (ticket c0n0):
/// `Some(name)` overrides `[tmail].account` before the default-account
/// fallback, so the alias/email/display-name resolution targets the
/// account the switcher confirmed.
///
/// The single `text` is parsed as both documents: this keeps the wizard's
/// post-write validation and the parser tests working on a legacy-shaped
/// file. Production loading goes through [`parse_docs`] with the two real
/// files.
pub fn parse_with_account(
    text: &str,
    path: Option<PathBuf>,
    account_override: Option<&str>,
) -> (Config, LoadIssues) {
    let mut issues = LoadIssues::default();
    let doc = match toml::from_str::<toml::Value>(text) {
        Ok(doc) => doc,
        Err(err) => {
            // The error text can quote a fragment of the offending line;
            // run it through the sanitizer so a secret can never surface.
            issues.push(format!(
                "config file is not valid TOML: {}",
                sanitize(&err.to_string())
            ));
            let config = Config {
                path: path.clone(),
                himalaya_paths: path.clone().into_iter().collect(),
                tmail_path: path,
                ..Config::default()
            };
            return (config, issues);
        }
    };
    let (config, mut parsed) = parse_docs(
        Some(&doc),
        Some(&doc),
        path.clone(),
        path.into_iter().collect(),
        account_override,
    );
    issues.append(&mut parsed);
    (config, issues)
}

/// Parse the two documents a split configuration yields: the `[tmail]`
/// options from tmail's own file, and accounts, identity, aliases and the
/// root signature fallbacks from the Himalaya file. `None` on either side
/// keeps its defaults.
fn parse_docs(
    tmail_doc: Option<&toml::Value>,
    himalaya_doc: Option<&toml::Value>,
    tmail_path: Option<PathBuf>,
    himalaya_paths: Vec<PathBuf>,
    account_override: Option<&str>,
) -> (Config, LoadIssues) {
    // A missing document is an empty table, so the walkers below stay
    // uniform.
    let empty = toml::Value::Table(toml::Table::new());
    let himalaya = himalaya_doc.unwrap_or(&empty);
    let mut config = Config {
        path: himalaya_paths.first().cloned(),
        himalaya_paths,
        tmail_path,
        ..Config::default()
    };
    let mut issues = LoadIssues::default();
    let tmail = tmail_doc.and_then(|doc| doc.get("tmail"));

    if let Some(account) = tmail
        .and_then(|tmail| tmail.get("account"))
        .and_then(toml::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    {
        config.account = Some(account);
    }
    // The runtime override wins over the file (ticket c0n0): the session
    // was rebuilt for exactly this account.
    if let Some(account) = account_override.filter(|value| !value.is_empty()) {
        config.account = Some(account.to_owned());
    }
    config.mouse = get_bool(
        tmail_value(tmail, &["mouse"]),
        false,
        "[tmail].mouse",
        &mut issues,
    );
    config.mail.page_size_auto = get_bool(
        tmail_value(tmail, &["mail", "page_size_auto"]),
        true,
        "[tmail.mail].page_size_auto",
        &mut issues,
    );
    parse_page_size(tmail, &mut config, &mut issues);
    parse_refresh_interval(tmail, &mut config, &mut issues);
    parse_backend_concurrency(tmail, &mut config, &mut issues);
    parse_autosave_delay(tmail, &mut config, &mut issues);
    parse_editor(tmail, &mut config, &mut issues);
    parse_theme(tmail, &mut config, &mut issues);
    parse_theme_tables(tmail, &mut config, &mut issues);
    parse_keybindings(tmail, &mut config, &mut issues);
    parse_downloads_dir(tmail, &mut config, &mut issues);
    parse_ui_clock(tmail, &mut config, &mut issues);
    parse_view_mode(tmail, &mut config, &mut issues);
    parse_status_timeout(tmail, &mut config, &mut issues);
    parse_notifications(tmail, &mut config, &mut issues);
    parse_cache_limits(tmail, &mut config, &mut issues);
    parse_signature_defaults(himalaya, &mut config, &mut issues);

    // Without `[tmail].account`, drive the account himalaya itself would
    // pick (no `-a` is forwarded): the one marked `default = true`, else
    // the sole account. The alias table is per-account, so role resolution
    // stays dark until this matches (real-config finding: a `default =
    // true` Gmail account with mailbox aliases resolved nothing).
    if config.account.is_none() {
        config.account = default_account(himalaya);
    }
    if let Some(account) = config.account.as_deref() {
        let entries = himalaya
            .get("accounts")
            .and_then(|accounts| accounts.get(account));
        let exists = entries.is_some();
        if !exists {
            let selector = if account_override.is_some() {
                "the requested account"
            } else {
                "[tmail].account"
            };
            issues.push(format!(
                "{selector} selects {account:?} but [accounts.{account}] does not exist in the Himalaya config"
            ));
        }
        config.aliases = aliases_for(himalaya, account, &mut issues);
        config.account_email = account_field(himalaya, account, "email", &mut issues);
        config.account_display_name = account_field(himalaya, account, "display-name", &mut issues);
        if let Some(signature) = account_field(himalaya, account, "signature", &mut issues) {
            config.account_signature = Some(signature);
        }
        if let Some(delimiter) = account_field(himalaya, account, "signature-delim", &mut issues) {
            config.signature_delim = delimiter;
        }
    }
    (config, issues)
}

fn parse_page_size(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let value = tmail_value(tmail, &["mail", "page_size"]);
    let invalid = |n: i64| {
        format!(
            "[tmail.mail].page_size must be a positive integer, not {n}; using {DEFAULT_PAGE_SIZE}"
        )
    };
    match get_nonneg_int(
        value,
        format!("[tmail.mail].page_size must be an integer; using {DEFAULT_PAGE_SIZE}"),
        invalid,
        issues,
    ) {
        Err(()) | Ok(None) => {}
        Ok(Some(size)) if size > 0 => config.mail.page_size = size as usize,
        Ok(Some(size)) => issues.push(invalid(size)),
    }
}

fn parse_refresh_interval(
    tmail: Option<&toml::Value>,
    config: &mut Config,
    issues: &mut LoadIssues,
) {
    let Some(value) = tmail_value(tmail, &["mail", "refresh_interval_seconds"]) else {
        return;
    };
    match value.as_integer() {
        // Explicit 0 disables the timer; a negative value is nonsense and
        // must never become a busy loop (plan §17: invalid values report),
        // but turns the timer off instead of keeping the default period.
        Some(seconds) if seconds >= 0 => config.mail.refresh_interval_seconds = seconds as u64,
        Some(seconds) => {
            issues.push(format!(
                "[tmail.mail].refresh_interval_seconds must be ≥ 0, not {seconds}; using 0 (disabled)"
            ));
            config.mail.refresh_interval_seconds = 0;
        }
        None => issues.push(format!(
            "[tmail.mail].refresh_interval_seconds must be an integer; using {DEFAULT_REFRESH_INTERVAL_SECONDS}"
        )),
    }
}

fn parse_backend_concurrency(
    tmail: Option<&toml::Value>,
    config: &mut Config,
    issues: &mut LoadIssues,
) {
    let value = tmail_value(tmail, &["mail", "max_concurrent_backend_calls"]);
    let not_integer = format!(
        "[tmail.mail].max_concurrent_backend_calls must be an integer; \
         using {DEFAULT_MAX_CONCURRENT_BACKEND_CALLS}"
    );
    let invalid = |n: i64| {
        format!(
            "[tmail.mail].max_concurrent_backend_calls must be between \
             {MIN_CONCURRENT_BACKEND_CALLS} and {MAX_CONCURRENT_BACKEND_CALLS}, \
             not {n}; using {DEFAULT_MAX_CONCURRENT_BACKEND_CALLS}"
        )
    };
    match get_nonneg_int(value, not_integer, invalid, issues) {
        Err(()) | Ok(None) => {}
        Ok(Some(n))
            if (MIN_CONCURRENT_BACKEND_CALLS as i64..=MAX_CONCURRENT_BACKEND_CALLS as i64)
                .contains(&n) =>
        {
            config.mail.max_concurrent_backend_calls = n as usize;
        }
        Ok(Some(n)) => issues.push(invalid(n)),
    }
}

fn parse_autosave_delay(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let value = tmail_value(tmail, &["composer", "autosave_delay_ms"]);
    let fallback = format!("; using {DEFAULT_AUTOSAVE_DELAY_MS}");
    let not_integer = format!("[tmail.composer].autosave_delay_ms must be an integer{fallback}");
    match get_nonneg_int(value, not_integer, |delay| {
        format!(
            "[tmail.composer].autosave_delay_ms must be between {AUTOSAVE_DELAY_MIN_MS} and {AUTOSAVE_DELAY_MAX_MS} ms, not {delay}{fallback}"
        )
    }, issues) {
        Err(()) | Ok(None) => {}
        Ok(Some(delay))
            if (AUTOSAVE_DELAY_MIN_MS as i64..=AUTOSAVE_DELAY_MAX_MS as i64).contains(&delay) =>
        {
            config.composer.autosave_delay_ms = delay as u64;
        }
        Ok(Some(delay)) => issues.push(format!(
            "[tmail.composer].autosave_delay_ms must be between {AUTOSAVE_DELAY_MIN_MS} and {AUTOSAVE_DELAY_MAX_MS} ms, not {delay}{fallback}"
        )),
    }
}

/// `[tmail.cache]` (ticket haeb): limits for the viewed-message cache.
/// `max_messages = 0` disables message caching; the summary/page cache
/// itself is tiny and always on.
fn parse_cache_limits(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(table) = tmail_table(tmail, &["cache"]) else {
        return;
    };
    for (key, value) in table {
        match key.as_str() {
            "max_messages" => match value.as_integer() {
                Some(count) if count >= 0 => config.cache.max_messages = count as usize,
                _ => issues.push(String::from(
                    "[tmail.cache].max_messages must be a non-negative integer",
                )),
            },
            "max_bytes" => match value.as_integer() {
                Some(bytes) if bytes >= 0 => config.cache.max_bytes = bytes as u64,
                _ => issues.push(String::from(
                    "[tmail.cache].max_bytes must be a non-negative integer",
                )),
            },
            other => issues.push(format!(
                "[tmail.cache].{other} is unknown (known: max_messages, max_bytes)"
            )),
        }
    }
}

/// Root-level signature fallbacks. Himalaya lets `signature` and
/// `signature-delim` live at the root and applies them when the selected
/// account sets neither; Tmail mirrors that layering. An absent key is
/// silent, a non-string is reported and ignored, and an empty string
/// means "no signature" (or the RFC default delimiter for the delim key).
fn parse_signature_defaults(doc: &toml::Value, config: &mut Config, issues: &mut LoadIssues) {
    if let Some(signature) = root_string(doc.get("signature"), "signature", issues) {
        config.account_signature = Some(signature);
    }
    if let Some(delimiter) = root_string(doc.get("signature-delim"), "signature-delim", issues) {
        config.signature_delim = delimiter;
    }
}

/// One optional root string: absent is `None` without an issue, a
/// non-string is reported and ignored, and an empty string is treated as
/// absent.
fn root_string(
    value: Option<&toml::Value>,
    label: &str,
    issues: &mut LoadIssues,
) -> Option<String> {
    let value = value?;
    match value.as_str() {
        Some(text) if !text.is_empty() => Some(text.to_owned()),
        Some(_) => None,
        None => {
            issues.push(format!("{label} must be a string"));
            None
        }
    }
}

/// `[tmail.ui].clock` (ticket w7f5): show the top-right date/time clock.
/// Off by default.
fn parse_ui_clock(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    config.ui.clock = get_bool(
        tmail_value(tmail, &["ui", "clock"]),
        false,
        "[tmail.ui].clock",
        issues,
    );
}

/// `[tmail].view_mode` (Gmail-style list density): `"compact"` (default)
/// or `"comfortable"`. Anything else is reported and the default applies.
fn parse_view_mode(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(value) = tmail.and_then(|tmail| tmail.get("view_mode")) else {
        return;
    };
    config.view_mode = match value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match ViewMode::parse(name) {
            Some(mode) => mode,
            None => {
                issues.push(format!(
                    "[tmail].view_mode {name:?} is unknown (known: compact, comfortable); using \"compact\""
                ));
                ViewMode::Compact
            }
        },
        None => {
            issues.push(String::from(
                "[tmail].view_mode must be \"compact\" or \"comfortable\"; using \"compact\"",
            ));
            ViewMode::Compact
        }
    };
}

/// `[tmail.themes.<name>]` (ticket z0s4): additional named themes for
/// runtime switching with `t`. Each table holds the same color tokens as
/// `[tmail.theme]` (minus `name`, which the table's key already carries);
/// values are validated and normalized exactly like `[tmail.theme]`
/// colors, unknown tokens are reported, and the cycle order is the
/// parser's table iteration order (alphabetical by name).
fn parse_theme_tables(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(themes) = tmail
        .and_then(|tmail| tmail.get("themes"))
        .and_then(|themes| themes.as_table())
    else {
        return;
    };
    for (name, value) in themes {
        let Some(table) = value.as_table() else {
            issues.push(format!("[tmail.themes.{name}] must be a table"));
            continue;
        };
        if name.is_empty() {
            issues.push(String::from("[tmail.themes] names must not be empty"));
            continue;
        }
        let mut overrides = Vec::new();
        for (key, value) in table {
            if !THEME_TOKENS.contains(&key.as_str()) {
                issues.push(format!(
                    "[tmail.themes.{name}].{key} is unknown (known tokens: {})",
                    THEME_TOKENS.join(", ")
                ));
                continue;
            }
            if let Some(normalized) =
                parse_color_entry(value, &format!("[tmail.themes.{name}].{key}"), issues)
            {
                overrides.push((key.clone(), normalized));
            }
        }
        config.theme.tables.push((name.clone(), overrides));
    }
}

/// One `(token, hex)` color override shared by `[tmail.theme]` and the
/// `[tmail.themes.<name>]` tables: the value must be a string carrying a
/// valid hex color; anything else reports `label must be a hex color like
/// "#4e86dd"`. `Ok(normalized)` on success.
fn parse_color_entry(value: &toml::Value, label: &str, issues: &mut LoadIssues) -> Option<String> {
    match value.as_str().and_then(parse_hex_color) {
        Some(normalized) => Some(normalized),
        None => {
            issues.push(format!("{label} must be a hex color like \"#4e86dd\""));
            None
        }
    }
}

/// `[tmail.keybindings.<context>]` (configurable keybindings): each table
/// maps action names to one key spec or a list of them. Values stay raw —
/// action names, key specs, conflicts, and the structural non-empty rule
/// are validated by `input::keymap::KeyMap::build`, which reports its
/// findings as fatal errors (this list) or startup warnings. Only the
/// shape is checked here: a context must be a table, an action value must
/// be a string or an array of strings.
fn parse_keybindings(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(bindings) = tmail
        .and_then(|tmail| tmail.get("keybindings"))
        .and_then(|bindings| bindings.as_table())
    else {
        return;
    };
    for (context, value) in bindings {
        let Some(table) = value.as_table() else {
            issues.push(format!("[tmail.keybindings.{context}] must be a table"));
            continue;
        };
        if context.is_empty() {
            issues.push(String::from(
                "[tmail.keybindings] context names must not be empty",
            ));
            continue;
        }
        let mut entries = Vec::new();
        for (action, value) in table {
            let specs = match value {
                toml::Value::String(spec) => vec![spec.clone()],
                toml::Value::Array(specs) => {
                    // One non-string entry reports and drops the whole
                    // action's binding.
                    let collected: Option<Vec<String>> = specs
                        .iter()
                        .map(|spec| spec.as_str().map(String::from))
                        .collect();
                    let Some(parsed) = collected else {
                        issues.push(format!(
                            "[tmail.keybindings.{context}].{action} must be a key \
                             spec string or an array of them"
                        ));
                        continue;
                    };
                    parsed
                }
                _ => {
                    issues.push(format!(
                        "[tmail.keybindings.{context}].{action} must be a key spec string \
                         or an array of them"
                    ));
                    continue;
                }
            };
            entries.push((action.clone(), specs));
        }
        config.keybindings.push(KeybindingTable {
            context: context.clone(),
            entries,
        });
    }
}

/// `[tmail].status_timeout` (ticket h1d7): seconds a status message stays
/// up before it fades out and clears; `0` (the default) keeps a message
/// until the next one replaces it. A negative value is nonsense and must
/// never become a busy timer (plan §17: invalid values report).
fn parse_status_timeout(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(value) = tmail.and_then(|tmail| tmail.get("status_timeout")) else {
        return;
    };
    match value.as_integer() {
        Some(seconds) if seconds >= 0 => config.status_timeout = seconds as u64,
        Some(seconds) => issues.push(format!(
            "[tmail].status_timeout must be ≥ 0, not {seconds}; using 0 (disabled)"
        )),
        None => issues.push(String::from(
            "[tmail].status_timeout must be an integer; using 0 (disabled)",
        )),
    }
}

/// `[tmail].notifications` (ticket b28p): `"off"` (default), `"bell"`, or
/// `"on"`. Anything else is reported and the default applies.
fn parse_notifications(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(value) = tmail.and_then(|tmail| tmail.get("notifications")) else {
        return;
    };
    config.notifications = match value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match Notifications::parse(name) {
            Some(notifications) => notifications,
            None => {
                issues.push(format!(
                    "[tmail].notifications {name:?} is unknown (known: off, bell, on); using \"off\""
                ));
                Notifications::Off
            }
        },
        None => {
            issues.push(String::from(
                "[tmail].notifications must be \"off\", \"bell\", or \"on\"; using \"off\"",
            ));
            Notifications::Off
        }
    };
}

/// `[tmail.composer].editor`: `"builtin"`, `"$EDITOR"`, or an explicit
/// command (program + arguments, resolved without a shell — plan §14).
fn parse_editor(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(value) = tmail
        .and_then(|tmail| tmail.get("composer"))
        .and_then(|composer| composer.get("editor"))
    else {
        return;
    };
    let Some(editor) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        issues.push(String::from(
            "[tmail.composer].editor must be a non-empty string; using \"builtin\"",
        ));
        return;
    };
    match validate_editor(editor) {
        Ok(()) => {
            config.composer.editor = editor.to_owned();
            config.composer.editor_command = resolve_editor_command(editor);
        }
        Err(problem) => {
            issues.push(format!(
                "[tmail.composer].editor: {problem}; using \"builtin\""
            ));
        }
    }
}

/// Resolve an editor value into an argv (Phase 11.4): `"builtin"` is the
/// builtin editor (`None`); `"$EDITOR"` resolves from the environment;
/// anything else is program + arguments split on whitespace, spawned
/// directly — never a shell (plan §14 step 4). This split *is* one half
/// of the argv-only invariant [`validate_plain_command`] enforces: the
/// grammar lives in these two places together, and a change (quoted
/// paths, ticket hkmh) must land in both.
pub fn resolve_editor_command(editor: &str) -> Option<Vec<String>> {
    match editor {
        "builtin" => None,
        "$EDITOR" => std::env::var_os("EDITOR").map(|value| {
            value
                .to_string_lossy()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        }),
        _ => Some(editor.split_whitespace().map(str::to_owned).collect()),
    }
}

fn validate_editor(editor: &str) -> Result<(), String> {
    validate_editor_with(
        editor,
        std::env::var("EDITOR")
            .ok()
            .filter(|value| !value.is_empty()),
    )
}

fn validate_editor_with(editor: &str, editor_env: Option<String>) -> Result<(), String> {
    if editor == "builtin" {
        return Ok(());
    }
    if editor == "$EDITOR" {
        return editor_env
            .map(|_| ())
            .ok_or_else(|| String::from("$EDITOR is not set in the environment"));
    }
    // Explicit command: the shared plain-command rule (Tmail never
    // spawns a shell), with this caller's subject prefix in errors.
    validate_plain_command(editor, "the [tmail.composer].editor setting")
}

/// The punctuation an argv-only plain command may carry beyond Unicode
/// alphanumerics and the whitespace separator: the characters real
/// flags, paths, and secret commands need (`-`, `_`, `.`, `/`, `:`, `=`,
/// `+`, `@`). Everything with shell meaning — globs, quotes, backslash,
/// `$`, `~`, redirections, pipes, control characters — is refused, so a
/// future grammar change (quoted paths, ticket hkmh) can only widen this
/// set deliberately, on the record.
const PLAIN_COMMAND_PUNCTUATION: [char; 8] = ['-', '_', '.', '/', ':', '=', '+', '@'];

/// One plain command line (editor setting, `password.cmd`). Invariant
/// (ticket x4gj): *argv-only* — the command splits on whitespace into a
/// program plus arguments (see [`resolve_editor_command`]) and every
/// argument is passed to the spawned process verbatim: no shell, no
/// quoting, no expansion of any character. The check is an allowlist,
/// not the old metacharacter denylist: characters outside Unicode
/// alphanumerics, whitespace, and [`PLAIN_COMMAND_PUNCTUATION`] are
/// refused, with the offending character named. A config the old
/// denylist accepted with a glob, `~`, or `$HOME` now fails on purpose —
/// argv-only spawn never honored those spellings, so accepting them
/// would silently betray what the user wrote. The program must also
/// exist — found as an absolute/local path or on PATH. Err carries a
/// full user-facing message prefixed with `subject`.
pub fn validate_plain_command(command: &str, subject: &str) -> Result<(), String> {
    if let Some(ch) = command.chars().find(|ch| {
        !ch.is_alphanumeric() && !ch.is_whitespace() && !PLAIN_COMMAND_PUNCTUATION.contains(ch)
    }) {
        return Err(format!(
            "{subject} must be an argv-only command (program plus whitespace-separated \
             arguments, spawned without a shell; no quoting, globs, or expansion): \
             character {ch:?} is not allowed"
        ));
    }
    let Some(program) = command.split_whitespace().next() else {
        return Err(format!("{subject} is empty"));
    };
    if program_exists(program) {
        Ok(())
    } else if program.contains('/') {
        Err(format!("{subject}: program {program:?} does not exist"))
    } else {
        Err(format!(
            "{subject}: program {program:?} was not found on PATH"
        ))
    }
}

/// Whether `program` resolves as an executable: a direct path (anything
/// with a separator) must exist; otherwise each `PATH` entry is searched.
pub fn program_exists(program: &str) -> bool {
    crate::domain::paths::program_on_path_exists(program)
}

fn parse_theme(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(theme) = tmail.and_then(|tmail| tmail.get("theme")) else {
        return;
    };
    let Some(table) = theme.as_table() else {
        issues.push(String::from("[tmail.theme] must be a table"));
        return;
    };
    // The table walk is deterministic; a token written twice applies its
    // last occurrence (map iteration order), matching how a duplicate key
    // reads in the file.
    for (key, value) in table {
        match key.as_str() {
            "name" => match value.as_str() {
                Some(name) if THEME_NAMES.contains(&name) => config.theme.name = name.to_owned(),
                Some(name) => issues.push(format!(
                    "[tmail.theme].name {name:?} is unknown (known: {})",
                    THEME_NAMES.join(", ")
                )),
                None => issues.push(String::from("[tmail.theme].name must be a string")),
            },
            token if THEME_TOKENS.contains(&token) => {
                if let Some(normalized) =
                    parse_color_entry(value, &format!("[tmail.theme].{token}"), issues)
                {
                    config
                        .theme
                        .overrides
                        .push((String::from(token), normalized));
                }
            }
            other => issues.push(format!(
                "[tmail.theme].{other} is unknown (known tokens: {})",
                THEME_TOKENS.join(", ")
            )),
        }
    }
}

fn parse_downloads_dir(tmail: Option<&toml::Value>, config: &mut Config, issues: &mut LoadIssues) {
    let Some(present) = tmail
        .and_then(|tmail| tmail.get("attachments"))
        .and_then(|attachments| attachments.get("downloads_dir"))
    else {
        return;
    };
    // Never silent: a malformed value must be reported, not ignored.
    let Some(value) = present.as_str() else {
        issues.push(String::from(
            "[tmail.attachments].downloads_dir must be a string",
        ));
        return;
    };
    if value.is_empty() {
        issues.push(String::from(
            "[tmail.attachments].downloads_dir must not be empty",
        ));
        return;
    }
    let dir = PathBuf::from(value);
    match validate_downloads_dir(&dir) {
        Ok(()) => config.downloads_dir = Some(dir),
        Err(problem) => issues.push(format!("[tmail.attachments].downloads_dir: {problem}")),
    }
}

/// `~`-aware sanity checks on the downloads directory (plan §17): it must
/// be absolute (or `~/…`) and, when it already exists, a directory. A
/// missing directory is fine — the save path creates it on demand.
fn validate_downloads_dir(dir: &Path) -> Result<(), String> {
    let text = dir.to_string_lossy();
    // Reject `~user` spellings up front: `expand_tilde` only understands the
    // bare `~` and `~/…` forms, so anything else starting with `~` would pass
    // here and silently stay literal downstream.
    if text != "~"
        && text
            .strip_prefix('~')
            .is_some_and(|rest| !rest.starts_with('/'))
    {
        return Err(format!(
            "{value:?} uses a ~-form other than ~ or ~/… (only those are expanded in Tmail, never via a shell)",
            value = text
        ));
    }
    // Absolute by the platform's own rules (`/…`, `~/…`, or a Windows
    // drive-absolute `C:\…`).
    if !text.starts_with('~') && !dir.is_absolute() {
        return Err(format!(
            "{value:?} must be an absolute path or start with ~/ (expanded in Tmail, never via a shell)",
            value = text
        ));
    }
    let Some(expanded) = expand_home(dir) else {
        return Err(String::from("uses ~ but $HOME is not set"));
    };
    if expanded.is_file() {
        return Err(format!(
            "{} exists and is a file, not a directory",
            expanded.display()
        ));
    }
    Ok(())
}

/// Expand a leading `~` with `$HOME` (plan §15: expansion in Tmail, never
/// through a shell). `None` when `~` is used but `$HOME` is missing.
fn expand_home(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    if !text.starts_with('~') {
        return Some(path.to_path_buf());
    }
    home_dir().map(|home| expand_tilde(path, Some(&home)))
}

/// The account himalaya would pick without an explicit selection: the
/// `[accounts]` entry marked `default = true`, else the sole account when
/// the table holds exactly one. `None` (several accounts, no default)
/// leaves role resolution off rather than guessing.
fn default_account(doc: &toml::Value) -> Option<String> {
    let accounts = doc.get("accounts")?.as_table()?;
    if let Some((name, _)) = accounts
        .iter()
        .find(|(_, account)| account.get("default").and_then(toml::Value::as_bool) == Some(true))
    {
        return Some(name.clone());
    }
    if accounts.len() == 1 {
        return accounts.keys().next().cloned();
    }
    None
}

/// One string field of `[accounts.<account>]`. A non-string value is
/// reported as a config issue and ignored, matching "forgiving in shape,
/// never silent".
fn account_field(
    doc: &toml::Value,
    account: &str,
    field: &str,
    issues: &mut LoadIssues,
) -> Option<String> {
    // An absent entry is not a problem (optional field); a present,
    // non-string one is.
    let present = doc
        .get("accounts")
        .and_then(|accounts| accounts.get(account))
        .and_then(|account| account.get(field));
    let value = present?;
    match value.as_str().filter(|value| !value.is_empty()) {
        Some(value) => Some(value.to_owned()),
        None => {
            issues.push(format!(
                "[accounts.{account}].{field} must be a non-empty string"
            ));
            None
        }
    }
}

/// `[accounts.<account>.mailbox.alias]` entries, keeping only string
/// values; non-string values are reported as config issues.
fn aliases_for(
    doc: &toml::Value,
    account: &str,
    issues: &mut LoadIssues,
) -> HashMap<String, String> {
    doc.get("accounts")
        .and_then(|accounts| accounts.get(account))
        .and_then(|account| account.get("mailbox"))
        .and_then(|mailbox| mailbox.get("alias"))
        .and_then(|alias| alias.as_table())
        .map(|table| {
            let mut aliases = HashMap::new();
            for (key, value) in table {
                match value.as_str() {
                    Some(value) => {
                        aliases.insert(key.clone(), value.to_owned());
                    }
                    None => issues.push(format!(
                        "[accounts.{account}.mailbox.alias].{key} must be a string"
                    )),
                }
            }
            aliases
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_accounts_with_identity_and_default_flag() {
        let text = r#"
            [accounts.personal]
            default = true
            email = "me@example.org"
            display-name = "Personal Mail"

            [accounts.work]
            email = "w@example.net"
        "#;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let accounts = list_accounts(&path);
        assert_eq!(accounts.len(), 2);
        let work = accounts.iter().find(|a| a.name == "work").unwrap();
        assert_eq!(work.email.as_deref(), Some("w@example.net"));
        assert_eq!(work.display_name, None);
        assert!(!work.is_default);
        let personal = accounts.iter().find(|a| a.name == "personal").unwrap();
        assert!(personal.is_default);
        // The label prefers the email (the unique identity; display
        // names are commonly shared), then the display name, then the
        // raw name.
        assert_eq!(personal.label(), "me@example.org");
        assert_eq!(work.label(), "w@example.net");
    }

    #[test]
    fn label_falls_back_to_display_name_then_the_raw_name() {
        let display_only = AccountEntry {
            name: String::from("backup"),
            email: None,
            display_name: Some(String::from("Backup Mail")),
            is_default: false,
        };
        assert_eq!(display_only.label(), "Backup Mail");
        let bare = AccountEntry {
            name: String::from("bare"),
            email: None,
            display_name: None,
            is_default: false,
        };
        assert_eq!(bare.label(), "bare");
    }

    #[test]
    fn list_accounts_on_missing_or_broken_file_is_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(list_accounts(&dir.path().join("absent.toml")).is_empty());
        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "not [ valid").unwrap();
        assert!(list_accounts(&broken).is_empty());
        // An existing file without an `[accounts]` table too.
        let plain = dir.path().join("plain.toml");
        std::fs::write(&plain, "[tmail]\naccount = \"x\"\n").unwrap();
        assert!(list_accounts(&plain).is_empty());
    }

    #[test]
    fn malformed_account_fields_and_aliases_are_reported_not_ignored() {
        let text = r#"
            [accounts.a]
            email = 4
            display-name = true

            [accounts.a.mailbox.alias]
            inbox = 7

            [tmail]
            account = "a"
        "#;
        let (config, issues) = parse_with_account(text, None, None);
        assert_eq!(config.account_email, None);
        assert_eq!(config.account_display_name, None);
        assert!(config.aliases.is_empty());
        for fragment in [
            "[accounts.a].email must be a non-empty string",
            "[accounts.a].display-name must be a non-empty string",
            "[accounts.a.mailbox.alias].inbox must be a string",
        ] {
            assert!(
                issues.iter().any(|issue| issue.contains(fragment)),
                "missing {fragment:?} in {issues:?}"
            );
        }
    }

    #[test]
    fn signature_resolves_account_then_global_with_the_rfc_delimiter() {
        let text = r#"
            signature = "Global,\nFallback"
            signature-delim = "~~~\n"

            [accounts.work]
            default = true
            email = "w@example.net"
            signature = "С уважением,\nАнтон Кудрис"

            [tmail]
            account = "work"
        "#;
        let config = parse(text, None);
        // The account signature wins over the root fallback; the root
        // delimiter still applies because the account does not override it.
        assert_eq!(
            config.account_signature.as_deref(),
            Some("С уважением,\nАнтон Кудрис")
        );
        assert_eq!(config.signature_delim, "~~~\n");

        // Without an account-level signature the root one is the fallback,
        // and without any delimiter the RFC 3676 line is the default.
        let text = r#"
            signature = "Global,\nFallback"

            [accounts.work]
            email = "w@example.net"
        "#;
        let config = parse(text, None);
        assert_eq!(
            config.account_signature.as_deref(),
            Some("Global,\nFallback")
        );
        assert_eq!(config.signature_delim, "-- \n");
    }

    #[test]
    fn account_signature_delimiter_overrides_the_global_one() {
        let text = r#"
            signature-delim = "~~~\n"

            [accounts.work]
            email = "w@example.net"
            signature = "Work"
            signature-delim = "===\n"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account_signature.as_deref(), Some("Work"));
        assert_eq!(config.signature_delim, "===\n");
    }

    #[test]
    fn malformed_signature_values_are_reported_not_ignored() {
        let text = r#"
            signature = 4

            [accounts.work]
            email = "w@example.net"
            signature = true
            signature-delim = 5
        "#;
        let (config, issues) = parse_with_account(text, None, None);
        assert_eq!(config.account_signature, None);
        assert_eq!(config.signature_delim, "-- \n");
        for fragment in [
            "signature must be a string",
            "[accounts.work].signature must be a non-empty string",
            "[accounts.work].signature-delim must be a non-empty string",
        ] {
            assert!(
                issues.iter().any(|issue| issue.contains(fragment)),
                "missing {fragment:?} in {issues:?}"
            );
        }
    }

    #[test]
    fn malformed_downloads_dir_is_reported_not_ignored() {
        let text = r#"
            [accounts.a]
            email = "a@example.org"

            [tmail]
            account = "a"

            [tmail.attachments]
            downloads_dir = 50
        "#;
        let (_, issues) = parse_with_account(text, None, None);
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("downloads_dir must be a string")),
            "issues: {issues:?}"
        );

        let (_, issues) = parse_with_issues(
            r#"
            [accounts.a]
            email = "a@example.org"

            [tmail]
            account = "a"

            [tmail.attachments]
            downloads_dir = ""
            "#,
            None,
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("downloads_dir must not be empty")),
            "issues: {issues:?}"
        );
    }

    #[test]
    fn account_override_selects_the_target_account() {
        let text = r#"
            [accounts.a]
            email = "a@example.org"

            [accounts.b]
            email = "b@example.net"

            [accounts.b.mailbox.alias]
            inbox = "INBOX"

            [tmail]
            account = "a"
        "#;
        let (config, issues) = parse_with_account(text, None, Some("b"));
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.account.as_deref(), Some("b"));
        assert_eq!(config.account_email.as_deref(), Some("b@example.net"));
        assert_eq!(
            config.aliases.get("inbox").map(String::as_str),
            Some("INBOX")
        );
    }

    #[test]
    fn account_override_for_an_unknown_account_reports_and_resolves_nothing() {
        let text = r#"
            [accounts.a]
            email = "a@example.org"
        "#;
        let (config, issues) = parse_with_account(text, None, Some("ghost"));
        assert_eq!(config.account.as_deref(), Some("ghost"));
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("the requested account") && issue.contains("ghost")),
            "issues: {issues:?}"
        );
        assert_eq!(config.aliases, HashMap::new());
    }

    #[test]
    fn parses_tmail_section_and_aliases() {
        let text = r#"
            [accounts.probe]
            email = "probe@tmail.local"

            [accounts.probe.maildir]
            root = "~/tmp/tmail-probe-maildir"

            [accounts.probe.mailbox.alias]
            inbox = "INBOX"
            trash = "Archive"

            [tmail]
            account = "probe"

            [tmail.mail]
            page_size = 7
        "#;
        let config = parse(text, None);
        assert_eq!(config.account.as_deref(), Some("probe"));
        assert_eq!(config.mail.page_size, 7);
        assert_eq!(
            config.aliases.get("inbox").map(String::as_str),
            Some("INBOX")
        );
        assert_eq!(
            config.aliases.get("trash").map(String::as_str),
            Some("Archive")
        );
        assert_eq!(config.aliases.len(), 2);
    }

    #[test]
    fn minimal_file_yields_defaults() {
        let config = parse("", None);
        assert_eq!(config, Config::default());
        assert_eq!(config.mail.page_size, DEFAULT_PAGE_SIZE);
    }

    #[test]
    fn malformed_file_yields_defaults() {
        let config = parse("not [ valid toml", None);
        assert_eq!(config.account, None);
        assert_eq!(config.mail.page_size, DEFAULT_PAGE_SIZE);
        assert!(config.aliases.is_empty());
    }

    #[test]
    fn nonpositive_page_size_falls_back_to_default() {
        let text = "[tmail.mail]\npage_size = 0\n";
        assert_eq!(parse(text, None).mail.page_size, DEFAULT_PAGE_SIZE);
    }

    #[test]
    fn noninteger_page_size_message_reports_resolved_default() {
        // Ticket cgnm: the not-an-integer message must render the resolved
        // default, not the literal "{DEFAULT_PAGE_SIZE}".
        let text = "[tmail.mail]\npage_size = \"many\"\n";
        let (_, issues) = parse_with_issues(text, None);
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains(&format!("using {DEFAULT_PAGE_SIZE}"))),
            "issues: {issues:?}"
        );
    }

    /// The reported keys are the ones the parser actually reads (review
    /// 39): a doubled context prefix ([tmail.mail].mail.page_size,
    /// [tmail.composer].composer.editor) sent users off editing strings
    /// the parser never sees. Locked here so the labels cannot drift.
    #[test]
    fn issue_messages_name_keys_that_exist() {
        let text = concat!(
            "[tmail.mail]\npage_size_auto = \"yes\"\n",
            "[tmail.composer]\nautosave_delay_ms = 1\neditor = 3\n"
        );
        let (_, issues) = parse_with_issues(text, None);
        assert!(!issues.is_empty(), "the malformed keys reported something");
        for issue in &issues {
            assert!(
                !issue.contains("].mail.") && !issue.contains("].composer."),
                "doubled context prefix in: {issue}"
            );
            assert!(
                issue.contains("[tmail.mail].page_size_auto")
                    || issue.contains("[tmail.composer].autosave_delay_ms")
                    || issue.contains("[tmail.composer].editor"),
                "recognized key spelling in: {issue}"
            );
        }
    }

    #[test]
    fn page_size_auto_defaults_on_and_parses_both_ways() {
        // Ticket kjfq: auto-sized pages are the default; `page_size` is
        // only honored when the auto mode is switched off.
        let text = "[tmail.mail]\npage_size = 7\n";
        let config = parse(text, None);
        assert!(config.mail.page_size_auto);
        assert_eq!(config.mail.page_size, 7, "parsed even while ignored");

        let config = parse("[tmail.mail]\npage_size_auto = false\n", None);
        assert!(!config.mail.page_size_auto);

        let config = parse("[tmail.mail]\npage_size_auto = true\n", None);
        assert!(config.mail.page_size_auto);
    }

    #[test]
    fn nonboolean_page_size_auto_falls_back_to_default() {
        let text = "[tmail.mail]\npage_size_auto = \"yes\"\n";
        let (config, issues) = parse_with_issues(text, None);
        assert!(config.mail.page_size_auto, "default applies");
        assert!(!issues.is_empty(), "the problem is reported");
    }

    #[test]
    fn backend_concurrency_defaults_to_six_and_parses_values() {
        // Absent: the tuned default (issue 1v38): three interactive slots
        // and three background ones for previews and the timer refresh.
        let config = parse("", None);
        assert_eq!(config.mail.max_concurrent_backend_calls, 6);
        assert_eq!(foreground_permits(6), 3);
        assert_eq!(background_permits(6), 3);

        let text = "[tmail.mail]\nmax_concurrent_backend_calls = 10\n";
        let config = parse(text, None);
        assert_eq!(config.mail.max_concurrent_backend_calls, 10);
        assert_eq!((foreground_permits(10), background_permits(10)), (5, 5));
        // The reducer's rolling window: twice the background share, so
        // the default stays the shipped six (ticket 49eq).
        assert_eq!(max_in_flight_previews(10), 10);
        assert_eq!(max_in_flight_previews(6), 6);

        // Odd budgets lean interactive: ceil is the foreground share.
        assert_eq!((foreground_permits(7), background_permits(7)), (4, 3));
        assert_eq!(background_permits(2), 1, "the validated floor");
    }

    #[test]
    fn backend_concurrency_out_of_range_reports_and_falls_back() {
        // Below the floor a background pool of zero permits would park
        // previews and the timer refresh forever (ticket 49eq).
        for invalid_value in [0, 1, 17, 32] {
            let text = format!("[tmail.mail]\nmax_concurrent_backend_calls = {invalid_value}\n");
            let (config, issues) = parse_with_issues(&text, None);
            assert_eq!(
                config.mail.max_concurrent_backend_calls, DEFAULT_MAX_CONCURRENT_BACKEND_CALLS,
                "default applies for {invalid_value}"
            );
            assert!(
                issues.iter().any(|issue| issue.contains(&format!(
                    "must be between {MIN_CONCURRENT_BACKEND_CALLS} \
                         and {MAX_CONCURRENT_BACKEND_CALLS}, not {invalid_value}"
                ))),
                "issue reported for {invalid_value}: {issues:?}"
            );
        }
    }

    #[test]
    fn backend_concurrency_non_integer_reports() {
        let text = "[tmail.mail]\nmax_concurrent_backend_calls = \"lots\"\n";
        let (config, issues) = parse_with_issues(text, None);
        assert_eq!(
            config.mail.max_concurrent_backend_calls, DEFAULT_MAX_CONCURRENT_BACKEND_CALLS,
            "default applies"
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("must be an integer; using 6")),
            "issues: {issues:?}"
        );
    }

    #[test]
    fn refresh_interval_defaults_to_sixty_and_zero_disables() {
        // Absent: the plan default (Phase 9.4).
        assert_eq!(parse("", None).mail.refresh_interval_seconds, 60);
        // Explicit value wins; 0 disables the timer.
        let text = "[tmail.mail]\nrefresh_interval_seconds = 120\n";
        assert_eq!(parse(text, None).mail.refresh_interval_seconds, 120);
        let text = "[tmail.mail]\nrefresh_interval_seconds = 0\n";
        assert_eq!(parse(text, None).mail.refresh_interval_seconds, 0);
        // A negative value is nonsense: treated as disabled, never a loop.
        let text = "[tmail.mail]\nrefresh_interval_seconds = -5\n";
        assert_eq!(parse(text, None).mail.refresh_interval_seconds, 0);
        // Non-numeric falls back to the default.
        let text = "[tmail.mail]\nrefresh_interval_seconds = \"soon\"\n";
        assert_eq!(parse(text, None).mail.refresh_interval_seconds, 60);
    }

    #[test]
    fn downloads_dir_is_parsed_as_written() {
        // `~` is NOT expanded here; the backend expands it so the whole
        // path pipeline stays shell-free and testable (plan §15).
        let text = "[tmail.attachments]\ndownloads_dir = \"~/My Downloads\"\n";
        assert_eq!(
            parse(text, None).downloads_dir,
            Some(PathBuf::from("~/My Downloads"))
        );
        // Empty or non-string values fall back to None.
        assert_eq!(
            parse("[tmail.attachments]\ndownloads_dir = \"\"\n", None).downloads_dir,
            None
        );
        assert_eq!(
            parse("[tmail.attachments]\ndownloads_dir = 3\n", None).downloads_dir,
            None
        );
        assert_eq!(parse("", None).downloads_dir, None);
    }

    #[test]
    fn non_string_alias_values_are_ignored() {
        let text = r#"
            [tmail]
            account = "probe"

            [accounts.probe.mailbox.alias]
            inbox = 3
            trash = "Archive"
        "#;
        let config = parse(text, None);
        assert_eq!(config.aliases.len(), 1);
        assert_eq!(
            config.aliases.get("trash").map(String::as_str),
            Some("Archive")
        );
    }

    #[test]
    fn default_flag_account_resolves_aliases_without_tmail_section() {
        // The user-config shape that regressed: himalaya-style account with
        // `default = true` and mailbox aliases, no `[tmail]` section.
        let text = r#"
            [accounts.gmail]
            default = true
            email = "probe@example.org"
            display-name = "Tmail Probe"

            [accounts.gmail.imap]
            server = "imaps://imap.example.org:993"

            [accounts.gmail.mailbox.alias]
            inbox = "INBOX"
            sent = "[Gmail]/Sent Mail"
            drafts = "[Gmail]/Drafts"
            trash = "[Gmail]/Trash"
            archive = "[Gmail]/All Mail"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account.as_deref(), Some("gmail"));
        assert_eq!(
            config.aliases.get("drafts").map(String::as_str),
            Some("[Gmail]/Drafts")
        );
        assert_eq!(
            config.aliases.get("archive").map(String::as_str),
            Some("[Gmail]/All Mail")
        );
        assert_eq!(config.account_email.as_deref(), Some("probe@example.org"));
        assert_eq!(config.account_display_name.as_deref(), Some("Tmail Probe"));
    }

    #[test]
    fn sole_account_resolves_without_default_flag() {
        let text = r#"
            [accounts.probe]
            email = "probe@tmail.local"

            [accounts.probe.mailbox.alias]
            drafts = "Drafts"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account.as_deref(), Some("probe"));
        assert_eq!(
            config.aliases.get("drafts").map(String::as_str),
            Some("Drafts")
        );
    }

    #[test]
    fn several_accounts_without_default_stay_unresolved() {
        let text = r#"
            [accounts.one]
            email = "one@tmail.local"

            [accounts.two]
            default = false
            email = "two@tmail.local"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account, None);
        assert!(config.aliases.is_empty());
    }

    #[test]
    fn explicit_tmail_account_wins_over_default_flag() {
        let text = r#"
            [tmail]
            account = "two"

            [accounts.one]
            default = true
            email = "one@tmail.local"

            [accounts.one.mailbox.alias]
            inbox = "ONE Inbox"

            [accounts.two.mailbox.alias]
            inbox = "TWO Inbox"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account.as_deref(), Some("two"));
        assert_eq!(
            config.aliases.get("inbox").map(String::as_str),
            Some("TWO Inbox")
        );
    }

    #[test]
    fn account_identity_is_parsed_for_draft_from_headers() {
        let text = r#"
            [accounts.probe]
            email = "probe@tmail.local"
            display-name = "Tmail Probe"

            [tmail]
            account = "probe"
        "#;
        let config = parse(text, None);
        assert_eq!(config.account_email.as_deref(), Some("probe@tmail.local"));
        assert_eq!(config.account_display_name.as_deref(), Some("Tmail Probe"));
        // The sole account resolves even without `[tmail].account`, so the
        // draft `From` identity comes along.
        let config = parse("[accounts.probe]\nemail = \"probe@tmail.local\"\n", None);
        assert_eq!(config.account_email.as_deref(), Some("probe@tmail.local"));
    }

    // ── Phase 10.4: one-file completion and startup validation ──────────

    #[test]
    fn parses_the_reference_shape() {
        let text = r#"
            [tmail]
            account = "probe"
            mouse = true

            [tmail.mail]
            page_size = 50
            refresh_interval_seconds = 0

            [tmail.composer]
            editor = "builtin"
            autosave_delay_ms = 4000

            [tmail.attachments]
            downloads_dir = "~/Downloads"

            [tmail.theme]
            name = "default"

            [accounts.probe]
            email = "probe@tmail.local"
        "#;
        let (config, issues) = parse_with_issues(text, None);
        assert!(issues.is_empty(), "{issues:?}");
        assert!(config.mouse);
        assert_eq!(config.mail.page_size, 50);
        assert_eq!(config.mail.refresh_interval_seconds, 0);
        assert_eq!(config.composer.editor, "builtin");
        assert_eq!(config.composer.autosave_delay_ms, 4000);
        assert_eq!(config.theme.name, "default");
    }

    #[test]
    fn non_bool_mouse_reports_and_disables() {
        let (config, issues) = parse_with_issues("[tmail]\nmouse = \"yes\"\n", None);
        assert!(!config.mouse);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("mouse"));
    }

    #[test]
    fn out_of_bounds_autosave_delay_reports_and_falls_back() {
        for delay in [50_i64, 1_000_000] {
            let text = format!("[tmail.composer]\nautosave_delay_ms = {delay}\n");
            let (config, issues) = parse_with_issues(&text, None);
            assert_eq!(config.composer.autosave_delay_ms, DEFAULT_AUTOSAVE_DELAY_MS);
            assert_eq!(issues.len(), 1, "{delay}");
            assert!(issues[0].contains("autosave_delay_ms"));
        }
        let (config, issues) =
            parse_with_issues("[tmail.composer]\nautosave_delay_ms = 500\n", None);
        assert!(issues.is_empty());
        assert_eq!(config.composer.autosave_delay_ms, 500);
    }

    #[test]
    fn unknown_theme_name_reports() {
        let (config, issues) = parse_with_issues("[tmail.theme]\nname = \"solarized\"\n", None);
        assert_eq!(config.theme.name, "default");
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("solarized"));
    }

    #[test]
    fn editor_validation_covers_the_documented_shapes() {
        assert!(validate_editor_with("builtin", None).is_ok());
        assert!(validate_editor_with("$EDITOR", Some(String::from("nvim"))).is_ok());
        assert!(
            validate_editor_with("$EDITOR", None)
                .unwrap_err()
                .contains("$EDITOR is not set")
        );
        // Quotes and other non-argv characters are rejected: the command
        // is an argv-only line, spawned without a shell (ticket x4gj).
        assert!(
            validate_editor_with("nvim -c 'set nu'", None)
                .unwrap_err()
                .contains("argv-only")
        );
        // A plain command must resolve.
        assert!(
            validate_editor_with("definitely-not-a-real-program-xyz", None)
                .unwrap_err()
                .contains("PATH")
        );
        // An absolute path must exist.
        assert!(
            validate_editor_with("/definitely/missing/editor", None)
                .unwrap_err()
                .contains("does not exist")
        );
    }

    /// The argv-only allowlist (ticket x4gj): the punctuation real flags,
    /// paths, and secret commands need stays valid — a character-rule pass
    /// then fails at the (nonexistent) program, not at a character — while
    /// every shell-meaningful or grammar-reserved character is refused by
    /// name, whatever the program.
    #[test]
    fn plain_command_allowlist_matches_the_argv_only_invariant() {
        // Allowed shapes: the char rule passes, so the failure is the
        // program lookup, not a character.
        let subject = "the password command";
        for command in [
            "no-such-program-xyz -f",
            "no-such-program-xyz show mail/gmail",
            "no-such-program-xyz /usr/local/bin:opt --key=value",
            "no-such-program-xyz read op://vault/tmail/a+b@c",
        ] {
            let err = validate_plain_command(command, subject)
                .expect_err("program cannot exist: {command}");
            assert!(err.contains("PATH"), "{command}: {err}");
        }

        // Refused characters, each named in the error: shell operators,
        // substitution, expansion, globs, quoting, comments.
        for bad in [
            "'", "\"", "|", "&", ";", "<", ">", "$", "\\", "`", "*", "?", "~", "!", "#", "%", "(",
            ")", "[", "]", "{", "}",
        ] {
            let command = format!("nvim arg{bad}more");
            let err = validate_plain_command(&command, subject).expect_err("bad character");
            assert!(err.contains("argv-only"), "{command}: {err}");
            assert!(err.contains(bad), "{command}: {err}");
        }

        // Whitespace separates arguments; an entirely blank command is
        // empty, not a character error.
        assert_eq!(
            validate_plain_command("   ", subject).unwrap_err(),
            format!("{subject} is empty")
        );
    }

    #[test]
    fn unknown_editor_program_reports_and_falls_back() {
        let (config, issues) = parse_with_issues(
            "[tmail.composer]\neditor = \"definitely-not-a-real-program-xyz\"\n",
            None,
        );
        assert_eq!(config.composer.editor, "builtin");
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("editor"));
    }

    #[test]
    fn missing_selected_account_reports() {
        let (config, issues) = parse_with_issues("[tmail]\naccount = \"ghost\"\n", None);
        assert_eq!(config.account.as_deref(), Some("ghost"));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("[accounts.ghost]"));
    }

    #[test]
    fn relative_downloads_dir_reports() {
        let (config, issues) = parse_with_issues(
            "[tmail.attachments]\ndownloads_dir = \"Downloads/out\"\n",
            None,
        );
        assert_eq!(config.downloads_dir, None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("absolute path"));
    }

    #[test]
    fn tilde_user_downloads_dir_reports_because_it_never_expands() {
        // Review finding 40: `~user` passed validation but `expand_tilde`
        // leaves it literal, so the save path would target a literal
        // `~ada/…` directory. Such spellings must be rejected up front.
        for value in ["~ada/x", "~ada", "~x"] {
            let text = format!("[tmail.attachments]\ndownloads_dir = \"{value}\"\n");
            let (config, issues) = parse_with_issues(&text, None);
            assert_eq!(config.downloads_dir, None, "~user form {value:?} rejected");
            assert_eq!(issues.len(), 1);
            assert!(
                issues[0].contains("other than ~ or ~/"),
                "message for {value:?}: {}",
                issues[0]
            );
        }
    }

    #[test]
    fn supported_tilde_downloads_dir_forms_still_validate() {
        let text = "[tmail.attachments]\ndownloads_dir = \"~/My Downloads\"\n";
        let (config, issues) = parse_with_issues(text, None);
        assert!(issues.is_empty(), "~subdir accepted: {issues:?}");
        assert_eq!(config.downloads_dir, Some(PathBuf::from("~/My Downloads")));

        let text = "[tmail.attachments]\ndownloads_dir = \"~\"\n";
        let (_, issues) = parse_with_issues(text, None);
        assert!(
            issues.is_empty() || !issues[0].contains("other than ~ or ~/"),
            "bare ~ not rejected by the tilde-form check: {issues:?}"
        );
    }

    #[test]
    fn malformed_toml_reports_sanitized() {
        let (config, issues) = parse_with_issues("not [ valid toml", None);
        assert_eq!(config, Config::default());
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("not valid TOML"));
    }

    #[test]
    fn issues_carry_no_secret_values() {
        // A malformed line quoting a secret must not surface the value in
        // the reported detail: the TOML error echoes the offending line,
        // and the dotted `password.raw` shape is what tmail itself writes.
        let (config, issues) = parse_with_issues(
            "[accounts.probe]\nimap.sasl.plain.password.raw = \"hunter2\n",
            None,
        );
        let _ = config;
        assert!(
            issues.iter().any(|issue| issue.contains("not valid TOML")),
            "the malformed file must be reported: {issues:?}"
        );
        let joined = issues.join("\n");
        assert!(!joined.contains("hunter2"), "leaked: {joined}");
    }

    #[test]
    fn issues_carry_no_dotted_password_cmd() {
        // The `password.cmd` variant is credentials-adjacent config: the
        // value never surfaces through a parse error either.
        let (_config, issues) = parse_with_issues(
            "[accounts.probe]\nsmtp.sasl.plain.password.cmd = \"op read hunter2\n",
            None,
        );
        let joined = issues.join("\n");
        assert!(!joined.contains("hunter2"), "leaked: {joined}");
    }

    #[test]
    fn program_exists_rejects_unknown_names() {
        assert!(!program_exists("definitely-not-a-real-program-xyz"));
    }
}

#[cfg(test)]
mod theme_override_tests {
    use super::*;

    #[test]
    fn parse_hex_color_normalizes_and_accepts_both_lengths() {
        assert_eq!(parse_hex_color("#4e86dd").as_deref(), Some("#4e86dd"));
        assert_eq!(parse_hex_color("#4E86DD").as_deref(), Some("#4e86dd"));
        assert_eq!(parse_hex_color("#abc").as_deref(), Some("#aabbcc"));
        assert_eq!(parse_hex_color("4e86dd"), None, "missing #");
        assert_eq!(parse_hex_color("#4e86"), None, "wrong length");
        assert_eq!(parse_hex_color("#4e86dd0"), None, "too long");
        assert_eq!(parse_hex_color("#xyzxyz"), None, "not hex");
        assert_eq!(parse_hex_color("#"), None, "empty");
    }

    #[test]
    fn theme_overrides_parse_validate_and_normalize() {
        let (config, issues) = parse_with_issues(
            "[tmail.theme]\nname = \"light\"\naccent = \"#ABC\"\nbackground = \"#101014\"\n",
            None,
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.theme.name, "light");
        assert_eq!(
            config.theme.overrides,
            vec![
                (String::from("accent"), String::from("#aabbcc")),
                (String::from("background"), String::from("#101014")),
            ]
        );
    }

    #[test]
    fn bad_hex_reports_the_token() {
        let (_, issues) = parse_with_issues("[tmail.theme]\naccent = \"blue\"\n", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("accent"), "{issues:?}");
        assert!(issues[0].contains("hex"), "{issues:?}");

        let (_, issues) = parse_with_issues("[tmail.theme]\naccent = 7\n", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("accent"), "{issues:?}");
    }

    #[test]
    fn unknown_theme_token_reports_the_known_ones() {
        let (_, issues) = parse_with_issues("[tmail.theme]\nfont = \"x\"\n", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("font"), "{issues:?}");
        assert!(issues[0].contains("background"), "{issues:?}");
    }

    #[test]
    fn light_theme_name_is_known() {
        let (config, issues) = parse_with_issues("[tmail.theme]\nname = \"light\"\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.theme.name, "light");
    }

    #[test]
    fn issues_carry_no_file_contents_for_theme_errors() {
        // The error names the token and the expected shape, never the
        // offending value's raw content beyond the token context.
        let (_, issues) = parse_with_issues("[tmail.theme]\naccent = \"#zz\"\n", None);
        assert!(issues.iter().all(|i| !i.contains("zz")));
    }
}

#[cfg(test)]
mod ui_clock_tests {
    use super::*;

    #[test]
    fn clock_is_off_by_default_and_configurable() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert!(!config.ui.clock, "clock off by default");

        let (config, issues) = parse_with_issues("[tmail.ui]\nclock = true\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert!(config.ui.clock);
    }

    #[test]
    fn non_bool_clock_reports() {
        let (_, issues) = parse_with_issues("[tmail.ui]\nclock = \"yes\"\n", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("clock"), "{issues:?}");
    }
}

#[cfg(test)]
mod view_mode_tests {
    use super::*;

    #[test]
    fn view_mode_defaults_to_compact_and_parses_both_values() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert_eq!(config.view_mode, ViewMode::Compact, "compact by default");

        let (config, issues) = parse_with_issues("[tmail]\nview_mode = \"compact\"\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.view_mode, ViewMode::Compact);

        let (config, issues) = parse_with_issues("[tmail]\nview_mode = \"comfortable\"\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.view_mode, ViewMode::Comfortable);
    }

    #[test]
    fn unknown_view_mode_reports_and_falls_back() {
        let (config, issues) = parse_with_issues("[tmail]\nview_mode = \"spacious\"\n", None);
        assert_eq!(config.view_mode, ViewMode::Compact, "default applies");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("view_mode"), "{issues:?}");
        assert!(issues[0].contains("comfortable"), "{issues:?}");

        // A non-string value is reported the same way.
        let (config, issues) = parse_with_issues("[tmail]\nview_mode = 3\n", None);
        assert_eq!(config.view_mode, ViewMode::Compact);
        assert_eq!(issues.len(), 1, "{issues:?}");
    }

    #[test]
    fn comfortable_rows_cost_double() {
        assert_eq!(ViewMode::Compact.row_height(), 1);
        assert_eq!(ViewMode::Comfortable.row_height(), 2);
    }
}

#[cfg(test)]
mod status_timeout_tests {
    use super::*;

    #[test]
    fn status_timeout_defaults_to_zero_and_parses_seconds() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert_eq!(config.status_timeout, 0, "disabled by default");

        let (config, issues) = parse_with_issues("[tmail]\nstatus_timeout = 5\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.status_timeout, 5);

        // Explicit 0 stays disabled without complaint.
        let (config, issues) = parse_with_issues("[tmail]\nstatus_timeout = 0\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.status_timeout, 0);
    }

    #[test]
    fn invalid_status_timeout_reports_and_falls_back() {
        let (config, issues) = parse_with_issues("[tmail]\nstatus_timeout = -3\n", None);
        assert_eq!(config.status_timeout, 0);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("status_timeout"), "{issues:?}");

        let (config, issues) = parse_with_issues("[tmail]\nstatus_timeout = \"soon\"\n", None);
        assert_eq!(config.status_timeout, 0);
        assert_eq!(issues.len(), 1, "{issues:?}");
    }
}

#[cfg(test)]
mod notifications_tests {
    use super::*;

    #[test]
    fn notifications_default_off_and_parse_all_three() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert_eq!(config.notifications, Notifications::Off, "off by default");

        let (config, issues) = parse_with_issues("[tmail]\nnotifications = \"bell\"\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.notifications, Notifications::Bell);

        let (config, issues) = parse_with_issues("[tmail]\nnotifications = \"on\"\n", None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.notifications, Notifications::On);
    }

    #[test]
    fn unknown_notifications_value_reports_and_falls_back() {
        let (config, issues) = parse_with_issues("[tmail]\nnotifications = \"loud\"\n", None);
        assert_eq!(config.notifications, Notifications::Off);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("notifications"), "{issues:?}");
        assert!(issues[0].contains("bell"), "{issues:?}");

        // A non-string value is reported the same way.
        let (config, issues) = parse_with_issues("[tmail]\nnotifications = 1\n", None);
        assert_eq!(config.notifications, Notifications::Off);
        assert_eq!(issues.len(), 1, "{issues:?}");
    }
}

#[cfg(test)]
mod theme_table_tests {
    use super::*;

    #[test]
    fn user_theme_tables_parse_validate_and_normalize() {
        let text = r##"
            [tmail.themes.nord]
            background = "#2E3440"
            accent = "#88c0d0"

            [tmail.themes.solar]
            accent = "#b58900"
        "##;
        let (config, issues) = parse_with_issues(text, None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.theme.tables.len(), 2);
        assert_eq!(config.theme.tables[0].0, "nord");
        // Token application order follows file order within a table, but
        // the TOML map does not promise iteration order; compare as sets.
        let nord: std::collections::BTreeMap<&str, &str> = config.theme.tables[0]
            .1
            .iter()
            .map(|(t, h)| (t.as_str(), h.as_str()))
            .collect();
        assert_eq!(
            nord,
            std::collections::BTreeMap::from([("background", "#2e3440"), ("accent", "#88c0d0"),])
        );
        assert_eq!(config.theme.tables[1].0, "solar");
    }

    #[test]
    fn user_theme_table_problems_report_with_the_table_path() {
        let text = r##"
            [tmail.themes.broken]
            accent = "blue"
            font = "#101014"
        "##;
        let (config, issues) = parse_with_issues(text, None);
        // The bad hex is dropped, the unknown token is reported, the
        // (empty) theme entry still exists.
        assert_eq!(config.theme.tables.len(), 1);
        assert!(config.theme.tables[0].1.is_empty());
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues.iter().all(|i| i.contains("[tmail.themes.broken]")));
    }

    #[test]
    fn non_table_user_theme_reports() {
        let (config, issues) = parse_with_issues("[tmail.themes]\nflat = 3\n", None);
        assert!(config.theme.tables.is_empty());
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("[tmail.themes.flat]"));
    }

    #[test]
    fn themes_section_defaults_to_empty() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert!(config.theme.tables.is_empty());
    }
}

#[cfg(test)]
mod cache_limit_tests {
    use super::*;

    #[test]
    fn cache_limits_have_sane_defaults_and_are_configurable() {
        let (config, issues) = parse_with_issues("", None);
        assert!(issues.is_empty());
        assert_eq!(config.cache.max_messages, DEFAULT_CACHE_MAX_MESSAGES);
        assert_eq!(config.cache.max_bytes, DEFAULT_CACHE_MAX_BYTES);
        assert!(
            config.cache.max_messages > 0 && config.cache.max_bytes > 0,
            "defaults are sane, not disabled"
        );

        let (config, issues) = parse_with_issues(
            "[tmail.cache]\nmax_messages = 10\nmax_bytes = 1048576\n",
            None,
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.cache.max_messages, 10);
        assert_eq!(config.cache.max_bytes, 1_048_576);
    }

    #[test]
    fn invalid_cache_limits_report() {
        let (_, issues) = parse_with_issues(
            "[tmail.cache]\nmax_messages = -1\nmax_bytes = \"big\"\n",
            None,
        );
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(
            issues.iter().any(|i| i.contains("max_messages")),
            "{issues:?}"
        );
        assert!(issues.iter().any(|i| i.contains("max_bytes")), "{issues:?}");

        let (_, issues) = parse_with_issues("[tmail.cache]\nflavor = \"vanilla\"\n", None);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("flavor"), "{issues:?}");
    }
}

#[cfg(test)]
mod keybinding_tests {
    use super::*;

    #[test]
    fn keybinding_tables_parse_strings_and_lists() {
        let text = r##"
            [tmail.keybindings.global]
            next_page = ["→", "Ctrl+]"]
            toggle_mouse = "x"
            [tmail.keybindings.reader]
            trash = []
        "##;
        let (config, issues) = parse_with_issues(text, None);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(config.keybindings.len(), 2);
        assert_eq!(config.keybindings[0].context, "global");
        // The TOML map does not promise iteration order; find by action.
        let global = |name: &str| {
            config.keybindings[0]
                .entries
                .iter()
                .find(|(a, _)| a == name)
                .map(|(_, k)| k.clone())
                .expect("entry")
        };
        assert_eq!(
            global("next_page"),
            vec![String::from("→"), String::from("Ctrl+]")]
        );
        // A bare string is a one-key list.
        assert_eq!(global("toggle_mouse"), vec![String::from("x")]);
        // The reader table came through with the empty (unbind) list.
        assert_eq!(config.keybindings[1].context, "reader");
        assert_eq!(config.keybindings[1].entries[0].1, Vec::<String>::new());
    }

    #[test]
    fn keybinding_shape_problems_report_with_the_table_path() {
        let text = r##"
            [tmail.keybindings.broken]
            star = 7
            [tmail.keybindings."flat"]
            garbage = true
        "##;
        let (_, issues) = parse_with_issues(text, None);
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].contains("[tmail.keybindings.broken].star"));
        assert!(issues[1].contains("garbage"));
    }

    #[test]
    fn keybindings_section_defaults_to_empty() {
        let (config, issues) = parse_with_issues("[tmail]\nmouse = true\n", None);
        assert!(issues.is_empty());
        assert!(config.keybindings.is_empty());
    }

    #[test]
    fn split_documents_keep_options_and_accounts_apart() {
        let tmail_doc: toml::Value = toml::from_str(
            r#"
            [tmail]
            account = "work"
            mouse = true
            himalaya_config = "~/mail/himalaya.toml"
            "#,
        )
        .unwrap();
        let himalaya_doc: toml::Value = toml::from_str(
            r#"
            signature = "Root sig"
            signature-delim = "~~~\n"

            [accounts.work]
            email = "w@example.net"
            display-name = "Work"

            [accounts.work.mailbox.alias]
            inbox = "INBOX"
            "#,
        )
        .unwrap();

        let (config, issues) = parse_docs(
            Some(&tmail_doc),
            Some(&himalaya_doc),
            Some(PathBuf::from("/cfg/tmail.toml")),
            vec![PathBuf::from("/cfg/himalaya.toml")],
            None,
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            config.tmail_path.as_deref(),
            Some(Path::new("/cfg/tmail.toml"))
        );
        assert_eq!(
            config.path.as_deref(),
            Some(Path::new("/cfg/himalaya.toml"))
        );
        assert!(config.mouse);
        assert_eq!(config.account.as_deref(), Some("work"));
        assert_eq!(config.account_email.as_deref(), Some("w@example.net"));
        assert_eq!(config.account_display_name.as_deref(), Some("Work"));
        assert_eq!(
            config.aliases.get("inbox").map(String::as_str),
            Some("INBOX")
        );
        // The root signature fallbacks belong to the Himalaya file, like
        // the accounts they support.
        assert_eq!(config.account_signature.as_deref(), Some("Root sig"));
        assert_eq!(config.signature_delim, "~~~\n");
    }

    #[test]
    fn a_missing_side_keeps_its_defaults() {
        let tmail_doc: toml::Value = toml::from_str("[tmail]\nmouse = true\n").unwrap();
        let (config, issues) = parse_docs(Some(&tmail_doc), None, None, Vec::new(), None);
        assert!(issues.is_empty(), "{issues:?}");
        assert!(config.mouse);
        assert_eq!(config.account, None);
        assert!(config.aliases.is_empty());
    }

    #[test]
    fn himalaya_layers_deep_merge_lowest_first() {
        let mut base: toml::Value = toml::from_str(
            r#"
            [accounts.a]
            email = "a@example.org"
            [accounts.a.mailbox.alias]
            inbox = "INBOX"
            "#,
        )
        .unwrap();
        let overlay: toml::Value = toml::from_str(
            r#"
            [accounts.a]
            signature = "Overlay"
            [accounts.a.mailbox.alias]
            trash = "Trash"
            "#,
        )
        .unwrap();
        merge_toml(&mut base, overlay);
        let account = &base["accounts"]["a"];
        assert_eq!(account["email"].as_str(), Some("a@example.org"));
        assert_eq!(account["signature"].as_str(), Some("Overlay"));
        assert_eq!(account["mailbox"]["alias"]["inbox"].as_str(), Some("INBOX"));
        assert_eq!(account["mailbox"]["alias"]["trash"].as_str(), Some("Trash"));
    }

    #[test]
    fn a_legacy_table_is_detected_in_a_layer() {
        let dir = tempfile::TempDir::new().unwrap();
        let clean = dir.path().join("clean.toml");
        let legacy = dir.path().join("legacy.toml");
        std::fs::write(&clean, "[accounts.a]\nemail = \"a@x\"\n").unwrap();
        std::fs::write(&legacy, "[tmail]\nmouse = true\n").unwrap();
        assert!(!file_holds_tmail_table(&clean));
        assert!(file_holds_tmail_table(&legacy));
        assert!(!file_holds_tmail_table(&dir.path().join("missing.toml")));
    }

    #[test]
    fn the_himalaya_layer_list_ends_with_the_rc_file_and_dedupes() {
        let paths = himalaya_layer_paths();
        assert!(
            paths
                .last()
                .is_some_and(|path| path.ends_with(".himalayarc")),
            "{paths:?}"
        );
        let mut normalized: Vec<PathBuf> = paths.iter().map(|path| normalize_path(path)).collect();
        normalized.sort();
        let count = normalized.len();
        normalized.dedup();
        assert_eq!(count, normalized.len(), "layers are deduplicated");
    }

    #[test]
    fn a_configured_himalaya_path_is_read_and_expanded() {
        let doc: toml::Value =
            toml::from_str("[tmail]\nhimalaya_config = \"~/mail/himalaya.toml\"\n").unwrap();
        let path = configured_himalaya_path(Some(&doc)).expect("key read");
        assert!(path.is_absolute(), "{path:?}");
        assert!(path.ends_with("mail/himalaya.toml"), "{path:?}");
        // An absolute path is kept as written.
        let doc: toml::Value =
            toml::from_str("[tmail]\nhimalaya_config = \"/etc/himalaya.toml\"\n").unwrap();
        assert_eq!(
            configured_himalaya_path(Some(&doc)).as_deref(),
            Some(Path::new("/etc/himalaya.toml"))
        );
        // An empty or non-string value configures nothing.
        let doc: toml::Value = toml::from_str("[tmail]\nhimalaya_config = \"\"\n").unwrap();
        assert_eq!(configured_himalaya_path(Some(&doc)), None);
        let doc: toml::Value = toml::from_str("[tmail]\nhimalaya_config = 3\n").unwrap();
        assert_eq!(configured_himalaya_path(Some(&doc)), None);
    }

    #[test]
    fn an_account_selector_naming_no_himalaya_account_is_reported() {
        let tmail_doc: toml::Value = toml::from_str("[tmail]\naccount = \"ghost\"\n").unwrap();
        let himalaya_doc: toml::Value =
            toml::from_str("[accounts.real]\nemail = \"r@example.org\"\n").unwrap();
        let (_, issues) = parse_docs(
            Some(&tmail_doc),
            Some(&himalaya_doc),
            None,
            Vec::new(),
            None,
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.contains("does not exist in the Himalaya config")),
            "{issues:?}"
        );
    }
}
