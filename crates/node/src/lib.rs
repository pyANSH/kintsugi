//! The real node: the same core the simulator tests, on real disks, sockets and processes.
#![forbid(unsafe_code)]

/// As everywhere, except that nobody has to be there to read it, as after `kin run .. 2>&1 | head`: what `kin` was
/// started for goes on. The same holds for the two below.
#[macro_export]
macro_rules! println {
    ($($text:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($text)*); }};
}

#[macro_export]
macro_rules! eprintln {
    ($($text:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($text)*); }};
}

#[macro_export]
macro_rules! eprint {
    ($($text:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stderr(), $($text)*); }};
}

pub mod client;
pub mod cluster;
pub mod crc;
mod files;
pub mod hook;
pub mod http;
pub mod lab;
pub mod ledger;
pub mod live;
pub mod local;
pub mod mcp;
pub mod peer;
pub mod proof;
pub mod run;
pub mod server;
mod shell;
pub mod storage;
pub mod torture;
pub mod wire;
pub mod worker;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// `1 step`, but `2 steps`.
pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
