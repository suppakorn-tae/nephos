//! Object-only request body for replacing project quotas.

use std::fmt;

use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use utoipa::ToSchema;

/// Replacement quota caps. Omitted and null limits are unlimited.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields, remote = "Self")]
pub struct SetProjectQuotaRequest {
    pub max_vcpu: Option<i32>,
    pub max_memory_mib: Option<i64>,
    pub max_disk_gib: Option<i32>,
    pub max_vpcs: Option<i32>,
    pub max_subnets_per_vpc: Option<i32>,
    pub max_pseudo_public_ips: Option<i32>,
}

impl<'de> Deserialize<'de> for SetProjectQuotaRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct QuotaObject;

        impl<'de> Visitor<'de> for QuotaObject {
            type Value = SetProjectQuotaRequest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a quota object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                // The remote derive supplies the existing per-field validation.
                SetProjectQuotaRequest::deserialize(MapAccessDeserializer::new(map))
            }
        }

        deserializer.deserialize_map(QuotaObject)
    }
}
