//! Framework-agnostic core of
//! [`tauri-plugin-wasm-backend`](https://crates.io/crates/tauri-plugin-wasm-backend):
//! run hot-reloadable, capability-restricted WebAssembly backend modules in
//! any Rust app.
//!
//! This crate holds the WASM engines, the capability model, the module
//! registry and hot reload. Everything that depends on the host framework
//! (delivering events, standard directories, threads) goes through the
//! [`Platform`] trait, so the same modules can run inside Tauri, GPUI, a CLI
//! or a server. Two engines are supported:
//!
//! - **WIT components** (`component` feature), run by wasmtime. Exported
//!   functions are commands; arguments are mapped by parameter name.
//!   A core module built against a WIT world (`wit-bindgen` on
//!   `wasm32-unknown-unknown`) is wrapped into a component when it loads,
//!   and runs without any WASI interface.
//! - **Extism plugins** (`extism` feature), for toolchains that don't target
//!   the component model yet. Exported functions are commands taking and
//!   returning JSON.
//!
//! A module's memory is reset when it is reloaded or traps; what it keeps
//! through the `tauri:backend/state` interface is not (see [`StateStore`]).
//!
//! The guest-facing API (the `tauri:backend` WIT package and the
//! `tauri_*` Extism host functions) is the same on every platform, so a
//! module built for the Tauri plugin runs unchanged elsewhere.
//!
//! ```no_run
//! use serde_json::json;
//! use wasm_backend_core::{Backend, Capabilities, LocalPlatform, ModuleConfig};
//!
//! // `$APPDATA` is ./data, and events stay in this process.
//! let platform = LocalPlatform::new("./data")
//!     .on("greeter://greeted", |payload| println!("greeted: {payload}"));
//! let backend = Backend::builder(platform)
//!     // A function modules may call, if their capabilities allow it.
//!     .host_command("app_version", |_call, _args: ()| Ok::<_, String>("1.0.0"))
//!     .build()?;
//! backend.load(
//!     "greeter",
//!     ModuleConfig::from_path("wasm/greeter.wasm").capabilities(
//!         Capabilities::default()
//!             .allow_host_command("app_version")
//!             .allow_emit("greeter://*"),
//!     ),
//! )?;
//! let greeting = backend.invoke("greeter", "greet", json!({ "name": "Ada" }))?;
//! # Ok::<(), wasm_backend_core::Error>(())
//! ```
//!
//! With hot reload (on in debug builds), rebuilding `greeter.wasm` swaps the
//! new version in while the program runs.
//!
//! [`LocalPlatform`] is for programs without a framework. One that has its
//! own events, directories or thread pool implements [`Platform`] on top of
//! them, as the Tauri plugin does; `LocalPlatform`'s source is a starting
//! point.

// Without any engine, modules can't be instantiated and the host plumbing is unused.
#![cfg_attr(not(any(feature = "component", feature = "extism")), allow(dead_code))]

mod capabilities;
mod config;
mod engine;
mod error;
mod logging;
pub mod naming;
mod platform;
mod registry;
mod state;
mod task;
#[cfg(feature = "hot-reload")]
mod watcher;

pub use capabilities::{
    Capabilities, EventCapabilities, Limits, Preopen, RESERVED_EVENTS, WasiCapabilities,
    name_denied, name_matches, wildcard_match,
};
pub use config::{Config, EngineKind, ExternalConfig, ExternalPluginConfig, ModuleConfig};
pub use engine::{CommandInfo, ParamInfo};
pub use error::{Error, Result};
pub use platform::{BaseDir, EventBus, EventHandler, LocalPlatform, Platform, resolve_dir};
pub use registry::{
    Backend, BackendBuilder, EVENT_MODULE_ERROR, EVENT_MODULE_LOADED, EVENT_MODULE_RELOADED,
    EVENT_MODULE_TRAPPED, EVENT_MODULE_UNLOADED, HostCall, HostCommandFn, InactiveModule,
    InactiveReason, LoadGate, LoadRequest, ModuleError, ModuleInfo, ModuleTrap, TypeScriptOptions,
    host_command_fn,
};

pub use state::{FileStateStore, STATE_KEY_MAX, STATE_VALUE_MAX, StateStore};

/// The WIT package modules import (`tauri:backend`), for tools that need to
/// hand it to guest builds.
pub const WIT: &str = include_str!("../wit/backend.wit");
