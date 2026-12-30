//! Jade LLDB debug driver. It started as a Rust port of
//! `src/main/debug-driver.ts` (see `docs/jade-feature-inventory.md` §8.4).
//!
//! The driver wraps an interactive `lldb`: it sets breakpoints, controls the
//! program, and changes the text of lldb into a variables tree, a backtrace,
//! and the raw content of buffers.
//!
//! - A comment line with a number ends the reply of each command, so the driver
//!   does not guess with a timer. Some debuggers can thus run at the same time.
//! - One lldb command runs at a time. It has a limit of 10 s, and the start of
//!   the program has a limit of 10 minutes for the password dialog of macOS.
//! - A new launch stops the session before it. `stop` sends `process kill` and
//!   `quit`, and then a SIGKILL after 1 s.
//! - On a stop, the driver reads the backtrace, and then the locals of the
//!   first frame with source.
//! - The program has its own terminal: the one of the caller, or one that the
//!   driver opens. Its text is never in the text of lldb.
//!
//! The higher layers connect the [`DebugEvent`]s and the [`LldbDriver`] methods
//! to the UI. [`LaunchSpec::env`] has the place for `JADE_TELEMETRY_SOCK` and
//! the probe dylib.

mod buffer;
mod driver;
mod parse;
mod pty;
mod stream;
mod types;

pub use driver::LldbDriver;
pub use types::{Breakpoint, BufferData, DebugEvent, LaunchSpec, LocalVariable, StackFrame};

// Re-exported for direct testing / reuse by higher layers.
pub use parse::{parse_backtrace, parse_variables};
