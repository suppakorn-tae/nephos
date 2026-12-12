-- Keep the enrollment attempt marker available until node removal.
alter table tailscale_nodes add column key_attempt_marker text;
