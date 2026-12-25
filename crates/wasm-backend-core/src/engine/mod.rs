//! Glue between the module registry and the WASM engines.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Result, capabilities::Capabilities, config::EngineKind};

#[cfg(feature = "component")]
pub(crate) mod component;
#[cfg(feature = "extism")]
pub(crate) mod extism;

/// Type-erased access to the host app, implemented by the registry.
pub(crate) trait Host: Send + Sync {
    fn emit(&self, event: &str, payload: Value) -> std::result::Result<(), String>;
    /// Run a registered host command (`command` as returned by
    /// [`Host::resolve_command`]).
    fn invoke(
        &self,
        module: &str,
        command: &str,
        args: Value,
    ) -> std::result::Result<Value, String>;
    /// The registered host command `name` refers to: an exact match, else
    /// one whose name matches across naming conventions.
    fn resolve_command(&self, name: &str) -> Option<String>;
    /// Names of every registered host command, sorted.
    fn command_names(&self) -> Vec<String>;
    /// The stored value of `key` in `module`'s state.
    fn state_get(&self, module: &str, key: &str) -> std::result::Result<Option<String>, String>;
    /// Every stored key of `module`'s state, sorted.
    fn state_keys(&self, module: &str) -> std::result::Result<Vec<String>, String>;
}

/// Put the message of a Rust panic first and where it happened after it, so
/// that it reads as an error. (JavaScript runtimes written in Rust report an
/// uncaught exception this way as well.) Other text is returned as it is.
fn tidy_panic(text: &str) -> String {
    let mut place = None;
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.starts_with("note: run with `RUST_BACKTRACE") {
            continue;
        }
        match line.split_once("panicked at ") {
            Some((thread, at)) if place.is_none() && thread.starts_with("thread '") => {
                place = Some(at.trim_end_matches(':'));
            }
            _ => lines.push(line),
        }
    }
    let message = lines.join("\n");
    match place {
        Some(place) if !message.trim().is_empty() => {
            format!("{} (panicked at {place})", message.trim())
        }
        _ => text.to_string(),
    }
}

/// State writes of the call in progress, by key; `None` removes the key.
pub(crate) type StateChanges = BTreeMap<String, Option<String>>;

/// Host functions as seen by one module: every call is checked against the
/// module's capabilities.
pub(crate) struct ModuleHost {
    pub module: String,
    pub capabilities: Capabilities,
    pub host: Arc<dyn Host>,
    /// What the running call wrote to the module's state. The registry
    /// stores it when the call returns and drops it if the call traps.
    pub pending: Mutex<StateChanges>,
    /// The end of what the running call wrote to stderr or logged as an
    /// error: if it traps, the reason is usually in there.
    last_words: Mutex<String>,
}

/// How much of a module's last words is kept.
const LAST_WORDS_MAX: usize = 2048;

impl ModuleHost {
    pub fn new(module: String, capabilities: Capabilities, host: Arc<dyn Host>) -> Self {
        Self {
            module,
            capabilities,
            host,
            pending: Mutex::default(),
            last_words: Mutex::default(),
        }
    }

    /// Remember `line` in case the running call traps.
    pub fn note(&self, line: &str) {
        let mut words = self.last_words.lock().unwrap_or_else(|e| e.into_inner());
        if !words.is_empty() {
            words.push('\n');
        }
        words.push_str(line);
        if words.len() > LAST_WORDS_MAX {
            let mut cut = words.len() - LAST_WORDS_MAX;
            while !words.is_char_boundary(cut) {
                cut += 1;
            }
            words.drain(..cut);
        }
    }

    /// What was noted since the last call to this, emptied.
    pub fn take_last_words(&self) -> String {
        std::mem::take(&mut self.last_words.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Describe a trap: what the module said before it, if anything, else
    /// what the engine calls it and what to do instead.
    pub fn trap_message(&self, engine: &str, advice: &str) -> String {
        let words = self.take_last_words();
        match words.trim() {
            "" => format!("{engine} (the module panicked or threw without saying why; {advice})"),
            words => tidy_panic(words),
        }
    }

    pub fn timeout_message(&self) -> String {
        match self.capabilities.timeout_ms {
            Some(ms) => format!("call timed out after {ms} ms (its `timeoutMs`)"),
            None => "call timed out".to_string(),
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, StateChanges> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The state writes made since the last call to this, emptied.
    pub fn take_pending(&self) -> StateChanges {
        std::mem::take(&mut self.pending())
    }

    fn check_state_key(&self, key: &str) -> std::result::Result<(), String> {
        if self.capabilities.can_store(key) {
            Ok(())
        } else {
            Err(format!(
                "module `{}` is not allowed to use state key `{key}` (add {} or \"*\" to `capabilities.state`)",
                self.module,
                js_string(key),
            ))
        }
    }

    pub fn state_get(&self, key: &str) -> std::result::Result<Option<String>, String> {
        self.check_state_key(key)?;
        if let Some(written) = self.pending().get(key) {
            return Ok(written.clone());
        }
        self.host.state_get(&self.module, key)
    }

    pub fn state_set(&self, key: &str, value: String) -> std::result::Result<(), String> {
        self.check_state_key(key)?;
        if key.len() > crate::STATE_KEY_MAX {
            return Err(format!(
                "state keys are at most {} bytes, this one has {}",
                crate::STATE_KEY_MAX,
                key.len()
            ));
        }
        if value.len() > crate::STATE_VALUE_MAX {
            return Err(format!(
                "state values are at most {} bytes, the one for `{key}` has {}",
                crate::STATE_VALUE_MAX,
                value.len()
            ));
        }
        self.pending().insert(key.to_string(), Some(value));
        Ok(())
    }

    pub fn state_remove(&self, key: &str) -> std::result::Result<(), String> {
        self.check_state_key(key)?;
        self.pending().insert(key.to_string(), None);
        Ok(())
    }

    /// The keys the module's capability reaches, as the running call left them.
    pub fn state_keys(&self) -> std::result::Result<Vec<String>, String> {
        let mut keys: std::collections::BTreeSet<String> =
            self.host.state_keys(&self.module)?.into_iter().collect();
        for (key, value) in self.pending().iter() {
            match value {
                Some(_) => keys.insert(key.clone()),
                None => keys.remove(key),
            };
        }
        Ok(keys
            .into_iter()
            .filter(|k| self.capabilities.can_store(k))
            .collect())
    }

    pub fn log(&self, level: log::Level, message: &str) {
        if level == log::Level::Error {
            self.note(message);
        }
        crate::logging::write(
            level,
            "wasm_backend",
            format_args!("[{}] {message}", self.module),
        );
    }

    pub fn emit(&self, event: &str, payload: &str) -> std::result::Result<(), String> {
        if crate::capabilities::is_reserved_event(event) {
            return Err(format!(
                "modules can't emit `{event}`: events starting with {} belong to the app's runtime",
                crate::RESERVED_EVENTS
                    .map(|p| format!("`{p}`"))
                    .join(" or ")
            ));
        }
        if !self.capabilities.can_emit(event) {
            return Err(format!(
                "module `{}` is not allowed to emit event `{event}` (add it to `capabilities.events.emit`)",
                self.module
            ));
        }
        let payload = parse_json_arg(payload)?;
        self.host.emit(event, payload)
    }

    /// The `invoke` host function: JSON strings in and out.
    pub fn invoke(&self, command: &str, args: &str) -> std::result::Result<String, String> {
        let command = self.resolve_command(command)?;
        let args = parse_json_arg(args)?;
        let out = self.host.invoke(&self.module, &command, args)?;
        serde_json::to_string(&out).map_err(|e| e.to_string())
    }

    /// Run a host command resolved with [`ModuleHost::resolve_command`].
    #[cfg_attr(not(feature = "component"), allow(dead_code))]
    pub fn invoke_resolved(
        &self,
        command: &str,
        args: Value,
    ) -> std::result::Result<Value, String> {
        self.host.invoke(&self.module, command, args)
    }

    /// The registered host command this module may call as `command`, or
    /// why it can't. Capabilities are checked first, so a module learns
    /// nothing about commands it isn't allowed to call.
    pub fn resolve_command(&self, command: &str) -> std::result::Result<String, String> {
        let registered = self.host.resolve_command(command);
        let allowed = self.capabilities.can_invoke(command)
            || registered
                .as_deref()
                .is_some_and(|c| self.capabilities.can_invoke(c));
        if !allowed {
            return Err(format!(
                "module `{}` is not allowed to invoke host command `{command}` (add {} to `capabilities.hostCommands`)",
                self.module,
                js_string(command),
            ));
        }
        registered.ok_or_else(|| {
            let callable: Vec<String> = self
                .host
                .command_names()
                .into_iter()
                .filter(|c| self.capabilities.can_invoke(c))
                .collect();
            if callable.is_empty() {
                format!("unknown host command `{command}` (no host command registered with `host_command` matches it)")
            } else {
                format!(
                    "unknown host command `{command}` (this module may call: {})",
                    callable.join(", ")
                )
            }
        })
    }
}

fn parse_json_arg(s: &str) -> std::result::Result<Value, String> {
    if s.trim().is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(s).map_err(|e| format!("invalid JSON: {e}"))
    }
}

/// Ends the running call of an instance from another thread.
pub(crate) trait Interrupt: Send + Sync {
    /// End the running call, and any later one, as soon as it executes WASM:
    /// it fails with `reason`. For instances that are being thrown away.
    fn interrupt(&self, reason: &'static str);
}

/// A loaded, instantiated module.
pub(crate) trait ModuleInstance: Send {
    /// A handle to interrupt calls into this instance.
    fn interrupter(&self) -> Arc<dyn Interrupt>;
    /// Call a command with JSON arguments (an object keyed by parameter name
    /// for components, any JSON for Extism).
    fn call(&mut self, command: &str, args: Value) -> Result<Value>;
    /// Deliver an event. A module without an event handler ignores it.
    fn on_event(&mut self, event: &str, payload: &Value) -> Result<()>;
    /// The host side of this instance.
    fn host(&self) -> &ModuleHost;
    /// Whether the module exports an event handler.
    fn handles_events(&self) -> bool;
    /// Commands exported by the module.
    fn commands(&self) -> Vec<CommandInfo>;
    /// Host commands the module imports as typed functions (checked when it
    /// loads), named as registered.
    fn imports(&self) -> Vec<CommandInfo> {
        Vec::new()
    }
    /// Interfaces the module imports, as it names them (WIT modules only).
    fn requires(&self) -> Vec<String> {
        Vec::new()
    }
    /// How many calls into this instance have trapped so far. A call that
    /// raises it left the module's memory reset.
    fn traps(&self) -> u64;
    /// TypeScript declarations for the module's commands, if the engine has
    /// type information.
    fn typescript(&self, _module: &str) -> Option<String> {
        None
    }
}

/// Description of a command exported by a module.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct CommandInfo {
    /// Name to pass to `invoke`.
    pub name: String,
    /// Parameters (WIT modules only).
    pub params: Vec<ParamInfo>,
    /// Result type in WIT syntax (WIT modules only).
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ParamInfo {
    /// Argument key, as sent from JavaScript (camelCase).
    pub name: String,
    /// Type in WIT syntax.
    #[serde(rename = "type")]
    pub ty: String,
}

/// A JavaScript string literal (JSON strings are valid JS).
pub(crate) fn js_string(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// Whether `s` can be written as is in the places TypeScript wants a plain
/// name.
fn is_js_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$'))
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
}

/// `s` as a key of an object literal, quoted if it needs to be.
pub(crate) fn js_key(s: &str) -> String {
    if is_js_name(s) {
        s.to_string()
    } else {
        js_string(s)
    }
}

/// `s` as the name of a variable or parameter. A module called `2fa` or a
/// parameter called `default` must not make the bindings invalid.
pub(crate) fn js_variable(s: &str) -> String {
    const RESERVED: &[&str] = &[
        "arguments",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "eval",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "package",
        "private",
        "protected",
        "public",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "yield",
    ];
    let mut name: String = s
        .chars()
        .map(|c| if is_js_name(&format!("_{c}")) { c } else { '_' })
        .collect();
    if RESERVED.contains(&name.as_str()) {
        name.push('_');
    } else if !is_js_name(&name) {
        name.insert(0, '_');
    }
    name
}

/// Detect the engine to use for a binary: components, and core modules
/// built against a WIT world (see [`has_component_type`]), use the WIT
/// engine; other core modules are Extism plugins.
pub(crate) fn detect(bytes: &[u8], configured: EngineKind) -> EngineKind {
    match configured {
        EngineKind::Auto if is_component(bytes) || has_component_type(bytes) => {
            EngineKind::Component
        }
        EngineKind::Auto => EngineKind::Extism,
        other => other,
    }
}

/// Whether a core module carries component type information: the
/// `component-type:*` custom section `wit-bindgen` embeds. Such a module
/// (e.g. a Rust crate built for `wasm32-unknown-unknown`) is a component
/// waiting to be wrapped, which the WIT engine does when it loads it.
pub(crate) fn has_component_type(bytes: &[u8]) -> bool {
    custom_sections(bytes).any(|name| name.starts_with("component-type"))
}

/// Names of the custom sections of a core module.
fn custom_sections(bytes: &[u8]) -> impl Iterator<Item = &str> {
    let mut pos = if bytes.len() >= 8 && bytes[0..8] == *b"\0asm\x01\0\0\0" {
        8
    } else {
        bytes.len()
    };
    std::iter::from_fn(move || {
        while pos < bytes.len() {
            let id = bytes[pos];
            pos += 1;
            let size = leb(bytes, &mut pos)? as usize;
            let start = pos;
            pos = start.checked_add(size)?;
            if id == 0 {
                let mut at = start;
                let len = leb(bytes, &mut at)? as usize;
                let name = bytes.get(at..at.checked_add(len)?)?;
                if let Ok(name) = std::str::from_utf8(name) {
                    return Some(name);
                }
            }
        }
        None
    })
}

/// Read an unsigned LEB128 number at `pos`, advancing it.
pub(crate) fn leb(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0;
    loop {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        result |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// Components use layer 1 in the preamble: `\0asm` followed by
/// `0d 00 01 00`; core modules use version 1, layer 0.
pub(crate) fn is_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..4] == b"\0asm" && bytes[6..8] == [1, 0]
}

/// Instantiate a module with the given engine.
pub(crate) fn instantiate(
    kind: EngineKind,
    bytes: &[u8],
    host: Arc<ModuleHost>,
) -> Result<Box<dyn ModuleInstance>> {
    let _ = (&bytes, &host);
    match kind {
        #[cfg(feature = "component")]
        EngineKind::Component => Ok(Box::new(component::ComponentInstance::new(bytes, host)?)),
        #[cfg(not(feature = "component"))]
        EngineKind::Component => Err(crate::Error::EngineDisabled("component")),
        #[cfg(feature = "extism")]
        EngineKind::Extism => Ok(Box::new(extism::ExtismInstance::new(bytes, host)?)),
        #[cfg(not(feature = "extism"))]
        EngineKind::Extism => Err(crate::Error::EngineDisabled("extism")),
        EngineKind::Auto => unreachable!("engine kind is detected before instantiation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_components() {
        assert!(is_component(b"\0asm\x0d\x00\x01\x00"));
        assert!(!is_component(b"\0asm\x01\x00\x00\x00"));
        assert_eq!(
            detect(b"\0asm\x01\x00\x00\x00", EngineKind::Auto),
            EngineKind::Extism
        );
        assert_eq!(
            detect(b"\0asm\x01\x00\x00\x00", EngineKind::Component),
            EngineKind::Component
        );
    }

    #[test]
    fn panics_start_with_their_message() {
        assert_eq!(
            tidy_panic(
                "thread '<unnamed>' (1) panicked at src/lib.rs:4:9:\nout of tea\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
            ),
            "out of tea (panicked at src/lib.rs:4:9)"
        );
        assert_eq!(tidy_panic("Error: out of tea"), "Error: out of tea");
        assert_eq!(tidy_panic(""), "");
    }

    #[test]
    fn names_that_are_not_valid_javascript_are_made_so() {
        assert_eq!(js_variable("greeter"), "greeter");
        assert_eq!(js_variable("default"), "default_");
        assert_eq!(js_variable("2fa"), "_2fa");
        assert_eq!(js_variable("a+b"), "a_b");
        assert_eq!(js_variable(""), "_");
        assert_eq!(js_key("delete"), "delete");
        assert_eq!(js_key("a+b"), "\"a+b\"");
    }

    #[test]
    fn detects_core_modules_built_against_a_wit_world() {
        // A custom section (id 0) is its size, then a name and its data.
        let section = |name: &str| {
            let mut s = vec![0, name.len() as u8 + 2, name.len() as u8];
            s.extend(name.bytes());
            s.push(0xff);
            s
        };
        let mut module = b"\0asm\x01\x00\x00\x00".to_vec();
        module.extend(section("producers"));
        assert!(!has_component_type(&module));
        assert_eq!(detect(&module, EngineKind::Auto), EngineKind::Extism);

        module.extend(section("component-type:wit-bindgen:0.63.0:greeter"));
        assert!(has_component_type(&module));
        assert_eq!(detect(&module, EngineKind::Auto), EngineKind::Component);

        // Truncated and foreign input is just "not one".
        assert!(!has_component_type(&module[..module.len() - 20]));
        assert!(!has_component_type(b"\0asm\x0d\x00\x01\x00\x00\x05"));
        assert!(!has_component_type(b"not wasm"));
    }
}
