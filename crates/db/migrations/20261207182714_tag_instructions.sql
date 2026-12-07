-- A tag may carry instructions, added to those of every work session it's on (ADR 31).
alter table tags add column instructions text;
