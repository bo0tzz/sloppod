-- When a live read last found a shown file gone from its running pod, so its copy was served (ADR 34); cleared by the
-- next read that finds it. The UI says "as of" for such a file though its session runs.
alter table shown_files add column gone_at timestamptz;
