use serde_json::Value;

use super::target::Target;

pub trait GameAdapter {
    fn id(&self) -> &str;
    fn matches(&self, _target: &Target) -> bool {
        true
    }
    fn read_settings(&self) -> Option<Value> {
        None
    }
    fn poll(&mut self, _now_qpc: u64) -> Option<Value> {
        None
    }
    fn summarize(&self) -> Option<Value> {
        None
    }
}

pub struct GenericAdapter;

impl GameAdapter for GenericAdapter {
    fn id(&self) -> &str {
        "generic"
    }
}
