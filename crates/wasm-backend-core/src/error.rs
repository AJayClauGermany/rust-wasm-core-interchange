use serde::{Serialize, ser::Serializer};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// An error reported by the [`Platform`](crate::Platform) (e.g. a
    /// `tauri::Error` when resolving a directory).
    #[error(transparent)]
    Platform(Box<dyn std::error::Error + Send + Sync>),
    /// No module has this name: it was never configured, loaded or found in
    /// the plugins directory.
    #[error("there is no WASM module named `{0}`")]
    ModuleNotFound(String),
    /// The module is known, but failed to load or was refused.
    /// [`Backend::inactive`](crate::Backend::inactive) lists these, and
    /// [`Backend::enable`](crate::Backend::enable) tries again.
    #[error("WASM module `{module}` is not loaded ({message})")]
    NotLoaded { module: String, message: String },
    #[error("WASM module `{module}` has no command `{command}` ({})", available(.commands))]
    CommandNotFound {
        module: String,
        command: String,
        /// The commands it does have.
        commands: Vec<String>,
    },
    #[error("WASM module `{module}` failed to load: {message}")]
    Load { module: String, message: String },
    #[error("invalid arguments for `{command}`: {message}")]
    InvalidArgs { command: String, message: String },
    /// The command ran and returned an error value (e.g. the `err` case of a
    /// WIT `result`, or an Extism plugin error). Serialized as the value
    /// itself, so the frontend receives exactly what the module returned.
    #[error("{}", display_value(.0))]
    Command(serde_json::Value),
    /// The call didn't return: the module trapped (a panic, an uncaught
    /// exception, a timeout, running out of memory), or was reloaded,
    /// disabled or unloaded while it hung. If the module said why (a panic
    /// message, a JavaScript error), the message has it.
    #[error("WASM runtime error: {0}")]
    Runtime(String),
    /// The module trapped more often than its `maxRestarts` capability
    /// allows and stays stopped until it is reloaded.
    #[error("WASM module `{module}` was stopped after trapping {traps} times and must be reloaded")]
    Stopped { module: String, traps: u32 },
    /// The module is switched off (`enabled: false` in its configuration,
    /// or [`Backend::disable`](crate::Backend::disable)) until
    /// [`Backend::enable`](crate::Backend::enable) is called.
    #[error("WASM module `{0}` is disabled")]
    Disabled(String),
    /// A module's state could not be read from or written to the
    /// [`StateStore`](crate::StateStore).
    #[error("WASM module state: {0}")]
    State(String),
    #[error("{0}")]
    NotAllowed(String),
    #[error(
        "reentrant call into WASM module `{0}` (a host command called back into the module that invoked it)"
    )]
    Reentrant(String),
    #[error("the `{0}` engine is not enabled; enable the `{0}` cargo feature of wasm-backend-core")]
    EngineDisabled(&'static str),
}

impl Error {
    /// Wrap an error coming from the platform integration.
    pub fn platform(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Platform(error.into())
    }
}

fn available(commands: &[String]) -> String {
    if commands.is_empty() {
        "it exports none".to_string()
    } else {
        format!("it has: {}", commands.join(", "))
    }
}

fn display_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Serialize for Error {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Error::Command(value) => value.serialize(serializer),
            other => serializer.serialize_str(other.to_string().as_ref()),
        }
    }
}
