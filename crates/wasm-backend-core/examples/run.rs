//! Load a module and call it, without an app around it.
//!
//! ```sh
//! cargo run --example run -- greeter.wasm                          # what it offers and needs
//! cargo run --example run -- greeter.wasm greet '{"name":"Ada"}'   # call a command
//! ```
//!
//! The module gets a state store in memory and may emit any event, but there
//! are no host commands: register the ones yours needs below.

use serde_json::Value;
use wasm_backend_core::{Backend, Capabilities, LocalPlatform, ModuleConfig};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: run <module.wasm> [command] [json arguments]")?;
    let command = args.next();
    let input: Value = match args.next() {
        Some(json) => serde_json::from_str(&json)?,
        None => Value::Null,
    };

    let backend = Backend::builder(LocalPlatform::new("./data"))
        .host_command("app_version", |_call, _args: ()| {
            Ok::<_, String>(env!("CARGO_PKG_VERSION"))
        })
        .build()?;
    let info = backend.load(
        "module",
        ModuleConfig::from_path(path).capabilities(
            Capabilities::default()
                .allow_host_command("*")
                .allow_emit("*")
                .allow_state("*")
                .timeout_ms(10_000),
        ),
    )?;

    match command {
        Some(command) => println!("{:#}", backend.invoke("module", &command, input)?),
        None => {
            println!("engine: {:?}", info.engine);
            for command in &info.commands {
                let params: Vec<String> = command
                    .params
                    .iter()
                    .map(|p| format!("{}: {}", p.name, p.ty))
                    .collect();
                let result = command.result.as_deref().unwrap_or("()");
                println!(
                    "command: {}({}) -> {result}",
                    command.name,
                    params.join(", ")
                );
            }
            for import in &info.requires {
                println!("imports: {import}");
            }
        }
    }
    Ok(())
}
