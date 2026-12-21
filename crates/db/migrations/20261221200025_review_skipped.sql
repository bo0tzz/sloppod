-- A proposal waiting for the user at a version no review covers (ADR 24): sent on after the last round, or after a
-- round that got no verdict. A round starting clears it.
alter table proposals add column review_skipped boolean not null default false;
