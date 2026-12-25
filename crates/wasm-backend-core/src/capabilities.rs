//! What a WASM module is allowed to do.
//!
//! Capabilities are deny-by-default: a module with `Capabilities::default()`
//! can compute and log, but it can't emit or listen to events, call host
//! commands, touch the filesystem, the network or the environment.
//!
//! The pattern lists (`hostCommands`, `events.emit`, `state`) grant with
//! plain entries, where `*` matches anything, and take back with entries
//! starting with `!`: `["db_*", "!db_drop"]` allows every `db_` command but
//! `db_drop`. A `!` entry always wins, wherever it is in the list, and holds
//! however a host command is spelled: `!db_*` also denies `dbDrop`.
//!
//! `$MODULE` in `events` and in a preopen's `host` stands for the module's
//! own name. Use it in capabilities several modules share, so that each gets
//! a place of its own: `"emit": ["plugin://$MODULE/*"]`.
//!
//! No pattern reaches the events of the runtime and the framework
//! (`wasm-backend://*`, `tauri://*`): see [`RESERVED_EVENTS`].

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

/// Stands for the module's name in capabilities (see
/// [`Capabilities::for_module`]).
const MODULE_VARIABLE: &str = "$MODULE";

/// Prefixes of the events no module may emit, whatever its `events.emit`
/// says: listeners trust them to come from the runtime (`wasm-backend://`)
/// or the framework (`tauri://close-requested` closes a window). Listening
/// to them is fine.
pub const RESERVED_EVENTS: [&str; 2] = ["wasm-backend://", "tauri://"];

/// Whether `event` (or an `events.emit` pattern) is under a reserved prefix.
pub(crate) fn is_reserved_event(event: &str) -> bool {
    RESERVED_EVENTS.iter().any(|p| event.starts_with(p))
}

/// Capabilities granted to a module. The default grants nothing: the module
/// can compute and log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Capabilities {
    /// Host commands (registered with `Builder::host_command`) the module may
    /// invoke. Supports `*` wildcards and `!` entries that deny.
    #[serde(default)]
    pub host_commands: Vec<String>,
    /// Events the module may emit and receive.
    #[serde(default)]
    pub events: EventCapabilities,
    /// Keys of its own state store the module may read and write through
    /// `tauri:backend/state` (`tauri_state_*` for Extism). Supports `*`
    /// wildcards and `!` entries that deny; `["*"]` grants the whole store.
    #[serde(default)]
    pub state: Vec<String>,
    /// WASI access (filesystem, environment, stdio, sockets).
    #[serde(default)]
    pub wasi: WasiCapabilities,
    /// Hosts the module may reach with Extism's HTTP functions. Supports `*`
    /// wildcards (e.g. `*.example.com`). Extism only: WIT modules reach the
    /// network through [`WasiCapabilities::network`] instead.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Maximum linear memory, in MiB. When unset, the backend's
    /// [`Limits`] apply.
    #[serde(default)]
    pub memory_limit_mb: Option<u32>,
    /// Maximum wall-clock time for a single call, in milliseconds. When
    /// unset, the backend's [`Limits`] apply.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// How many times the module is started again after a call traps (a
    /// panic, a timeout, running out of memory). The trap after the last
    /// restart stops the module: every call fails with
    /// [`Error::Stopped`](crate::Error::Stopped) until it is reloaded.
    /// Counted from when the module was last (re)loaded. When unset, the
    /// backend's [`Limits`] apply; unlimited without them.
    #[serde(default)]
    pub max_restarts: Option<u32>,
}

/// Resource limits for every module that doesn't set its own: the general
/// counterpart of the three limits in [`Capabilities`]. Set them once with
/// [`BackendBuilder::limits`](crate::BackendBuilder::limits) (`limits` in
/// [`Config`](crate::Config)) and they also cover external plugins and
/// modules loaded at runtime.
///
/// What is set nowhere is unlimited for the app's own modules. External
/// plugins get [`Limits::EXTERNAL`] instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    /// Maximum linear memory, in MiB.
    #[serde(default)]
    pub memory_limit_mb: Option<u32>,
    /// Maximum wall-clock time for a single call, in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Restarts after a trap before the module is stopped (see
    /// [`Capabilities::max_restarts`]).
    #[serde(default)]
    pub max_restarts: Option<u32>,
}

impl Limits {
    /// What external plugins get for the limits set neither for them nor for
    /// the backend: 30 seconds a call and 256 MiB of memory. Code the app's
    /// developers didn't write shouldn't be able to hang the app or eat all
    /// of its memory because nobody thought of a limit. Set your own to
    /// raise them.
    pub const EXTERNAL: Limits = Limits {
        memory_limit_mb: Some(256),
        timeout_ms: Some(30_000),
        max_restarts: None,
    };

    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn memory_limit_mb(mut self, mb: u32) -> Self {
        self.memory_limit_mb = Some(mb);
        self
    }

    pub fn max_restarts(mut self, restarts: u32) -> Self {
        self.max_restarts = Some(restarts);
        self
    }
}

/// Event related capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventCapabilities {
    /// Event names the module may emit. Supports `*` wildcards and `!`
    /// entries that deny.
    #[serde(default)]
    pub emit: Vec<String>,
    /// Exact event names the module subscribes to. They are delivered to the
    /// module's `on-event` export (`on_event` for Extism).
    #[serde(default)]
    pub listen: Vec<String>,
}

/// WASI related capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WasiCapabilities {
    /// Write the module's stdout/stderr directly to the app's (WIT only).
    /// Without it, what a WIT module prints is not lost: it goes to the log,
    /// line by line.
    #[serde(default)]
    pub stdio: bool,
    /// Environment variables visible to the module.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Host directories made available to the module.
    #[serde(default)]
    pub preopens: Vec<Preopen>,
    /// Allow outgoing/incoming TCP and UDP sockets and DNS lookups, to any
    /// address (WIT only: Extism modules use [`Capabilities::allowed_hosts`]).
    #[serde(default)]
    pub network: bool,
}

/// A host directory mapped into the module's filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preopen {
    /// Host directory. May start with `$APPDATA`, `$APPLOCALDATA`,
    /// `$APPCACHE`, `$APPCONFIG`, `$RESOURCE` or `$TEMP` (resolved by the
    /// [`Platform`](crate::Platform)); other relative paths are resolved
    /// against the app data directory. `$MODULE` stands for the module's
    /// name. Writable directories are created if missing.
    pub host: PathBuf,
    /// Path the directory is visible under inside the module.
    pub guest: String,
    #[serde(default)]
    pub read_only: bool,
}

impl Preopen {
    /// Make the host directory `host` visible to the module as `guest`,
    /// writable.
    pub fn new(host: impl Into<PathBuf>, guest: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            guest: guest.into(),
            read_only: false,
        }
    }

    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

impl Capabilities {
    /// Let the module invoke the host commands matching `pattern` (`*` for
    /// all of them).
    pub fn allow_host_command(mut self, pattern: impl Into<String>) -> Self {
        self.host_commands.push(pattern.into());
        self
    }

    /// Keep the module from invoking the host commands matching `pattern`,
    /// whatever else is allowed: `allow_host_command("db_*")` with
    /// `deny_host_command("db_drop")`.
    pub fn deny_host_command(mut self, pattern: impl AsRef<str>) -> Self {
        self.host_commands.push(deny(pattern));
        self
    }

    /// Let the module emit the events matching `pattern`.
    pub fn allow_emit(mut self, pattern: impl Into<String>) -> Self {
        self.events.emit.push(pattern.into());
        self
    }

    /// Keep the module from emitting the events matching `pattern`,
    /// whatever else is allowed.
    pub fn deny_emit(mut self, pattern: impl AsRef<str>) -> Self {
        self.events.emit.push(deny(pattern));
        self
    }

    /// Deliver `event` (an exact name, no wildcards) to the module's event
    /// handler.
    pub fn listen(mut self, event: impl Into<String>) -> Self {
        self.events.listen.push(event.into());
        self
    }

    /// Let the module read and write the keys of its state store matching
    /// `pattern` (`*` for all of it).
    pub fn allow_state(mut self, pattern: impl Into<String>) -> Self {
        self.state.push(pattern.into());
        self
    }

    /// Keep the module away from the keys of its state store matching
    /// `pattern`, whatever else is allowed.
    pub fn deny_state(mut self, pattern: impl AsRef<str>) -> Self {
        self.state.push(deny(pattern));
        self
    }

    /// Forward the module's stdout/stderr to the app's.
    pub fn stdio(mut self, enabled: bool) -> Self {
        self.wasi.stdio = enabled;
        self
    }

    /// Set an environment variable the module sees.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.wasi.env.insert(name.into(), value.into());
        self
    }

    /// Make a host directory available to the module: `Preopen::new(host,
    /// guest)`, with `.read_only(true)` to keep the module from writing.
    pub fn preopen(mut self, preopen: Preopen) -> Self {
        self.wasi.preopens.push(preopen);
        self
    }

    /// Allow TCP and UDP sockets and DNS lookups (WIT modules only).
    pub fn network(mut self, enabled: bool) -> Self {
        self.wasi.network = enabled;
        self
    }

    /// Let the module reach the hosts matching `pattern` with Extism's HTTP
    /// functions (Extism modules only).
    pub fn allow_host(mut self, pattern: impl Into<String>) -> Self {
        self.allowed_hosts.push(pattern.into());
        self
    }

    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn memory_limit_mb(mut self, mb: u32) -> Self {
        self.memory_limit_mb = Some(mb);
        self
    }

    /// Stop the module once it has trapped more than `restarts` times since
    /// it was (re)loaded, instead of starting it again forever.
    pub fn max_restarts(mut self, restarts: u32) -> Self {
        self.max_restarts = Some(restarts);
        self
    }

    /// Fill the limits this module doesn't set with the backend's.
    pub(crate) fn apply_limits(&mut self, limits: &Limits) {
        self.memory_limit_mb = self.memory_limit_mb.or(limits.memory_limit_mb);
        self.timeout_ms = self.timeout_ms.or(limits.timeout_ms);
        self.max_restarts = self.max_restarts.or(limits.max_restarts);
    }

    /// These capabilities with `$MODULE` replaced by `name`. Fails if they
    /// use it and `name` could reach beyond what was meant: a plugin called
    /// `*` or `..` must not get everyone's events or the parent directory.
    pub(crate) fn for_module(&self, name: &str) -> Result<Self, String> {
        let mut caps = self.clone();
        let mut used = false;
        let mut expand = |s: &mut String| {
            if s.contains(MODULE_VARIABLE) {
                used = true;
                *s = s.replace(MODULE_VARIABLE, name);
            }
        };
        caps.events.emit.iter_mut().for_each(&mut expand);
        caps.events.listen.iter_mut().for_each(&mut expand);
        for preopen in &mut caps.wasi.preopens {
            if let Some(host) = preopen.host.to_str() {
                let mut host = host.to_string();
                expand(&mut host);
                preopen.host = host.into();
            }
        }
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        if used && (name.is_empty() || !name.chars().all(plain)) {
            return Err(format!(
                "its capabilities use `{MODULE_VARIABLE}`, which only works for names made of ASCII letters, digits, `-` and `_` (rename `{name}`)"
            ));
        }
        Ok(caps)
    }

    /// Host command names match across naming conventions, like module
    /// commands do (`app_version` allows `app-version` and `appVersion`).
    pub(crate) fn can_invoke(&self, command: &str) -> bool {
        allows(&self.host_commands, command, name_matches, name_denied)
    }

    pub(crate) fn can_store(&self, key: &str) -> bool {
        allows(&self.state, key, wildcard_match, wildcard_match)
    }

    pub(crate) fn can_emit(&self, event: &str) -> bool {
        !is_reserved_event(event)
            && allows(&self.events.emit, event, wildcard_match, wildcard_match)
    }
}

/// The entry that denies `pattern`.
fn deny(pattern: impl AsRef<str>) -> String {
    format!("!{}", pattern.as_ref())
}

/// Whether a pattern list grants `value`: an entry `matches` it and no `!`
/// entry `denies` it.
fn allows(
    patterns: &[String],
    value: &str,
    matches: fn(&str, &str) -> bool,
    denies: fn(&str, &str) -> bool,
) -> bool {
    let mut allowed = false;
    for pattern in patterns {
        match pattern.strip_prefix('!') {
            Some(denied) if denies(denied, value) => return false,
            Some(_) => {}
            None => allowed |= matches(pattern, value),
        }
    }
    allowed
}

/// Match a command name against a pattern that *denies*. Commands can be
/// called in any naming convention, so unlike [`name_matches`] this compares
/// patterns with `*` across them too: `db_*` denies `db-drop` and `dbDrop`.
/// Use it for deny lists, or a caller gets around them by spelling a name
/// differently.
pub fn name_denied(pattern: &str, name: &str) -> bool {
    wildcard_match(pattern, name)
        || wildcard_match(
            &crate::naming::to_kebab(pattern),
            &crate::naming::to_kebab(name),
        )
}

/// Match a command name against a pattern that *allows*, from a capability
/// or scope (for one that denies, see [`name_denied`]). Patterns with `*`
/// are matched literally, so they never grant more than they say; plain
/// names match across `kebab-case`, `snake_case` and `camelCase`
/// (`get_user` matches `getUser`).
pub fn name_matches(pattern: &str, name: &str) -> bool {
    wildcard_match(pattern, name)
        || (!pattern.contains('*')
            && crate::naming::to_kebab(pattern) == crate::naming::to_kebab(name))
}

/// Glob-like matching where `*` matches any (possibly empty) sequence.
pub fn wildcard_match(pattern: &str, value: &str) -> bool {
    let p = pattern.as_bytes();
    let v = value.as_bytes();
    let (mut pi, mut vi) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while vi < v.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, vi));
            pi += 1;
        } else if pi < p.len() && p[pi] == v[vi] {
            pi += 1;
            vi += 1;
        } else if let Some((sp, sv)) = star {
            pi = sp + 1;
            vi = sv + 1;
            star = Some((sp, sv + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("greeter://*", "greeter://greeted"));
        assert!(!wildcard_match("greeter://*", "other://greeted"));
        assert!(wildcard_match("a*c*e", "abcde"));
        assert!(!wildcard_match("a*c*e", "abcdf"));
        assert!(wildcard_match("exact", "exact"));
        assert!(!wildcard_match("exact", "exactly"));
    }

    #[test]
    fn deny_by_default() {
        let caps = Capabilities::default();
        assert!(!caps.can_emit("x"));
        assert!(!caps.can_invoke("x"));
        let caps = caps.allow_emit("app://*").allow_host_command("now");
        assert!(caps.can_emit("app://tick"));
        assert!(caps.can_invoke("now"));
        assert!(!caps.can_invoke("now2"));
    }

    #[test]
    fn deny_entries_win() {
        let caps = Capabilities::default()
            .deny_host_command("db_drop")
            .allow_host_command("db_*")
            .allow_emit("*")
            .deny_emit("admin://*")
            .allow_state("*")
            .deny_state("secret.*");
        assert_eq!(caps.host_commands, ["!db_drop", "db_*"]);
        assert!(caps.can_invoke("db_query"));
        // Whatever the order, and across naming conventions.
        assert!(!caps.can_invoke("db_drop"));
        assert!(!caps.can_invoke("dbDrop"));
        assert!(caps.can_emit("app://tick"));
        assert!(!caps.can_emit("admin://reset"));
        assert!(caps.can_store("theme"));
        assert!(!caps.can_store("secret.token"));
        // Denying alone grants nothing.
        assert!(!Capabilities::default().deny_emit("x").can_emit("y"));
    }

    #[test]
    fn denied_commands_are_denied_in_every_spelling() {
        let caps = Capabilities::default()
            .allow_host_command("*")
            .deny_host_command("db_*")
            .deny_host_command("*Admin");
        for name in ["db_drop", "db-drop", "dbDrop", "isAdmin", "is_admin"] {
            assert!(!caps.can_invoke(name), "{name}");
        }
        assert!(caps.can_invoke("dbx"));
        assert!(caps.can_invoke("app_version"));
    }

    #[test]
    fn reserved_events_are_never_granted() {
        let caps = Capabilities::default()
            .allow_emit("*")
            .allow_emit("tauri://focus");
        assert!(caps.can_emit("app://x"));
        assert!(caps.can_emit("tauri-ish://x"));
        assert!(!caps.can_emit("tauri://focus"));
        assert!(!caps.can_emit("wasm-backend://module-loaded"));
    }

    #[test]
    fn the_module_variable_confines_a_module_to_its_name() {
        let shared = Capabilities::default()
            .allow_emit("plugin://$MODULE/*")
            .listen("plugin://$MODULE/run")
            .preopen(Preopen::new("$APPDATA/data/$MODULE", "/data"));
        let caps = shared.for_module("weather").unwrap();
        assert!(caps.can_emit("plugin://weather/rain"));
        assert!(!caps.can_emit("plugin://notes/saved"));
        assert_eq!(caps.events.listen, ["plugin://weather/run"]);
        assert_eq!(
            caps.wasi.preopens[0].host,
            PathBuf::from("$APPDATA/data/weather")
        );
        // Names that would widen a pattern or leave the directory.
        for name in ["*", "..", "a/b", "", "a b"] {
            assert!(shared.for_module(name).is_err(), "{name}");
        }
        // Only a problem where it is used.
        let plain = Capabilities::default().allow_emit("plugin://*");
        assert_eq!(plain.for_module("a.b").unwrap(), plain);
    }

    #[test]
    fn limits_fill_what_a_module_leaves_unset() {
        let limits = Limits::default().timeout_ms(5000).max_restarts(3);
        let mut caps = Capabilities::default().timeout_ms(100);
        caps.apply_limits(&limits);
        assert_eq!(caps.timeout_ms, Some(100));
        assert_eq!(caps.max_restarts, Some(3));
        assert_eq!(caps.memory_limit_mb, None);
    }

    #[test]
    fn builders_cover_wasi() {
        let caps = Capabilities::default()
            .env("MODE", "dev")
            .network(true)
            .allow_host("*.example.com")
            .preopen(Preopen::new("$APPDATA/x", "/data").read_only(true));
        assert_eq!(caps.wasi.env["MODE"], "dev");
        assert!(caps.wasi.network);
        assert_eq!(caps.allowed_hosts, ["*.example.com"]);
        assert!(caps.wasi.preopens[0].read_only);
    }

    #[test]
    fn host_command_names_match_across_conventions() {
        let caps = Capabilities::default()
            .allow_host_command("app_version")
            .allow_host_command("db_*");
        assert!(caps.can_invoke("app-version"));
        assert!(caps.can_invoke("appVersion"));
        assert!(!caps.can_invoke("app_versions"));
        // Wildcards stay literal, so they never widen to other spellings.
        assert!(caps.can_invoke("db_query"));
        assert!(!caps.can_invoke("dbAdmin"));
    }
}
