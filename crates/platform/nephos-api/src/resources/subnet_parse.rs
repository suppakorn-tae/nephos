//! Parsing and error mapping of the `subnet` spec store (issue #188): the
//! typed create/patch input, the VPC range setting and the IPAM error hints.

use ipnet::Ipv4Net;
use serde_json::{Map, Value};

use super::spec::{SpecError, invalid};

/// The fields a client may send; anything else is refused instead of ignored.
const FIELDS: &[&str] = &["cidr", "vni", "snat"];

/// The spec of a subnet, as parsed from the create body or the patch merged
/// over the stored spec.
pub(super) struct SubnetInput {
    /// A chosen /24 of the VPC range; `None` allocates the next free one.
    pub(super) cidr: Option<Ipv4Net>,
    /// A chosen VNI; `None` derives the /24's third octet.
    pub(super) vni: Option<i32>,
    /// Internet access (SNAT) on (NET-07); `true` by default.
    pub(super) snat: bool,
}

/// Refuses unknown keys, so a typo is not silently dropped.
pub(super) fn check_keys(map: &Map<String, Value>) -> Result<(), SpecError> {
    match map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        Some(key) => Err(invalid(
            format!("unknown spec field `{key}`"),
            "check the field name",
        )),
        None => Ok(()),
    }
}

/// Builds the typed spec from a complete body (defaults applied).
pub(super) fn parse(map: &Map<String, Value>) -> Result<SubnetInput, SpecError> {
    let cidr = match map.get("cidr") {
        None => None,
        Some(Value::String(s)) => Some(s.parse::<Ipv4Net>().map_err(|_| {
            invalid(
                format!("`{s}` is not a valid CIDR"),
                "use a /24 such as 172.16.4.0/24",
            )
        })?),
        Some(_) => {
            return Err(invalid(
                "`cidr` must be a string",
                "use a /24 such as 172.16.4.0/24",
            ));
        }
    };
    let vni = match map.get("vni") {
        None => None,
        Some(Value::Number(n)) => Some(n.as_i64().and_then(|v| i32::try_from(v).ok()).ok_or_else(
            || {
                invalid(
                    "`vni` is out of range",
                    "use a whole VNI between 1 and 16777215",
                )
            },
        )?),
        Some(_) => {
            return Err(invalid(
                "`vni` must be a number",
                "use a VNI between 1 and 16777215",
            ));
        }
    };
    let snat = match map.get("snat") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(invalid(
                "`snat` must be true or false",
                "true gives the subnet internet access",
            ));
        }
    };
    Ok(SubnetInput { cidr, vni, snat })
}

/// The VPC range from the `network.vpc_range` setting (default
/// `172.16.0.0/16`), checked as a /16 network (NET-02).
pub(super) async fn configured_range<'e, E>(executor: E) -> Result<Ipv4Net, SpecError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let value: Option<String> =
        sqlx::query_scalar("select value #>> '{}' from settings where key = 'network.vpc_range'")
            .fetch_optional(executor)
            .await?;
    let range: Ipv4Net = value
        .as_deref()
        .unwrap_or(nephos_ipam::DEFAULT_VPC_RANGE.to_string().as_str())
        .parse()
        .map_err(|_| {
            invalid(
                "the configured VPC range is not a valid CIDR",
                "ask an admin to fix the network.vpc_range setting",
            )
        })?;
    if range.prefix_len() != 16 || range.network() != range.addr() {
        return Err(invalid(
            "the configured VPC range is not a /16 network",
            "ask an admin to fix the network.vpc_range setting",
        ));
    }
    Ok(range)
}

pub(super) fn map_ipam_error(e: nephos_ipam::Error) -> SpecError {
    match e {
        nephos_ipam::Error::SubnetTaken(cidr) => invalid(
            format!("`{cidr}` is already allocated"),
            "pick another free /24 from the address map",
        ),
        nephos_ipam::Error::SubnetReserved(octet) => invalid(
            format!("the /24 at octet {octet} is reserved and never allocated"),
            "pick a /24 at or beyond the fifth one",
        ),
        nephos_ipam::Error::SubnetOutsideRange(cidr, range) => invalid(
            format!("`{cidr}` is outside the VPC range {range}"),
            "pick a /24 from the address map",
        ),
        nephos_ipam::Error::InvalidSubnet(cidr) => invalid(
            format!("`{cidr}` is not a /24 network"),
            "use a whole-octet /24 such as 172.16.4.0/24",
        ),
        nephos_ipam::Error::InvalidRange(range) => invalid(
            format!("the configured VPC range `{range}` is not a /16 network"),
            "ask an admin to fix the network.vpc_range setting",
        ),
        nephos_ipam::Error::VniTaken(vni) => {
            invalid(format!("VNI {vni} is already in use"), "pick another VNI")
        }
        nephos_ipam::Error::VnetIdTaken(vnet) => {
            invalid(format!("the VNet {vnet} is already in use"), "try again")
        }
        nephos_ipam::Error::Exhausted(what) => invalid(
            format!("no free {what} left"),
            "free an unused subnet or ask an admin",
        ),
        nephos_ipam::Error::Sql(e) => SpecError::Database(e),
        other => invalid(other.to_string(), "try again"),
    }
}
