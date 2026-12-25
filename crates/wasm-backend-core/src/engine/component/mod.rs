//! WebAssembly component model (WIT) engine, backed by wasmtime.
//!
//! Commands are the functions a component exports, either at the top level
//! of its world (`export greet: func(...)`) or inside an exported interface
//! (invoked as `interface.function`). Arguments are matched to parameters by
//! name, so `invoke('greet', { name })` calls `greet: func(name: string)`,
//! exactly like Tauri maps invoke arguments to Rust command parameters.
//!
//! A core module that carries component type information (what a crate using
//! `wit-bindgen` builds to for `wasm32-unknown-unknown`) is wrapped into a
//! component when it loads. Such a module has no WASI imports at all: the
//! host interfaces it names are everything it can reach.

mod convert;
mod imports;
mod output;

use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::Value;
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
    component::{
        Component, ComponentExportIndex, HasSelf, InstancePre, Linker, ResourceTable, Type,
        types::{ComponentFunc, ComponentItem},
    },
};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use super::{
    CommandInfo, Interrupt, ModuleHost, ModuleInstance, ParamInfo, js_key, js_string, js_variable,
};
use crate::logging::report;
use crate::naming;
use crate::{Error, Result};

mod bindings {
    wasmtime::component::bindgen!({
        path: "wit/backend.wit",
        world: "host-imports",
    });
}

use bindings::tauri::backend::host::{self as host_iface, LogLevel};
use bindings::tauri::backend::state as state_iface;

const EVENTS_INTERFACE: &str = "tauri:backend/events";
/// Granularity of call timeouts.
const EPOCH_TICK: Duration = Duration::from_millis(5);

pub(crate) struct State {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
    host: Arc<ModuleHost>,
    /// stdout and stderr, to log an unfinished line when a call ends.
    outputs: [output::Output; 2],
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl host_iface::Host for State {
    fn log(&mut self, level: LogLevel, message: String) {
        let level = match level {
            LogLevel::Trace => log::Level::Trace,
            LogLevel::Debug => log::Level::Debug,
            LogLevel::Info => log::Level::Info,
            LogLevel::Warn => log::Level::Warn,
            LogLevel::Error => log::Level::Error,
        };
        self.host.log(level, &message);
    }

    fn emit(&mut self, event: String, payload: String) -> std::result::Result<(), String> {
        self.host.emit(&event, &payload)
    }

    fn invoke(&mut self, command: String, args: String) -> std::result::Result<String, String> {
        self.host.invoke(&command, &args)
    }
}

impl state_iface::Host for State {
    fn get(&mut self, key: String) -> std::result::Result<Option<String>, String> {
        self.host.state_get(&key)
    }

    fn set(&mut self, key: String, value: String) -> std::result::Result<(), String> {
        self.host.state_set(&key, value)
    }

    fn remove(&mut self, key: String) -> std::result::Result<(), String> {
        self.host.state_remove(&key)
    }

    fn keys(&mut self) -> std::result::Result<Vec<String>, String> {
        self.host.state_keys()
    }
}

/// In-memory store for wasmtime's incremental compilation cache.
#[derive(Debug, Default)]
struct MemoryCacheStore(std::sync::Mutex<std::collections::HashMap<Vec<u8>, Vec<u8>>>);

impl wasmtime::CacheStore for MemoryCacheStore {
    fn get(&self, key: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        let map = self.0.lock().ok()?;
        map.get(key).map(|v| std::borrow::Cow::Owned(v.clone()))
    }

    fn insert(&self, key: &[u8], value: Vec<u8>) -> bool {
        match self.0.lock() {
            Ok(mut map) => {
                map.insert(key.to_vec(), value);
                true
            }
            Err(_) => false,
        }
    }
}

struct Runtime {
    engine: Engine,
    linker: Linker<State>,
    /// Advances the epoch while a call has a deadline or is being
    /// interrupted; parked otherwise.
    ticker: OnceLock<std::thread::Thread>,
    /// Number of calls that need the epoch to advance.
    timed_calls: AtomicUsize,
}

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<std::result::Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let mut config = Config::new();
            config.wasm_component_model(true).epoch_interruption(true);
            // Cache compiled code on disk: large components (e.g. JS engines)
            // take a while to compile, but rarely change between runs.
            match wasmtime::Cache::from_file(None) {
                Ok(cache) => {
                    config.cache(Some(cache));
                }
                Err(e) => log::debug!("wasmtime compilation cache disabled: {e}"),
            }
            // In development, also cache per function: after an edit, only the
            // functions that changed are recompiled. JS engines compiled to
            // WASM are large, but editing the script rarely changes their code.
            if cfg!(debug_assertions) {
                config
                    .enable_incremental_compilation(Arc::new(MemoryCacheStore::default()))
                    .map_err(|e| e.to_string())?;
            }
            let engine = Engine::new(&config).map_err(|e| e.to_string())?;
            let mut linker = Linker::new(&engine);
            wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(|e| e.to_string())?;
            host_iface::add_to_linker::<State, HasSelf<State>>(&mut linker, |s| s)
                .map_err(|e| e.to_string())?;
            state_iface::add_to_linker::<State, HasSelf<State>>(&mut linker, |s| s)
                .map_err(|e| e.to_string())?;
            Ok(Runtime {
                engine,
                linker,
                ticker: OnceLock::new(),
                timed_calls: AtomicUsize::new(0),
            })
        })
        .as_ref()
        .map_err(|e| Error::Runtime(e.clone()))
}

impl Runtime {
    fn ticker(&'static self) -> &'static std::thread::Thread {
        self.ticker.get_or_init(|| {
            std::thread::Builder::new()
                .name("wasm-backend-epoch".into())
                .spawn(move || {
                    loop {
                        if self.timed_calls.load(Ordering::SeqCst) == 0 {
                            // Spurious wakeups just loop again.
                            std::thread::park();
                            continue;
                        }
                        std::thread::sleep(EPOCH_TICK);
                        self.engine.increment_epoch();
                    }
                })
                .expect("failed to spawn epoch thread")
                .thread()
                .clone()
        })
    }

    /// Keep the epoch advancing while the returned guard lives.
    fn timed_call(&'static self) -> TimedCall {
        self.timed_calls.fetch_add(1, Ordering::SeqCst);
        self.ticker().unpark();
        TimedCall(self)
    }
}

struct TimedCall(&'static Runtime);

impl Drop for TimedCall {
    fn drop(&mut self) {
        self.0.timed_calls.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What can end a running call: checked on every epoch tick, by the store
/// of the instance it belongs to.
struct CallControl {
    runtime: &'static Runtime,
    deadline: Mutex<Option<Instant>>,
    interrupted: OnceLock<&'static str>,
    /// Keeps the epoch advancing once interrupted, for calls without a
    /// deadline.
    ticking: Mutex<Option<TimedCall>>,
}

impl CallControl {
    fn new(runtime: &'static Runtime) -> Self {
        Self {
            runtime,
            deadline: Mutex::new(None),
            interrupted: OnceLock::new(),
            ticking: Mutex::new(None),
        }
    }

    fn set_deadline(&self, deadline: Option<Instant>) {
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = deadline;
    }

    fn check(&self) -> UpdateDeadline {
        let deadline = *self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        if self.interrupted.get().is_some() || deadline.is_some_and(|d| Instant::now() >= d) {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(1)
        }
    }
}

impl Interrupt for CallControl {
    fn interrupt(&self, reason: &'static str) {
        let _ = self.interrupted.set(reason);
        self.ticking
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| self.runtime.timed_call());
    }
}

struct Command {
    info: CommandInfo,
    index: ComponentExportIndex,
    ty: ComponentFunc,
}

pub(crate) struct ComponentInstance {
    runtime: &'static Runtime,
    control: Arc<CallControl>,
    pre: InstancePre<State>,
    host: Arc<ModuleHost>,
    store: Store<State>,
    instance: Option<wasmtime::component::Instance>,
    commands: Vec<Command>,
    on_event: Option<ComponentExportIndex>,
    imports: Vec<CommandInfo>,
    /// Every interface (and world-level function) the component imports.
    requires: Vec<String>,
    traps: u64,
}

/// Wrap a core module carrying component type information into a component.
fn wrap(bytes: &[u8]) -> std::result::Result<Vec<u8>, String> {
    wit_component::ComponentEncoder::default()
        .validate(true)
        .module(bytes)
        .and_then(|encoder| encoder.encode())
        .map_err(|e| {
            format!(
                "it is a core module that can't be made into a component ({e:#}); build it against a WIT world, or load it with the Extism engine"
            )
        })
}

impl ComponentInstance {
    pub fn new(bytes: &[u8], host: Arc<ModuleHost>) -> Result<Self> {
        let runtime = runtime()?;
        let load_err = |e: wasmtime::Error| Error::Load {
            module: host.module.clone(),
            message: format!("{e:#}"),
        };
        let component = if super::is_component(bytes) {
            Component::new(&runtime.engine, bytes)
        } else {
            let wrapped = wrap(bytes).map_err(|message| Error::Load {
                module: host.module.clone(),
                message,
            })?;
            Component::new(&runtime.engine, &wrapped)
        }
        .map_err(load_err)?;
        let requires = component
            .component_type()
            .imports(&runtime.engine)
            .map(|(name, _)| name.to_string())
            .collect();
        let host_imports =
            imports::resolve(&runtime.engine, &component, &host).map_err(|problems| {
                Error::Load {
                    module: host.module.clone(),
                    message: format!(
                        "its host command imports can't be satisfied:\n  - {}",
                        problems.join("\n  - ")
                    ),
                }
            })?;
        let pre = if host_imports.is_empty() {
            runtime.linker.instantiate_pre(&component)
        } else {
            // The shared linker provides WASI and `tauri:backend`; host
            // command imports differ per module.
            let mut linker = runtime.linker.clone();
            imports::link(&mut linker, &host_imports)
                .and_then(|()| linker.instantiate_pre(&component))
        }
        .map_err(load_err)?;
        let (commands, on_event) = exports(&runtime.engine, &component);
        let control = Arc::new(CallControl::new(runtime));
        let store = new_store(&control, &host)?;
        let mut this = Self {
            runtime,
            control,
            pre,
            host,
            store,
            instance: None,
            commands,
            on_event,
            imports: host_imports.into_iter().map(|i| i.info).collect(),
            requires,
            traps: 0,
        };
        this.instantiate().map_err(|e| Error::Load {
            module: this.host.module.clone(),
            message: match e {
                Error::Runtime(message) => message,
                e => e.to_string(),
            },
        })?;
        Ok(this)
    }

    /// (Re)create the store and instance. Called on load and after a trap,
    /// since a trapped instance can't be entered again.
    fn instantiate(&mut self) -> Result<()> {
        if self.instance.is_some() {
            self.store = new_store(&self.control, &self.host)?;
            self.instance = None;
        }
        self.set_deadline();
        let _timed = self.timed();
        match self.pre.instantiate(&mut self.store) {
            Ok(instance) => {
                self.instance = Some(instance);
                Ok(())
            }
            Err(e) => Err(Error::Runtime(self.trap_message(e))),
        }
    }

    fn timed(&self) -> Option<TimedCall> {
        self.host
            .capabilities
            .timeout_ms
            .map(|_| self.runtime.timed_call())
    }

    fn set_deadline(&mut self) {
        self.control.set_deadline(
            self.host
                .capabilities
                .timeout_ms
                // Too far away to compute is as good as none.
                .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms))),
        );
        // The store asks `control` on every tick. Without a deadline or an
        // interrupt there are none, unless other modules cause them.
        self.store.set_epoch_deadline(1);
    }

    /// Say why a call (or the module's startup code) didn't return.
    fn trap_message(&self, e: wasmtime::Error) -> String {
        log::debug!(target: "wasm_backend", "[{}] {e:?}", self.host.module);
        for output in &self.store.data().outputs {
            output.flush_line();
        }
        if let Some(reason) = self.control.interrupted.get() {
            return reason.to_string();
        }
        match e.downcast_ref::<wasmtime::Trap>() {
            Some(wasmtime::Trap::Interrupt) => self.host.timeout_message(),
            Some(trap) => self.host.trap_message(
                &trap.to_string(),
                "declare the command as `-> result<T, string>` to return errors to the app instead",
            ),
            // `proc_exit`/`exit`: how some runtimes end after an uncaught
            // exception.
            None if e.downcast_ref::<wasmtime_wasi::I32Exit>().is_some() => self
                .host
                .trap_message(&e.root_cause().to_string(), "a module must not exit"),
            // A host function failed (e.g. a host command import): its message
            // says what happened, the wasm backtrace in front of it doesn't.
            None => e.root_cause().to_string(),
        }
    }

    fn call_index(
        &mut self,
        index: &ComponentExportIndex,
        params: &[wasmtime::component::Val],
        results: &mut [wasmtime::component::Val],
    ) -> Result<()> {
        if let Some(reason) = self.control.interrupted.get() {
            return Err(Error::Runtime(reason.to_string()));
        }
        self.host.take_last_words();
        if self.instance.is_none() {
            self.instantiate()?;
        }
        let instance = self.instance.expect("instantiated above");
        let func = instance
            .get_func(&mut self.store, index)
            .ok_or_else(|| Error::Runtime("export is not a function".into()))?;
        self.set_deadline();
        let timed = self.timed();
        let result = func.call(&mut self.store, params, results);
        drop(timed);
        if let Err(e) = result {
            let message = self.trap_message(e);
            // The instance may be left in an inconsistent state; start over
            // on the next call.
            self.traps += 1;
            self.instance = None;
            self.store = new_store(&self.control, &self.host)?;
            return Err(Error::Runtime(message));
        }
        for output in &self.store.data().outputs {
            output.flush_line();
        }
        Ok(())
    }
}

fn new_store(control: &Arc<CallControl>, host: &Arc<ModuleHost>) -> Result<Store<State>> {
    let caps = &host.capabilities;
    let mut wasi = WasiCtxBuilder::new();
    let outputs = [output::Stream::Out, output::Stream::Err]
        .map(|stream| output::Output::new(host.clone(), stream));
    wasi.stdout(outputs[0].clone()).stderr(outputs[1].clone());
    for (k, v) in &caps.wasi.env {
        wasi.env(k, v);
    }
    for p in &caps.wasi.preopens {
        let perms = if p.read_only {
            FsPerms::ReadOnly
        } else {
            FsPerms::ReadWrite
        };
        wasi.preopened_dir(&p.host, &p.guest, perms)
            .map_err(|e| Error::Load {
                module: host.module.clone(),
                message: format!("failed to preopen {}: {e}", p.host.display()),
            })?;
    }
    if caps.wasi.network {
        wasi.inherit_network()
            .allow_tcp(true)
            .allow_udp(true)
            .allow_ip_name_lookup(true);
    }
    let mut limits = StoreLimitsBuilder::new();
    if let Some(mb) = caps.memory_limit_mb {
        limits = limits.memory_size(mb as usize * 1024 * 1024);
    }
    let mut store = Store::new(
        &control.runtime.engine,
        State {
            wasi: wasi.build(),
            table: ResourceTable::new(),
            limits: limits.build(),
            host: host.clone(),
            outputs,
        },
    );
    store.limiter(|s| &mut s.limits);
    let control = control.clone();
    store.epoch_deadline_callback(move |_| Ok(control.check()));
    Ok(store)
}

/// Collect the commands (exported functions) and event handler of a component.
fn exports(engine: &Engine, component: &Component) -> (Vec<Command>, Option<ComponentExportIndex>) {
    let mut commands = Vec::new();
    let mut on_event = None;
    let ty = component.component_type();
    for (name, export) in ty.exports(engine) {
        match export.ty {
            ComponentItem::ComponentFunc(func) => {
                if let Some(index) = component.get_export_index(None, name) {
                    commands.push(command(name.to_string(), index, func));
                }
            }
            ComponentItem::ComponentInstance(inst) => {
                let Some(iface_index) = component.get_export_index(None, name) else {
                    continue;
                };
                let base = name.split('@').next().unwrap_or(name);
                if base == EVENTS_INTERFACE {
                    on_event = component.get_export_index(Some(&iface_index), "on-event");
                    continue;
                }
                let short = base.rsplit('/').next().unwrap_or(base);
                for (fname, item) in inst.exports(engine) {
                    if let ComponentItem::ComponentFunc(func) = item.ty
                        && let Some(index) = component.get_export_index(Some(&iface_index), fname)
                    {
                        commands.push(command(format!("{short}.{fname}"), index, func));
                    }
                }
            }
            _ => {}
        }
    }
    (commands, on_event)
}

fn command(name: String, index: ComponentExportIndex, ty: ComponentFunc) -> Command {
    let params = ty
        .params()
        .map(|(name, t)| ParamInfo {
            name: naming::to_camel(name),
            ty: convert::wit_type(&t),
        })
        .collect();
    let result = ty.results().next().map(|t| convert::wit_type(&t));
    Command {
        info: CommandInfo {
            name,
            params,
            result,
        },
        index,
        ty,
    }
}

impl ModuleInstance for ComponentInstance {
    fn interrupter(&self) -> Arc<dyn Interrupt> {
        self.control.clone()
    }

    fn call(&mut self, command: &str, args: Value) -> Result<Value> {
        let not_found = || Error::CommandNotFound {
            module: self.host.module.clone(),
            command: command.to_string(),
            commands: self.commands.iter().map(|c| c.info.name.clone()).collect(),
        };
        let wanted = naming::to_kebab(command);
        let cmd = self
            .commands
            .iter()
            .find(|c| c.info.name == command)
            .or_else(|| {
                self.commands
                    .iter()
                    .find(|c| naming::to_kebab(&c.info.name) == wanted)
            })
            .ok_or_else(not_found)?;

        let invalid = |message: String| Error::InvalidArgs {
            command: command.to_string(),
            message,
        };
        let empty = serde_json::Map::new();
        let obj = match &args {
            Value::Object(obj) => obj,
            Value::Null => &empty,
            other => {
                return Err(invalid(format!(
                    "arguments must be an object keyed by parameter name, got {other}"
                )));
            }
        };
        let mut params = Vec::new();
        for (name, ty) in cmd.ty.params() {
            let value = convert::lookup(obj, name).unwrap_or(&Value::Null);
            if value.is_null() && !matches!(ty, Type::Option(_)) {
                let given: Vec<String> = obj.keys().map(|k| format!("`{k}`")).collect();
                return Err(invalid(format!(
                    "missing required key `{}`{}",
                    naming::to_camel(name),
                    if given.is_empty() || convert::lookup(obj, name).is_some() {
                        String::new()
                    } else {
                        format!(" (got {})", given.join(", "))
                    }
                )));
            }
            params.push(
                convert::json_to_val(value, &ty)
                    .map_err(|e| invalid(format!("`{}`: {e}", naming::to_camel(name))))?,
            );
        }
        // Ignored like Tauri ignores them, but a misspelled optional
        // argument would otherwise just look like one that wasn't given.
        for key in obj.keys() {
            let same = |(name, _): (&str, Type)| naming::to_kebab(name) == naming::to_kebab(key);
            if !cmd.ty.params().any(same) {
                report!(
                    Warn,
                    "WASM module `{}`: `{command}` has no parameter `{key}`, so that argument was ignored",
                    self.host.module
                );
            }
        }
        let result_ty = cmd.ty.results().next();
        let mut results = vec![wasmtime::component::Val::Bool(false); cmd.ty.results().len()];
        let index = cmd.index;
        self.call_index(&index, &params, &mut results)?;

        let Some(result) = results.pop() else {
            return Ok(Value::Null);
        };
        // A top-level `result<T, E>` maps to Tauri's `Result<T, E>`
        // semantics: `ok` resolves the promise, `err` rejects it.
        match (result_ty, result) {
            (Some(Type::Result(_)), wasmtime::component::Val::Result(r)) => match r {
                Ok(v) => Ok(v.map(|v| convert::val_to_json(*v)).unwrap_or(Value::Null)),
                Err(e) => Err(Error::Command(
                    e.map(|v| convert::val_to_json(*v)).unwrap_or(Value::Null),
                )),
            },
            (_, v) => Ok(convert::val_to_json(v)),
        }
    }

    fn on_event(&mut self, event: &str, payload: &Value) -> Result<()> {
        let Some(index) = self.on_event else {
            return Ok(());
        };
        let params = [
            wasmtime::component::Val::String(event.to_string()),
            wasmtime::component::Val::String(payload.to_string()),
        ];
        self.call_index(&index, &params, &mut [])
    }

    fn handles_events(&self) -> bool {
        self.on_event.is_some()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        self.commands.iter().map(|c| c.info.clone()).collect()
    }

    fn imports(&self) -> Vec<CommandInfo> {
        self.imports.clone()
    }

    fn requires(&self) -> Vec<String> {
        self.requires.clone()
    }

    fn traps(&self) -> u64 {
        self.traps
    }

    fn host(&self) -> &ModuleHost {
        &self.host
    }

    fn typescript(&self, module: &str) -> Option<String> {
        let mut out = String::new();
        for cmd in &self.commands {
            let params: Vec<(String, String)> = cmd
                .ty
                .params()
                .map(|(n, t)| (naming::to_camel(n), convert::ts_type(&t)))
                .collect();
            let ret = match cmd.ty.results().next() {
                None => "void".to_string(),
                Some(Type::Result(r)) => r
                    .ok()
                    .map(|t| convert::ts_type(&t))
                    .unwrap_or_else(|| "void".into()),
                Some(t) => convert::ts_type(&t),
            };
            let sig = params
                .iter()
                .map(|(n, t)| format!("{}: {t}", js_variable(n)))
                .collect::<Vec<_>>()
                .join(", ");
            let args = params
                .iter()
                .map(|(n, _)| match js_variable(n) {
                    variable if variable == *n => variable,
                    variable => format!("{}: {variable}", js_key(n)),
                })
                .collect::<Vec<_>>()
                .join(", ");
            if let Some(r) = &cmd.info.result {
                out.push_str(&format!("  /** WIT: `{}` -> `{r}` */\n", cmd.info.name));
            }
            out.push_str(&format!(
                "  {fname}: ({sig}): Promise<{ret}> =>\n    invokeModule<{ret}>({module}, {name}, {{ {args} }}),\n",
                fname = js_key(&naming::to_camel(&cmd.info.name)),
                module = js_string(module),
                name = js_string(&cmd.info.name),
            ));
        }
        Some(out)
    }
}
