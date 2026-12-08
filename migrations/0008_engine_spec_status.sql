-- Persist the typed spec and status on the `resources` supertype so the engine
-- can rehydrate a resource's typed state on resume and commit the typed status
-- after every provider step (ARC-03). The provider reads `spec` and writes
-- `status` through its own context; the engine durably checkpoints both.
alter table resources
    add column spec jsonb not null default '{}'::jsonb,
    add column status jsonb not null default '{}'::jsonb;
