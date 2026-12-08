//! Block, VNI and VNet allocation for subnets.

use crate::*;

impl SubnetProvider {
    /// The `(vnet_id, cidr)` to delete, resolved from persisted status and, when
    /// a status write was lost, from the `subnets` row (the source of truth).
    pub(crate) async fn delete_targets(
        &self,
        ctx: &Ctx,
        r: &Resource<Spec, Status>,
    ) -> std::result::Result<Option<(String, String)>, sqlx::Error> {
        if let (Some(vnet_id), Some(cidr)) = (r.status.vnet_id.clone(), r.status.cidr.clone()) {
            return Ok(Some((vnet_id, cidr)));
        }
        sqlx::query_as("select vnet_id, cidr::text from subnets where id = $1")
            .bind(r.id.as_uuid())
            .fetch_optional(&ctx.pool)
            .await
    }

    /// The SDN zone of the parent VPC (its `sdn_zone` column).
    pub(crate) async fn zone_of(
        ctx: &Ctx,
        vpc_id: ResourceId,
    ) -> std::result::Result<String, String> {
        let zone: Option<String> = sqlx::query_scalar("select sdn_zone from vpcs where id = $1")
            .bind(vpc_id.as_uuid())
            .fetch_optional(&ctx.pool)
            .await
            .map_err(|e| format!("reading vpc {vpc_id}: {e}"))?;
        zone.ok_or_else(|| format!("vpc {vpc_id} has no SDN zone"))
    }

    /// Allocate the /24 (chosen or next free), VNI and VNet id, then record
    /// them in the status.
    ///
    /// A retry after a lost status write adopts the row IPAM already holds
    /// for this subnet: what is stored is always what the database says.
    pub(crate) async fn allocate(
        &self,
        ctx: &Ctx,
        r: &mut Resource<Spec, Status>,
        now: OffsetDateTime,
    ) -> Outcome {
        let fail = |msg: String, hint: Option<&str>| {
            Outcome::Failed(UserError::new(msg, hint.map(ToOwned::to_owned)))
        };
        let db_err = |e: sqlx::Error| fail(format!("allocation failed: {e}"), None);

        let held: Option<(String, i32, String)> =
            match sqlx::query_as("select cidr::text, vni, vnet_id from subnets where id = $1")
                .bind(r.id.as_uuid())
                .fetch_optional(&ctx.pool)
                .await
            {
                Ok(h) => h,
                Err(e) => return db_err(e),
            };

        let (cidr, vni, vnet_id) = match held {
            Some((cidr, vni, vnet_id)) => (cidr, vni, vnet_id),
            None => match self.allocate_new(ctx, r).await {
                Ok(t) => t,
                Err(outcome) => return outcome,
            },
        };

        r.status.cidr = Some(cidr);
        r.status.vni = Some(vni);
        r.status.vnet_id = Some(vnet_id);
        r.set_condition(Condition::new(
            ConditionType::Placed,
            ConditionStatus::True,
            r.generation,
            now,
        ));
        Outcome::Progress(Step {
            seq: 0,
            name: "allocate",
            outcome: StepOutcome::Ok,
        })
    }

    /// Insert a new IPAM row. Returns the stored `(cidr, vni, vnet_id)`, or
    /// the failure to report.
    pub(crate) async fn allocate_new(
        &self,
        ctx: &Ctx,
        r: &Resource<Spec, Status>,
    ) -> std::result::Result<(String, i32, String), Outcome> {
        let fail = |msg: String, hint: Option<&str>| {
            Outcome::Failed(UserError::new(msg, hint.map(ToOwned::to_owned)))
        };
        let db_err = |e: sqlx::Error| fail(format!("allocation failed: {e}"), None);

        let chosen: Option<Ipv4Net> = match &r.spec.cidr {
            Some(want) => {
                let net: Ipv4Net = want
                    .parse()
                    .map_err(|_| fail(format!("`{want}` is not a valid CIDR"), None))?;
                if net.prefix_len() != 24 || net.network() != net.addr() {
                    return Err(fail(
                        format!("`{want}` is not a /24 network"),
                        Some("pick a whole-octet /24 inside the VPC range"),
                    ));
                }
                if !nephos_ipam::in_range(&ctx.range, &net) {
                    return Err(fail(
                        format!("`{want}` is outside the VPC range {}", ctx.range),
                        Some("pick a /24 from the address map"),
                    ));
                }
                Some(net)
            }
            None => None,
        };

        // A VNI must not collide with a VPC's VRF VNI (separate constraint).
        let vni_ok = |vni: i32| async move {
            sqlx::query_scalar::<_, bool>(
                "select not exists (select 1 from vpcs where vrf_vni = $1)",
            )
            .bind(vni)
            .fetch_one(&ctx.pool)
            .await
        };

        for _ in 0..8 {
            let cidr = match chosen {
                Some(n) => n,
                None => match self.next_free(ctx, r.spec.vni.is_none()).await {
                    Ok(Some(n)) => n,
                    Ok(None) => {
                        return Err(fail(
                            "no free /24 left in the VPC range".to_owned(),
                            Some("free an unused subnet or enlarge the VPC range"),
                        ));
                    }
                    Err(e) => return Err(db_err(e)),
                },
            };
            let vni = r.spec.vni.unwrap_or_else(|| third_octet(&cidr) as i32);
            if !vni_ok(vni).await.map_err(db_err)? {
                return Err(fail(
                    format!("VNI {vni} is used by a VPC"),
                    Some("pick another VNI"),
                ));
            }
            let taken: Vec<String> = sqlx::query_scalar("select vnet_id from subnets")
                .fetch_all(&ctx.pool)
                .await
                .map_err(db_err)?;
            let Some(vnet_id) = pick_vnet_id(r.id, &taken) else {
                return Err(fail("no free VNet id".to_owned(), None));
            };
            let new = nephos_ipam::NewSubnet {
                id: r.id.as_uuid(),
                vpc_id: r.spec.vpc_id.as_uuid(),
                vni,
                vnet_id: &vnet_id,
            };
            match nephos_ipam::allocate_subnet_at(&ctx.pool, ctx.range, &new, cidr).await {
                Ok(got) => {
                    // Read back what the row holds (a concurrent retry of
                    // this same subnet may have inserted it first).
                    let row: (String, i32, String) = sqlx::query_as(
                        "select cidr::text, vni, vnet_id from subnets where id = $1",
                    )
                    .bind(r.id.as_uuid())
                    .fetch_one(&ctx.pool)
                    .await
                    .map_err(db_err)?;
                    debug_assert_eq!(row.0, got.to_string());
                    return Ok(row);
                }
                // The user's choice is gone: tell them.
                Err(nephos_ipam::Error::SubnetTaken(_)) if chosen.is_some() => {
                    return Err(fail(
                        format!("`{cidr}` is already allocated"),
                        Some("pick another free /24 from the address map"),
                    ));
                }
                // "Next free" lost a race (or a VNet id did): pick again.
                Err(nephos_ipam::Error::SubnetTaken(_) | nephos_ipam::Error::VnetIdTaken(_)) => {}
                // A derived VNI lost a race with someone's chosen one: the
                // next pick skips that /24.
                Err(nephos_ipam::Error::VniTaken(_))
                    if chosen.is_none() && r.spec.vni.is_none() => {}
                Err(nephos_ipam::Error::VniTaken(vni)) => {
                    return Err(fail(
                        format!("VNI {vni} is already in use"),
                        Some("pick another VNI"),
                    ));
                }
                Err(e) => return Err(fail(format!("allocation failed: {e}"), None)),
            }
        }
        Err(fail("allocation kept racing; try again".to_owned(), None))
    }

    /// The lowest free /24 in `ctx.range` at or above the reserved octets.
    /// `Ok(None)` when exhausted; database errors are reported, never read
    /// as "full".
    ///
    /// With `derived_vni` the VNI will be the /24's third octet, so a /24 whose
    /// octet is already another subnet's (chosen) VNI, or a VPC's VRF VNI, is
    /// skipped and the next /24 is used.
    pub(crate) async fn next_free(
        &self,
        ctx: &Ctx,
        derived_vni: bool,
    ) -> std::result::Result<Option<Ipv4Net>, sqlx::Error> {
        let base = ctx.range.addr();
        let [a, b, _, _] = base.octets();
        let used: Vec<String> = sqlx::query_scalar("select cidr::text from subnets")
            .fetch_all(&ctx.pool)
            .await?;
        let used_vnis: Vec<i32> = if derived_vni {
            sqlx::query_scalar(
                "select vni from subnets union select vrf_vni from vpcs where vrf_vni is not null",
            )
            .fetch_all(&ctx.pool)
            .await?
        } else {
            Vec::new()
        };
        let mut used_octets = std::collections::BTreeSet::new();
        for cidr in &used {
            if let Ok(n) = cidr.parse::<Ipv4Net>()
                && n.prefix_len() == 24
            {
                used_octets.insert(n.addr().octets()[2]);
            }
        }
        for octet in RESERVED_OCTETS..=255u8 {
            if used_octets.contains(&octet) || used_vnis.contains(&i32::from(octet)) {
                continue;
            }
            let net = Ipv4Net::new_assert(Ipv4Addr::new(a, b, octet, 0), 24);
            if nephos_ipam::in_range(&ctx.range, &net) {
                return Ok(Some(net));
            }
        }
        Ok(None)
    }
}

/// Write `subnets.internet_access` (only when it differs, so repeating it
/// changes nothing).
pub(crate) async fn sync_internet_access(
    ctx: &Ctx,
    id: ResourceId,
    snat: bool,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "update subnets set internet_access = $1 \
          where id = $2 and internet_access is distinct from $1",
    )
    .bind(snat)
    .bind(id.as_uuid())
    .execute(&ctx.pool)
    .await?;
    Ok(())
}
