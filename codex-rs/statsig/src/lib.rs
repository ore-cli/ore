//! ore: an inert stand-in for upstream's Statsig feature-gate client.
//!
//! Upstream's crate evaluates gates and dynamic configs through the Statsig
//! SDK, fetched from a vendor endpoint and keyed by a client key its own
//! release builds compile in. Ore ships none of that: this crate keeps the
//! public API its callers use, every gate reads `false`, every dynamic config
//! reads empty -- the values upstream itself falls back to before evaluations
//! arrive -- and no runtime is ever installed.

mod evaluations;

pub use codex_backend_client::StatsigBootstrapContext;
pub use evaluations::DynamicConfig;
pub use evaluations::Gate;
pub use evaluations::StatsigIdentity;
pub use evaluations::StatsigRuntime;

#[cfg(test)]
#[path = "evaluations_tests.rs"]
mod tests;
