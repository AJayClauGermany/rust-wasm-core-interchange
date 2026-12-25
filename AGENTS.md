# wasm-backend-core, for AI agents

This is the runtime that loads, sandboxes, calls and hot reloads WebAssembly
modules in a Rust program. In a **Tauri** app, use
[tauri-plugin-wasm-backend](https://github.com/AJayClauGermany/tauri-plugin-wasm-backend)
instead of this crate, and read its `AGENTS.md`.

## Using it in a program

The [README](README.md#using-the-core) has the code. In short:

1. `Backend::builder(LocalPlatform::new(data_dir))`. Implement `Platform`
   yourself only to connect a framework's own events and directories.
2. `.host_command(name, |call, args| Ok::<_, String>(result))` for each thing
   modules may ask of the program. They run with its full rights: validate
   the arguments.
3. `backend.load(name, ModuleConfig::from_path(path).capabilities(…))?`.
   Without capabilities a module can only compute and log. Grant the
   narrowest that works, not `"*"` to get rid of an error.
4. `backend.call(name, command, args)?`, or `call_async` in async code: the
   others block the thread. Arguments are an object keyed by parameter name.

Errors: `Error::Command(value)` is what the module itself returned as an
error. Every other variant is a problem around the call, and its message says
what to change. After `Error::Runtime` (a crash or timeout) the module starts
with fresh memory; only its state store is kept.

Read the log. In debug builds it goes to stderr as `[wasm_backend] …` unless
a `log` logger is set; a `WARN` when a module loads is usually the mistake
you are looking for.

## Looking at a module

```sh
cargo run --example run -- module.wasm                          # commands, imports, warnings
cargo run --example run -- module.wasm greet '{"name":"Ada"}'   # call one
```

## Changing this repository

| Path                                        | What                                                     |
|---------------------------------------------|----------------------------------------------------------|
| `crates/wasm-backend-core/src/registry.rs`  | `Backend`: loading, calling, reloading, external plugins |
| `…/src/capabilities.rs`                     | What modules may do, and how names are matched           |
| `…/src/engine/`                             | The two engines: `component/` (WIT) and `extism.rs`      |
| `…/src/platform.rs`                         | `Platform`, `LocalPlatform`, `$APPDATA`-style paths      |
| `…/tests/misuse.rs`                         | What happens when things are used wrongly: extend it     |
| `crates/wasm-backend-ffi`                   | The C interface; its header is checked by a test         |
| `guests/`, `hosts/`                         | Modules and hosts by language, built by the tests        |

- Both engines must behave the same: a change to one needs its counterpart.
- Error messages are part of the interface: say what is wrong and what to do.
- `crates/wasm-backend-core/wit/backend.wit` is copied to the Tauri plugin,
  whose tests compare the two.
- `wasmtime`, `wasmtime-wasi`, `wit-component` and `extism` are updated
  together (README, "Updating wasmtime").

```sh
rustup target add wasm32-wasip2 wasm32-unknown-unknown
(cd guests/javascript && npm ci)
WASM_CORE_REQUIRE_ALL_GUESTS=1 cargo test --workspace
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings
```
