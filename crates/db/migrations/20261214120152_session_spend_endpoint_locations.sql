-- Where the endpoints a session's model ran on were, by the cost counter's series stamped with an endpoint model, which
-- `dollars` leaves out: what it spent there is what the endpoint recorded for its own keys (`endpoint_spend`). Null
-- for a row read before, which counted those series at Anthropic's rates: the runtime reads it again from the start.
alter table session_spend add column endpoint_locations text[];
