use pretty_assertions::assert_eq;
use serde_json::Map;

use crate::DynamicConfig;
use crate::Gate;
use crate::StatsigRuntime;

#[test]
fn every_gate_is_off() {
    assert!(!Gate::new("any_gate").is_enabled());
}

#[test]
fn every_dynamic_config_is_empty() {
    assert_eq!(DynamicConfig::new("any_config").value(), Map::new());
}

#[test]
fn no_runtime_is_ever_installed() {
    assert!(StatsigRuntime::current().is_none());
}
