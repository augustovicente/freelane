//! lanemux — a local, OpenAI-compatible gateway with selectable cost modes.
//!
//! M1 is deliberately small: configuration resolves provider credentials,
//! the provider layer speaks OpenAI-compatible HTTP, and the router picks the
//! first eligible endpoint. Scoring, hedging and admission arrive in M2/M3.

pub mod catalog;
pub mod config;
pub mod mode;
pub mod model;
pub mod presets;
pub mod provider;
pub mod router;
pub mod secret;
pub mod server;
pub mod spec;
