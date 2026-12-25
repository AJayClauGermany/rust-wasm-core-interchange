//! Logging that is seen even before an app set up a logger.
//!
//! Everything goes through the `log` crate. Without a logger that means
//! nowhere, and a new app usually has none: a module that fails to load, a
//! misspelled capability or a module's own `log` calls would all be silent.
//! So in debug builds, messages go to stderr until a logger is set.

use std::fmt::Arguments;

use log::{Level, LevelFilter};

pub(crate) fn write(level: Level, target: &str, message: Arguments<'_>) {
    // The level the `log` crate starts with, until a logger raises it.
    let no_logger = log::max_level() == LevelFilter::Off;
    if cfg!(debug_assertions) && no_logger && level <= Level::Info {
        eprintln!("[{target}] {level}: {message}");
    } else {
        log::log!(target: target, level, "{message}");
    }
}

/// `report!(Warn, "...")`: like `log::warn!`, through [`write`].
macro_rules! report {
    ($level:ident, $($message:tt)+) => {
        $crate::logging::write(
            log::Level::$level,
            "wasm_backend",
            format_args!($($message)+),
        )
    };
}
pub(crate) use report;
