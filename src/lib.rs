//! Shared application logic for `docker_maid`.

pub mod activity;
pub mod agent_skill;
mod cache_budget;
pub mod config;
pub mod configurator;
pub mod executor;
pub mod inventory;
pub mod labels;
pub mod machine;
pub mod observation;
pub mod plan;
pub mod refusal;
pub mod spawn;
pub mod stamp;
pub mod state;
pub mod wakeup;
