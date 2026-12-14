-- What carrying out an approved proposal waits on, while it does: {"note": ..., "until": ...}.
alter table proposals add column progress jsonb;
