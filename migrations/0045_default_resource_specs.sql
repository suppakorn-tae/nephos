-- Backfill the typed spec of VPC and subnet resources stored with the empty
-- default `'{}'::jsonb` (#978). Project creation used to insert the default
-- VPC and subnet without a spec, so every reconcile failed with "stored spec
-- is not valid JSON". Only rows still at `'{}'` change; a set spec is never
-- touched, so the migration is safe to re-run. Rows that cannot be filled
-- (a subnet without a parent VPC) stay as they are and keep failing closed.

-- `VpcSpec`: the name; no range, so the configured default range applies.
update resources
   set spec = jsonb_build_object('name', name)
 where kind = 'vpc'
   and spec = '{}'::jsonb;

-- Subnet `Spec`: the parent VPC, and what the `subnets` row already holds
-- (the chosen /24, VNI and internet access) when the subnet was allocated.
-- A subnet that was never allocated has no row: it keeps asking for the next
-- free /24 with internet access on (SNAT), the default of a user-created subnet.
update resources r
   set spec = jsonb_build_object(
                'vpc_id', r.parent_id,
                'snat', coalesce((select s.internet_access from subnets s where s.id = r.id), true))
              || coalesce((select jsonb_build_object('cidr', s.cidr::text, 'vni', s.vni)
                             from subnets s where s.id = r.id), '{}'::jsonb)
 where r.kind = 'subnet'
   and r.spec = '{}'::jsonb
   and r.parent_id is not null;
