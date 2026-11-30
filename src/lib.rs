//! Test bench for a read-only AI advisory layer sitting on an OPC UA subscription.
//!
//! Data path, all in this crate:
//!
//! ```text
//! plant (simulated) -> OPC UA server -> subscription -> cache -> guard -> engine -> advisory
//!                                            |                                       |
//!                                            +--> stream.jsonl (replayable)          +--> advisories.jsonl
//! ```
//!
//! Nothing here ever writes to the server: the advisor only subscribes.

pub mod cache;
pub mod canon;
pub mod engine;
pub mod model;
pub mod nodes;
pub mod plant;
pub mod record;
