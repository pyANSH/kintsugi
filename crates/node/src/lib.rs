//! The real node: the same core the simulator tests, on real disks, sockets and processes.
#![forbid(unsafe_code)]

pub mod client;
pub mod cluster;
pub mod crc;
pub mod hook;
pub mod http;
pub mod lab;
pub mod ledger;
pub mod live;
pub mod local;
pub mod mcp;
pub mod peer;
pub mod run;
pub mod server;
pub mod storage;
pub mod torture;
pub mod wire;
pub mod worker;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T, E = Error> = std::result::Result<T, E>;
