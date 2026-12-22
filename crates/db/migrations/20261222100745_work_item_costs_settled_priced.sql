-- What a done item cost when its sessions were last all settled, written only by releases that price endpoint models
-- from their tokens and require token coverage of every endpoint a session's cost counter names. `settled_usd` is
-- shared by releases that priced endpoint models in different ways (LiteLLM's per-key spend, then tokens without that
-- check), and a rollout or rollback runs two of them at once, each overwriting the other's figure there.
alter table work_item_costs add column settled_priced_usd double precision;
