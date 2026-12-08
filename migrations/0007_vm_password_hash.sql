-- Compute: the salted SHA-512 crypt hash of the login password chosen at
-- creation (KEY-04). Only the hash is kept so the cloud-init step can be
-- retried (ARC-03); the password itself is never stored or logged.
alter table virtual_machines
  add column password_hash text
  check (password_hash like '$6$%');
