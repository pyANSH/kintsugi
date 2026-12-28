//! Kintsugi core: consensus and the durable agent engine as pure, deterministic state machines.
//!
//! Nothing in this crate reads a clock, a random source, a socket or a disk. Hosts (the simulator, the
//! browser lab, the real node) feed inputs in and carry outputs out, so the Raft and the engine that are tested
//! in the simulator are the ones that run for real. The hosts themselves are different code.
#![forbid(unsafe_code)]

pub mod agent;
pub mod engine;
pub mod mutants;
pub mod raft;
pub mod rng;
