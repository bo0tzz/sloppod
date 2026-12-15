-- Whether a replica can take a session handed to it (ADR 38, "Deploys"): it has bound the listener supervisors link to,
-- and isn't writing its row again after it was forgotten. A draining replica hands sessions only to replicas that do.
-- True by default, so a replica of a release that doesn't set it is a target as before; this one's write false as they
-- register and true once they can.
alter table runtime_replicas add column accepts_links boolean not null default true;
