//! Packet-processing model extraction.
//!
//! `PacketProcessor` owns the full packet model and runs the entire
//! `process_packets` + `dispatch_event` pipeline, publishing a coalesced
//! [`ModelSnapshot`] / [`ViewState`] for the UI and returning worker-only
//! [`WorkerAction`] side effects for the worker thread.

pub mod chat_log;
pub mod contract;
pub mod health;
pub mod mission_tracker;
pub(crate) mod party_alerts;
pub mod processor;
pub mod realm_discovery;
pub mod worker;

#[cfg(test)]
pub(crate) mod test_harness;

pub use contract::{AccountOperationScope, AudioCommand, ControlMsg, ViewState};
pub use health::HealthMonitor;
pub use mission_tracker::{
    MissionCategory, MissionEntryView, MissionView, ObjectiveKind, ObjectiveView, RewardGroup,
    RewardView, WornReqView,
};
pub use processor::PacketProcessor;
#[allow(unused_imports)]
pub use processor::ProcessorInitError;
pub use worker::{spawn as spawn_worker, WorkerHandle};
