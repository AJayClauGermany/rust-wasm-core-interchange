//! Things that are easy to get wrong, and what the runtime does about them.

mod common;

use std::{sync::mpsc, time::Duration};

use common::*;
use serde_json::{Value, json};
use wasm_backend_core::{
    Backend, Capabilities, Error, ExternalConfig, Limits, LocalPlatform, ModuleConfig, Preopen,
};

/// `!db_*` must hold however the module spells the command.
#[test]
fn a_denied_family_of_commands_stays_denied_in_every_spelling() {
    let (_, builder) = test_builder();
    let b = builder
        .host_command("db_drop", |_, _: Value| Ok::<_, String>("gone"))
        .host_command("version", |_, _: Value| Ok::<_, String>("1"))
        .build()
        .unwrap();
    b.load(
        "ext",
        ModuleConfig::from_path(rust_extism("extism-guest")).capabilities(
            Capabilities::default()
                .allow_host_command("*")
                .deny_host_command("db_*"),
        ),
    )
    .unwrap();
    let call = |command: &str| {
        b.invoke(
            "ext",
            "call_host",
            json!({ "command": command, "args": null }),
        )
    };
    assert_eq!(call("version").unwrap(), json!("1"));
    for spelling in ["db_drop", "db-drop", "dbDrop"] {
        let refused = call(spelling);
        assert!(refused.is_err(), "`{spelling}` got through: {refused:?}");
    }
}

/// `*` means the app's events, not the framework's or the runtime's own.
#[test]
fn modules_can_not_forge_system_events() {
    let (platform, b) = backend();
    b.load(
        "ext",
        ModuleConfig::from_path(rust_extism("extism-guest"))
            .capabilities(Capabilities::default().allow_emit("*")),
    )
    .unwrap();
    platform.emitted.lock().unwrap().clear();
    let emit = |event: &str| b.invoke("ext", "emit_event", json!({ "event": event, "payload": 1 }));
    assert!(emit("app://saved").is_ok());
    for event in [
        "tauri://close-requested",
        "wasm-backend://module-loaded",
        "wasm-backend://module-trapped",
    ] {
        let refused = emit(event);
        assert!(refused.is_err(), "`{event}` got through");
    }
    let emitted = platform.emitted.lock().unwrap();
    assert_eq!(emitted.len(), 1, "{emitted:?}");
}

/// Hot reload exists to fix mistakes, an endless loop included.
#[test]
fn a_hung_call_does_not_block_a_reload() {
    for (engine, path) in [
        ("component", rust_component("component-guest")),
        ("extism", rust_extism("extism-guest")),
    ] {
        let (_, b) = backend();
        // No timeout: nothing but the reload ends the call.
        b.load("m", ModuleConfig::from_path(path)).unwrap();
        let (tx, rx) = mpsc::channel();
        let hung = std::thread::spawn({
            let b = b.clone();
            move || b.invoke("m", "spin", Value::Null)
        });
        std::thread::sleep(Duration::from_millis(300));
        std::thread::spawn({
            let b = b.clone();
            move || tx.send(b.reload("m").map(|i| i.generation))
        });
        let generation = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{engine}: the reload waits for the hung call"));
        assert_eq!(generation.unwrap(), 1);
        let ended = hung.join().unwrap();
        assert!(
            matches!(&ended, Err(Error::Runtime(m)) if m.contains("reloaded")),
            "{engine}: {ended:?}"
        );
        // The interrupted call belongs to the old version: the new one has
        // a clean record.
        let info = b.module("m").unwrap();
        assert_eq!((info.traps, info.stopped), (0, false));
        assert!(b.invoke("m", "count", Value::Null).is_ok(), "{engine}");
    }
}

/// Every engine starts over from fresh memory after a trap.
#[test]
fn a_trap_resets_memory_in_both_engines() {
    for (engine, path) in [
        ("component", rust_component("component-guest")),
        ("extism", rust_extism("extism-guest")),
    ] {
        let (_, b) = backend();
        b.load("m", ModuleConfig::from_path(path)).unwrap();
        let count = || b.invoke("m", "count", Value::Null).unwrap();
        assert_eq!((count(), count()), (json!(1), json!(2)));
        assert!(b.invoke("m", "crash", Value::Null).is_err());
        assert_eq!(count(), json!(1), "{engine}");
    }
}

/// Switching off a module that hangs stops it, instead of leaving it to
/// burn a CPU core out of sight.
#[test]
fn a_hung_call_ends_when_its_module_is_disabled() {
    for (engine, path) in [
        ("component", rust_component("component-guest")),
        ("extism", rust_extism("extism-guest")),
    ] {
        let (_, b) = backend();
        b.load("m", ModuleConfig::from_path(path)).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn({
            let b = b.clone();
            move || tx.send(b.invoke("m", "spin", Value::Null))
        });
        std::thread::sleep(Duration::from_millis(300));
        b.disable("m").unwrap();
        let ended = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{engine}: the call still runs"));
        assert!(
            matches!(&ended, Err(Error::Runtime(m)) if m.contains("disabled")),
            "{engine}: {ended:?}"
        );
    }
}

/// A call that ends in time is left alone by a reload.
#[test]
fn a_reload_waits_for_a_short_call() {
    let (_, builder) = test_builder();
    let b = builder
        .host_command("nap", |_, _: Value| {
            std::thread::sleep(Duration::from_millis(500));
            Ok::<_, String>("rested")
        })
        .build()
        .unwrap();
    b.load(
        "m",
        ModuleConfig::from_path(rust_component("component-guest"))
            .capabilities(Capabilities::default().allow_host_command("nap")),
    )
    .unwrap();
    let call = std::thread::spawn({
        let b = b.clone();
        move || {
            b.invoke(
                "m",
                "call-host",
                json!({ "command": "nap", "args": "null" }),
            )
        }
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(b.reload("m").unwrap().generation, 1);
    assert_eq!(call.join().unwrap().unwrap(), json!("\"rested\""));
}

/// "Not loaded" is useless without the reason, which the backend knows.
#[test]
fn errors_say_what_to_fix() {
    let (_, b) = backend();
    let path = rust_component("component-guest");
    let missing = path.with_file_name("nope.wasm");
    assert!(b.load("late", ModuleConfig::from_path(&missing)).is_err());
    b.load(
        "m",
        ModuleConfig::from_path(&path).capabilities(Capabilities::default().timeout_ms(50)),
    )
    .unwrap();
    let error = |module: &str, command: &str, args: Value| {
        b.invoke(module, command, args).unwrap_err().to_string()
    };

    let e = error("late", "greet", Value::Null);
    assert!(e.contains("can't read") && e.contains("nope.wasm"), "{e}");
    let e = error("nobody", "greet", Value::Null);
    assert_eq!(e, "there is no WASM module named `nobody`");
    let e = error("m", "gret", Value::Null);
    assert!(e.contains("it has: greet, add,"), "{e}");
    let e = error("m", "greet", json!({ "nme": "Ada" }));
    assert!(e.contains("missing required key `name` (got `nme`)"), "{e}");
    let e = error("m", "spin", Value::Null);
    assert!(
        e.contains("timed out after 50 ms") && e.contains("`timeoutMs`"),
        "{e}"
    );
    // The panic message, not just "unreachable".
    let e = error("m", "crash", Value::Null);
    assert!(e.contains("crash requested"), "{e}");

    let listen = Capabilities::default().listen("app://*");
    let e = b
        .load("l", ModuleConfig::from_path(&path).capabilities(listen))
        .unwrap_err()
        .to_string();
    assert!(e.contains("exact event names"), "{e}");
    let e = b
        .load("home", ModuleConfig::from_path("$HOME/x.wasm"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("unknown directory `$HOME`"), "{e}");
}

/// Capabilities the module's engine doesn't have are pointed out.
#[test]
fn capabilities_without_effect_are_warned_about() {
    let (_, b) = backend();
    let warnings = |path, caps| {
        b.load("m", ModuleConfig::from_path(path).capabilities(caps))
            .unwrap()
            .warnings
            .join("\n")
    };
    let hosts = Capabilities::default().allow_host("example.com");
    let network = Capabilities::default().network(true).stdio(true);
    let wit = rust_component("component-guest");
    let extism = rust_extism("extism-guest");
    // This guest imports the state store without being granted any of it.
    let state = |c: &Capabilities| c.clone().allow_state("*");
    assert!(warnings(&wit, state(&hosts)).contains("`capabilities.allowedHosts` does nothing"));
    assert_eq!(warnings(&wit, state(&network)), "");
    assert_eq!(warnings(&extism, hosts), "");
    let w = warnings(&extism, network);
    assert!(
        w.contains("wasi.network` does nothing") && w.contains("wasi.stdio` does nothing"),
        "{w}"
    );
    let w = warnings(&extism, Capabilities::default().deny_emit("a://*"));
    assert!(w.contains("nothing is allowed"), "{w}");
    let w = warnings(&extism, Capabilities::default().allow_emit("tauri://*"));
    assert!(w.contains("can never emit"), "{w}");
}

/// Plugins sharing capabilities are still kept apart, and limited.
#[test]
fn external_plugins_are_confined_by_default() {
    let dir = std::env::temp_dir().join(format!("wasm-core-confined-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let plugins = dir.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let guest = rust_extism("extism-guest");
    for name in ["notes", "weather", "we ird"] {
        std::fs::copy(&guest, plugins.join(format!("{name}.wasm"))).unwrap();
    }
    let (_, builder) = test_builder();
    let b = builder
        .limits(Limits::default().memory_limit_mb(64))
        .external(
            ExternalConfig::new(&plugins).capabilities(
                Capabilities::default()
                    .allow_emit("plugin://$MODULE/*")
                    .preopen(Preopen::new(dir.join("data/$MODULE"), "/data")),
            ),
        )
        .build()
        .unwrap();
    b.load_all([]);
    let emit = |module: &str, event: &str| {
        b.invoke(
            module,
            "emit_event",
            json!({ "event": event, "payload": 1 }),
        )
    };
    assert!(emit("notes", "plugin://notes/saved").is_ok());
    assert!(emit("notes", "plugin://weather/rain").is_err());
    let info = b.module("notes").unwrap();
    assert_eq!(info.capabilities.events.emit, ["plugin://notes/*"]);
    assert!(dir.join("data/notes").is_dir());
    // What the app sets wins; what nobody set is not unlimited.
    assert_eq!(info.capabilities.memory_limit_mb, Some(64));
    assert_eq!(info.capabilities.timeout_ms, Limits::EXTERNAL.timeout_ms);
    // The app's own modules have only the limits the app sets.
    let own = b.load("own", ModuleConfig::from_path(&guest)).unwrap();
    assert_eq!(own.capabilities.timeout_ms, None);

    let inactive = b.inactive();
    assert_eq!(inactive.len(), 1);
    assert!(
        inactive[0].message.contains("rename `we ird`"),
        "{}",
        inactive[0].message
    );
    // Windows doesn't delete directories that modules have open.
    drop(b);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The shortest way to a running module outside a framework.
#[test]
fn a_local_platform_is_all_a_plain_program_needs() {
    let data = std::env::temp_dir().join(format!("wasm-core-local-{}", std::process::id()));
    let (tx, rx) = mpsc::channel();
    let platform = LocalPlatform::new(&data).on("app://hi", move |payload| {
        tx.send(payload).unwrap();
    });
    let b = Backend::builder(platform).build().unwrap();
    b.load(
        "m",
        ModuleConfig::from_path(rust_component("component-guest"))
            .capabilities(Capabilities::default().allow_emit("app://*")),
    )
    .unwrap();
    let sum: i32 = b.call("m", "add", json!({ "a": 1, "b": 2 })).unwrap();
    assert_eq!(sum, 3);
    let sum: i32 = block_on(b.call_async("m", "add", json!({ "a": 1, "b": 2 }))).unwrap();
    assert_eq!(sum, 3);
    b.invoke(
        "m",
        "emit-event",
        json!({ "name": "app://hi", "payload": "7" }),
    )
    .unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), json!(7));
}
