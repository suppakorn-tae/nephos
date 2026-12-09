-- The panel CA that signs agent client certificates (AD-03). One row.
create table agent_ca (
  id smallint not null default 1,
  cert_pem text not null,
  key_secret_id uuid not null,
  created_at timestamptz not null default now(),
  primary key (id),
  check (id = 1)
);
alter table agent_ca add foreign key (key_secret_id) references secrets(id) on delete restrict;
