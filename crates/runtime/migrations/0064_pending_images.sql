-- The images sent with a session's first message, as ACP image blocks, kept with `pending_prompt` until a turn has
-- started with it.
alter table sessions add column pending_images jsonb;
