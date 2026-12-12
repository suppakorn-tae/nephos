-- Preserve the selector supplied when linking an existing Tailscale device.
alter table tailscale_nodes add column adopt_device_id text,
  add column adopt_hostname text;
