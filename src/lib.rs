//! lanemux — a local, OpenAI-compatible gateway with selectable cost modes.
//!
//! M1 is the provider-agnostic skeleton. M2 makes availability, quota, spend
//! and prices measured, persisted and used by eligibility. M3 adds the
//! normalizer, the three objectives, session stickiness, cost-gated hedging
//! and the degradation ladder.

pub mod admission;
pub mod catalog;
pub mod clock;
pub mod compression;
pub mod config;
pub mod copilot;
pub mod dashboard;
pub mod mode;
pub mod model;
pub mod models;
pub mod presets;
pub mod pricing;
pub mod provider;
pub mod quality;
pub mod response;
pub mod router;
pub mod secret;
pub mod server;
pub mod setup;
pub mod sha256;
pub mod spec;
pub mod state;
pub mod stats;
pub mod store;
pub mod sync;
