//! Fake typed providers (vpc, subnet, vm) and their registry for the typed-adapter tests.

use super::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Records every provider call, in order, for idempotency assertions.
#[derive(Clone, Debug, Default)]
pub(super) struct CallLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl CallLog {
    pub(super) fn new() -> Self {
        Self::default()
    }
    pub(super) fn push(&self, step: &str) {
        self.0.lock().expect("log lock").push(step.to_owned());
    }
    pub(super) fn get(&self) -> Vec<String> {
        self.0.lock().expect("log lock").clone()
    }
}

/// Fake typed provider for kind `vpc`: assign-zone → allocate-vrf → ready.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct VpcStatus {
    pub(super) sdn_zone: Option<String>,
    pub(super) vrf_vni: Option<i32>,
    pub(super) ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct VpcSpec {
    pub(super) name: String,
}

pub(super) struct VpcCtx;

pub(super) struct VpcProvider(CallLog);

#[async_trait::async_trait]
impl nephos_core::provider::Provider for VpcProvider {
    const KIND: &'static str = "vpc";
    type Spec = VpcSpec;
    type Status = VpcStatus;
    type Ctx = VpcCtx;

    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        _new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), nephos_core::provider::ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("vpc-reconcile");
        if r.status.sdn_zone.is_none() {
            r.status.sdn_zone = Some("nxzone".to_owned());
            return nephos_core::provider::Outcome::Progress(nephos_core::provider::Step {
                seq: 0,
                name: "assign-zone",
                outcome: nephos_core::operation::StepOutcome::Ok,
            });
        }
        if r.status.vrf_vni.is_none() {
            r.status.vrf_vni = Some(1000);
            return nephos_core::provider::Outcome::Progress(nephos_core::provider::Step {
                seq: 1,
                name: "allocate-vrf",
                outcome: nephos_core::operation::StepOutcome::Ok,
            });
        }
        if !r.status.ready {
            r.status.ready = true;
            r.mark_observed();
            return nephos_core::provider::Outcome::Done;
        }
        nephos_core::provider::Outcome::Done
    }

    async fn delete(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("vpc-delete");
        r.status = VpcStatus::default();
        nephos_core::provider::Outcome::Done
    }
}

/// Fake typed provider for kind `subnet`: allocate → ready.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct SubnetStatus {
    pub(super) cidr: Option<String>,
    pub(super) ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct SubnetSpec {
    pub(super) cidr: Option<String>,
}

pub(super) struct SubnetCtx;
pub(super) struct SubnetProvider(CallLog);

#[async_trait::async_trait]
impl nephos_core::provider::Provider for SubnetProvider {
    const KIND: &'static str = "subnet";
    type Spec = SubnetSpec;
    type Status = SubnetStatus;
    type Ctx = SubnetCtx;

    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        _new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), nephos_core::provider::ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("subnet-reconcile");
        if r.status.cidr.is_none() {
            r.status.cidr = Some("172.16.1.0/24".to_owned());
            return nephos_core::provider::Outcome::Progress(nephos_core::provider::Step {
                seq: 0,
                name: "allocate-cidr",
                outcome: nephos_core::operation::StepOutcome::Ok,
            });
        }
        if !r.status.ready {
            r.status.ready = true;
            r.mark_observed();
            return nephos_core::provider::Outcome::Done;
        }
        nephos_core::provider::Outcome::Done
    }

    async fn delete(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("subnet-delete");
        r.status = SubnetStatus::default();
        nephos_core::provider::Outcome::Done
    }
}

/// Fake typed provider for kind `vm`: place → ready.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct VmStatus {
    pub(super) vmid: Option<i32>,
    pub(super) ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(super) struct VmSpec {
    pub(super) vmid: Option<i32>,
}

pub(super) struct VmCtx;
pub(super) struct VmProvider(CallLog);

#[async_trait::async_trait]
impl nephos_core::provider::Provider for VmProvider {
    const KIND: &'static str = "vm";
    type Spec = VmSpec;
    type Status = VmStatus;
    type Ctx = VmCtx;

    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        _new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), nephos_core::provider::ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("vm-reconcile");
        if r.status.vmid.is_none() {
            r.status.vmid = Some(100);
            return nephos_core::provider::Outcome::Progress(nephos_core::provider::Step {
                seq: 0,
                name: "place",
                outcome: nephos_core::operation::StepOutcome::Ok,
            });
        }
        if !r.status.ready {
            r.status.ready = true;
            r.mark_observed();
            return nephos_core::provider::Outcome::Done;
        }
        nephos_core::provider::Outcome::Done
    }

    async fn delete(
        &self,
        _ctx: &Self::Ctx,
        r: &mut nephos_core::resource::Resource<Self::Spec, Self::Status>,
    ) -> nephos_core::provider::Outcome {
        self.0.push("vm-delete");
        r.status = VmStatus::default();
        nephos_core::provider::Outcome::Done
    }
}

/// Registers the three fake typed providers and returns their call logs.
pub(super) fn typed_registry() -> (Registry, CallLog, CallLog, CallLog) {
    let vpc_log = CallLog::new();
    let subnet_log = CallLog::new();
    let vm_log = CallLog::new();
    let mut registry = Registry::new();
    registry.register(Box::new(crate::operations::adapter::TypedProvider::new(
        VpcProvider(vpc_log.clone()),
        VpcCtx,
    )));
    registry.register(Box::new(crate::operations::adapter::TypedProvider::new(
        SubnetProvider(subnet_log.clone()),
        SubnetCtx,
    )));
    registry.register(Box::new(crate::operations::adapter::TypedProvider::new(
        VmProvider(vm_log.clone()),
        VmCtx,
    )));
    (registry, vpc_log, subnet_log, vm_log)
}
