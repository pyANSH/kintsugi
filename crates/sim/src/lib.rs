//! A whole cluster, its network, its disks, its workers and the outside world inside one deterministic
//! universe. Same scenario, same history, bit for bit, natively and in the browser.
//!
//! [`World`] is the way in: give it a [`op::Scenario`], let time pass, do things to it, look at it.
//!
//! `world` holds the parts and the event loop. The actors are `node`, `worker` and `client`; they talk through
//! `net` and wait on the queue in `ctx`. `check` watches what really happened and `story` tells it to people.
//!
//! `hunt` looks for histories in which a rule breaks: `nemesis` makes the trouble, `shrink` takes away what a find does
//! not need.
#![forbid(unsafe_code)]

pub mod agents;
mod check;
mod client;
mod ctx;
pub mod disk;
pub mod hunt;
mod nemesis;
mod net;
mod node;
pub mod op;
pub mod services;
mod session;
mod shrink;
mod story;
mod timing;
pub mod view;
mod view_build;
mod worker;
mod world;

pub use story::{bowls, capital};
pub use view_build::waits_for;
pub use world::World;
