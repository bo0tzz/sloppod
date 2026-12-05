-- Links are looked up by what they link to, e.g. the work item a session is for, read with every session sent.
create index on work_links (kind, target);
