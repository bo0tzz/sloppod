-- GitHub's webhooks (#204): a GitHub App's webhook secret, sealed like its private key, and the deliveries already
-- taken, so one sent again is refused.
alter table credentials add column webhook_secret bytea;

create table github_deliveries (
    id text primary key,
    received_at timestamptz not null default now()
);
create index github_deliveries_received_at on github_deliveries (received_at);
