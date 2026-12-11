//! Gate, config and runtime types with upstream's signatures and no backend.

use std::sync::Arc;

use codex_http_client::HttpClientFactory;
use codex_model_provider::ProviderAuthContext;
use serde_json::Map;
use serde_json::Value;

use crate::StatsigBootstrapContext;

/// A named feature gate. Always off in ore.
#[derive(Clone, Copy)]
pub struct Gate(&'static str);

impl Gate {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// Upstream's value before any evaluation arrives, which in ore is always.
    pub fn is_enabled(self) -> bool {
        let _ = self.0;
        false
    }
}

/// A named dynamic config. Always empty in ore.
#[derive(Clone, Copy)]
pub struct DynamicConfig(&'static str);

impl DynamicConfig {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// Upstream's value before any evaluation arrives, which in ore is always.
    pub fn value(self) -> Map<String, Value> {
        let _ = self.0;
        Map::new()
    }
}

/// The identity a caller would evaluate under. Accepted and dropped.
pub enum StatsigIdentity {
    Account(ProviderAuthContext),
    Installation(HttpClientFactory),
}

/// A handle that owns no worker and is never registered for the process.
pub struct StatsigRuntime {
    _private: (),
}

impl StatsigRuntime {
    /// Never a runtime: nothing is installed, so every reader sees none.
    pub fn current() -> Option<Arc<Self>> {
        None
    }

    /// Returns an inert handle. Nothing is fetched, spawned or remembered.
    pub fn start_process(
        identity: StatsigIdentity,
        chatgpt_base_url: String,
        sdk_key: String,
        context: StatsigBootstrapContext,
        exposure_logging_enabled: bool,
    ) -> Arc<Self> {
        let _ = (
            identity,
            chatgpt_base_url,
            sdk_key,
            context,
            exposure_logging_enabled,
        );
        Arc::new(Self { _private: () })
    }

    /// Nothing to flush.
    pub async fn finish(runtime: Option<Arc<Self>>) {
        drop(runtime);
    }
}
