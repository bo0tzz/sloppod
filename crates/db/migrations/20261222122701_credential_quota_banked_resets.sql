-- The resets of its limits a credential holds to use when it chooses (a ChatGPT login's reset credits), as last read:
-- `{count, resets: [...], observed_at}`, null until one is read.
alter table credential_quotas add column banked_resets jsonb;
