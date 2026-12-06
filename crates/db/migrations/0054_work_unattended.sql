-- Whether the owner has marked the item ready to run unattended (#542): its description says what done looks like, and
-- nothing in it waits on them. Changing the description clears it.
alter table work_items add column unattended boolean not null default false;
