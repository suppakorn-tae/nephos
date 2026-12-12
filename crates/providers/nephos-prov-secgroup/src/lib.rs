//! Registers the security group kind and defines how group peers resolve to IP sets.

use async_trait::async_trait;
use nephos_core::kinds::Kind;
use nephos_core::provider::{Outcome, Provider, ValidationFailure};
use nephos_core::resource::Resource;
use serde_json::Value;

pub mod peers;

/// Registration stub. The API leaves security group intake disabled until #724.
pub struct SecgroupProvider;

#[async_trait]
impl Provider for SecgroupProvider {
    const KIND: &'static str = Kind::Secgroup.as_str();

    // Keep the stored JSON intact until the firewall implementation owns these shapes.
    type Spec = Value;
    type Status = Value;
    type Ctx = ();

    async fn validate(
        &self,
        _ctx: &(),
        _new: &Value,
        _old: Option<&Value>,
    ) -> Result<(), ValidationFailure> {
        Ok(())
    }

    async fn reconcile(&self, _ctx: &(), _resource: &mut Resource<Value, Value>) -> Outcome {
        Outcome::Done
    }

    async fn delete(&self, _ctx: &(), _resource: &mut Resource<Value, Value>) -> Outcome {
        Outcome::Done
    }
}
