//! Kintsugi core: consensus and the durable agent engine as pure, deterministic state machines.
//!
//! Nothing in this crate reads a clock, a random source, a socket or a disk. Hosts (the simulator, the
//! browser lab, the real node) feed inputs in and carry outputs out, so the code that is tested in the
//! simulator is the code that runs for real.
#![forbid(unsafe_code)]

pub mod agent;
pub mod engine;
pub mod mutants;
pub mod raft;
pub mod rng;
