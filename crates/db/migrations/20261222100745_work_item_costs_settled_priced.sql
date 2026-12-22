-- What a done item cost when its sessions were last all settled, with their endpoint models priced from their tokens
-- (#958). It replaces `settled_usd`, which the release before keeps writing with what LiteLLM recorded per key, so the
-- two releases don't overwrite each other's figure during a rollout or a rollback.
alter table work_item_costs add column settled_priced_usd double precision;
