-- Track how long an image import has been waiting without a failure (#1006).
-- `wait_since` is when the current streak of in-progress waits began, and
-- `wait_warned_at` when the engine last logged it as long. Both are null while
-- a job is not waiting; a failed attempt clears them. Additive and nullable:
-- safe to re-run (`if not exists`), and nothing else reads them.
alter table jobs add column if not exists wait_since timestamptz;
alter table jobs add column if not exists wait_warned_at timestamptz;
