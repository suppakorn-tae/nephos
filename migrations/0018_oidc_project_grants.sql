-- Record OIDC project grants separately from manual membership (ACC-03, #572).
create table oidc_project_grants (
  identity_id uuid not null references user_identities(id) on delete cascade,
  project_id uuid not null references projects(id) on delete cascade,
  role project_role not null,
  primary key (identity_id, project_id)
);
create index on oidc_project_grants (project_id);

create view project_effective_members as
select distinct on (project_id, user_id) project_id, user_id, role
from (
  select project_id, user_id, role from project_members
  union all
  select g.project_id, i.user_id, g.role
  from oidc_project_grants g join user_identities i on i.id = g.identity_id
) as grants
order by project_id, user_id, role;

create function reset_oidc_project_grants() returns trigger language plpgsql as $$
declare removed bigint;
begin
  delete from oidc_project_grants g using user_identities i
  where g.identity_id = i.id and i.provider_id = new.id;
  get diagnostics removed = row_count;
  if removed > 0 then
    insert into audit_log (actor_kind, actor_name, action, target_kind, target_id, outcome, detail)
    values ('system', 'oidc', 'oidc.group_grants.reset', 'identity_provider', new.id, 'ok',
            jsonb_build_object('removed_grants', removed));
  end if;
  return new;
end;
$$;

create trigger reset_oidc_project_grants after update on identity_providers
for each row when ((old.enabled and not new.enabled)
  or old.groups_claim is distinct from new.groups_claim
  or old.issuer_url is distinct from new.issuer_url
  or old.client_id is distinct from new.client_id)
execute function reset_oidc_project_grants();
