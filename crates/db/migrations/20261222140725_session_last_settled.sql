-- When the session last settled (#509), kept when waking clears `settled_at`: the dashboard drops a failed proposal
-- whose session settled after it, even once it has woken again since.
alter table sessions add column last_settled_at timestamptz;
update sessions set last_settled_at = settled_at where settled_at is not null;
