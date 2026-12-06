-- Whether the session was last woken by news it has to act on (#539), rather than by the user or for its own work:
-- such a session parks again once it has dealt with it and gone quiet.
alter table sessions add column woken_for_news boolean not null default false;
