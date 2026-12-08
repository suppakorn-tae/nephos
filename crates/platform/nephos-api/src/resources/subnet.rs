//! The real [`KindSpecStore`] of kind `subnet`: the `subnets` row (issue #188).
//!
//! A create body may carry a chosen /24 (`cidr`, from the address map,
//! NET-10), a chosen VNI (`vni`, NET-06) and the SNAT switch (`snat`,
//! NET-07); without a `cidr` the API allocates the next free /24 of the
//! configured VPC range (NET-02) and the VNI defaults to the /24's third
//! octet. The subnet's VPC is the resource's parent (the route's
//! `parent_id`); `subnets.vpc_id` stores it. The VNet id is derived from the
//! resource id (NET-08). The allocation and the row write happen inside the
//! API's transaction (option A); the provider realizes the VNet and the SDN
//! subnet in Proxmox. Only `snat` can change after the create.

use async_trait::async_trait;
use ipnet::Ipv4Net;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid, merged, object};

/// The fields a client may send; anything else is refused instead of ignored.
const FIELDS: &[&str] = &["cidr", "vni", "snat"];
/// Fields that cannot change after the subnet exists (NET-02, NET-06).
const IMMUTABLE: &[&str] = &["cidr", "vni"];

/// Validates and stores the spec of `subnet` resources.
#[derive(Clone)]
pub struct SubnetSpecStore {
    pool: PgPool,
}

impl SubnetSpecStore {
    /// A store over `pool` (/24s, VNIs and VNet ids are allocated through it).
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// The spec of a subnet, as parsed from the create body or the patch merged
/// over the stored spec.
struct SubnetInput {
    /// A chosen /24 of the VPC range; `None` allocates the next free one.
    cidr: Option<Ipv4Net>,
    /// A chosen VNI; `None` derives the /24's third octet.
    vni: Option<i32>,
    /// Internet access (SNAT) on (NET-07); `true` by default.
    snat: bool,
}

/// Refuses unknown keys, so a typo is not silently dropped.
fn check_keys(map: &Map<String, Value>) -> Result<(), SpecError> {
    match map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        Some(key) => Err(invalid(
            format!("unknown spec field `{key}`"),
            "check the field name",
        )),
        None => Ok(()),
    }
}

/// Builds the typed spec from a complete body (defaults applied).
fn parse(map: &Map<String, Value>) -> Result<SubnetInput, SpecError> {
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
async fn configured_range<'e, E>(executor: E) -> Result<Ipv4Net, SpecError>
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

fn map_ipam_error(e: nephos_ipam::Error) -> SpecError {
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

#[async_trait]
impl KindSpecStore for SubnetSpecStore {
    fn kind(&self) -> &str {
        "subnet"
    }

    async fn validate(
        &self,
        pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        let patch = object(new)?;
        check_keys(patch)?;
        match old {
            None => {
                let input = parse(patch)?;
                let range = configured_range(pool).await?;
                if let Some(cidr) = &input.cidr {
                    Self::check_cidr(pool, range, cidr).await?;
                }
                if input.vni.is_some() {
                    Self::check_vni(pool, input.vni).await?;
                }
                Ok(())
            }
            Some(old) => {
                // The stored values were checked at create; only `snat`
                // changes here.
                let old_map = object(old)?.clone();
                for key in IMMUTABLE {
                    if patch
                        .get(*key)
                        .is_some_and(|v| Some(v) != old_map.get(*key))
                    {
                        return Err(invalid(
                            format!("`{key}` cannot be changed after the subnet is created"),
                            "only `snat` can be changed; create a new subnet instead",
                        ));
                    }
                }
                let merged_map = merged(&old_map, patch);
                parse(&merged_map)?;
                Ok(())
            }
        }
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let patch = object(spec)?;
        check_keys(patch)?;
        let input = parse(patch)?;
        // The VPC is the parent resource (ARC-08); `subnets.vpc_id` must
        // match it. The route checked the parent is live and in this
        // project; the kind is checked here.
        let (is_vpc, has_row): (bool, bool) = sqlx::query_as(
            "select exists (select 1 from resources r \
                      where r.id = (select parent_id from resources where id = $1) \
                        and r.kind = 'vpc'), \
                    exists (select 1 from vpcs v \
                      where v.id = (select parent_id from resources where id = $1))",
        )
        .bind(resource_id)
        .fetch_one(&mut *conn)
        .await?;
        if !is_vpc {
            return Err(invalid(
                "the parent must be a VPC",
                "send a VPC's id as parent_id",
            ));
        }
        if !has_row {
            return Err(invalid(
                "the VPC is still being created",
                "try again shortly",
            ));
        }
        // Re-check the world inside the transaction (validate ran before it);
        // each statement gets its own reborrow of the connection.
        let range = configured_range(&mut *conn).await?;
        if let Some(cidr) = &input.cidr {
            Self::check_cidr(&mut *conn, range, cidr).await?;
        }
        if input.vni.is_some() {
            Self::check_vni(&mut *conn, input.vni).await?;
        }
        let vpc_id: Uuid = sqlx::query_scalar("select parent_id from resources where id = $1")
            .bind(resource_id)
            .fetch_one(&mut *conn)
            .await?;
        nephos_ipam::allocate_subnet_in(
            &mut *conn,
            resource_id,
            vpc_id,
            range,
            input.cidr,
            input.vni,
            input.snat,
        )
        .await
        .map_err(map_ipam_error)?;
        Ok(())
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let patch = object(spec)?;
        check_keys(patch)?;
        // The stored spec is committed (this transaction has not written the
        // row yet); read it on the pool, like the update of a VM.
        let Some(stored) = self.read_row_spec(&self.pool, resource_id).await? else {
            return Err(invalid(
                "the subnet has no spec row yet",
                "try again shortly",
            ));
        };
        let input = parse(&merged(&stored, patch))?;
        // `cidr` and `vni` are immutable (validate refused a change); the
        // only column a spec edit touches is the SNAT switch (NET-07).
        sqlx::query(
            "update subnets set internet_access = $2 \
             where id = $1 and internet_access is distinct from $2",
        )
        .bind(resource_id)
        .bind(input.snat)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        Ok(self
            .read_row_spec(pool, resource_id)
            .await?
            .map(Value::Object))
    }
}

impl SubnetSpecStore {
    /// The stored spec as JSON: the allocated /24, VNI and SNAT switch.
    /// `None` when the subnet has no subtype row yet.
    async fn read_row_spec(
        &self,
        pool: &PgPool,
        resource_id: Uuid,
    ) -> Result<Option<Map<String, Value>>, SpecError> {
        let row: Option<(String, i32, bool)> =
            sqlx::query_as("select cidr::text, vni, internet_access from subnets where id = $1")
                .bind(resource_id)
                .fetch_optional(pool)
                .await?;
        Ok(row.map(|(cidr, vni, snat)| {
            let mut map = Map::new();
            map.insert("cidr".to_owned(), Value::from(cidr));
            map.insert("vni".to_owned(), Value::from(vni));
            map.insert("snat".to_owned(), Value::from(snat));
            map
        }))
    }

    /// A chosen /24: a whole-octet /24 of `range`, past the reserved first
    /// four, and not allocated yet.
    async fn check_cidr<'e, E>(executor: E, range: Ipv4Net, cidr: &Ipv4Net) -> Result<(), SpecError>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        if cidr.prefix_len() != 24 || cidr.network() != cidr.addr() {
            return Err(invalid(
                format!("`{cidr}` is not a /24 network"),
                "use a whole-octet /24 such as 172.16.4.0/24",
            ));
        }
        if cidr.addr().octets()[2] < nephos_ipam::RESERVED_SUBNETS {
            return Err(invalid(
                "that /24 is reserved and never allocated",
                "pick a /24 at or beyond the fifth one",
            ));
        }
        if !nephos_ipam::in_range(&range, cidr) {
            return Err(invalid(
                format!("`{cidr}` is outside the VPC range {range}"),
                "pick a /24 from the address map",
            ));
        }
        let taken: bool =
            sqlx::query_scalar("select exists (select 1 from subnets s where s.cidr = $1::cidr)")
                .bind(ipnet::IpNet::V4(*cidr))
                .fetch_one(executor)
                .await?;
        if taken {
            return Err(invalid(
                format!("`{cidr}` is already allocated"),
                "pick another free /24 from the address map",
            ));
        }
        Ok(())
    }

    /// A chosen VNI: inside the 24-bit VXLAN range and free (a subnet or a
    /// VPC's VRF never holds it). `None` needs no check: the allocator
    /// derives the /24's third octet and skips taken ones.
    async fn check_vni<'e, E>(executor: E, vni: Option<i32>) -> Result<(), SpecError>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let Some(vni) = vni else {
            return Ok(());
        };
        if !(1..=nephos_ipam::VNI_MAX).contains(&vni) {
            return Err(invalid(
                format!("VNI {vni} is outside 1..={}", nephos_ipam::VNI_MAX),
                "pick a VNI between 1 and 16777215",
            ));
        }
        let taken: bool = sqlx::query_scalar(
            "select exists (select 1 from subnets s where s.vni = $1) \
                   or exists (select 1 from vpcs v where v.vrf_vni = $1)",
        )
        .bind(vni)
        .fetch_one(executor)
        .await?;
        if taken {
            return Err(invalid(
                format!("VNI {vni} is already in use"),
                "pick another VNI",
            ));
        }
        Ok(())
    }
}
