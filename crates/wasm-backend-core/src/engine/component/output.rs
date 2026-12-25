//! What a component prints.
//!
//! WASI output is not a capability a module has to be granted: it may log
//! anyway. So without `wasi.stdio`, stdout and stderr go to the log line by
//! line instead of nowhere, and `console.log` or `println!` just work. The
//! end of stderr is also kept as the reason of a trap, since that is where
//! language runtimes write a panic message or an uncaught exception.

use std::{
    io::Write,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use wasmtime_wasi::{
    cli::{IsTerminal, StdoutStream},
    p2::{OutputStream, Pollable, StreamError},
};

use super::ModuleHost;

/// A line longer than this is logged in pieces.
const LINE_MAX: usize = 8 * 1024;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Stream {
    Out,
    Err,
}

/// One of a component's output streams. Clones share the unfinished line.
#[derive(Clone)]
pub(super) struct Output {
    host: Arc<ModuleHost>,
    stream: Stream,
    line: Arc<Mutex<Vec<u8>>>,
}

impl Output {
    pub fn new(host: Arc<ModuleHost>, stream: Stream) -> Self {
        Self {
            host,
            stream,
            line: Arc::default(),
        }
    }

    fn accept(&self, bytes: &[u8]) {
        if self.host.capabilities.wasi.stdio {
            // Nothing sensible to do if the app's own output is gone.
            let _ = match self.stream {
                Stream::Out => std::io::stdout().write_all(bytes),
                Stream::Err => std::io::stderr().write_all(bytes),
            };
        }
        let mut line = self.line.lock().unwrap_or_else(|e| e.into_inner());
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            line.extend_from_slice(part);
            if part.ends_with(b"\n") || line.len() >= LINE_MAX {
                self.finish(&mut line);
            }
        }
    }

    /// Handle what was written after the last line break, when a call ends.
    pub fn flush_line(&self) {
        self.finish(&mut self.line.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn finish(&self, line: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end();
        if !text.is_empty() {
            if self.stream == Stream::Err {
                self.host.note(text);
            }
            if !self.host.capabilities.wasi.stdio {
                self.host.log(log::Level::Info, text);
            }
        }
        line.clear();
    }
}

impl IsTerminal for Output {
    fn is_terminal(&self) -> bool {
        self.host.capabilities.wasi.stdio
            && match self.stream {
                Stream::Out => IsTerminal::is_terminal(&std::io::stdout()),
                Stream::Err => IsTerminal::is_terminal(&std::io::stderr()),
            }
    }
}

impl StdoutStream for Output {
    fn async_stream(&self) -> Box<dyn tokio::io::AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }

    // Written to directly rather than by a background task, so that nothing
    // is still on its way when a call traps.
    fn p2_stream(&self) -> Box<dyn OutputStream> {
        Box::new(self.clone())
    }
}

#[wasmtime_wasi::async_trait]
impl Pollable for Output {
    async fn ready(&mut self) {}
}

impl OutputStream for Output {
    fn write(&mut self, bytes: bytes::Bytes) -> Result<(), StreamError> {
        self.accept(&bytes);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), StreamError> {
        Ok(())
    }

    fn check_write(&mut self) -> Result<usize, StreamError> {
        Ok(64 * 1024)
    }
}

impl tokio::io::AsyncWrite for Output {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.accept(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
