-- `branch` becomes a built-in capability (ADR 2, 2026-12-09). An owner's own capability already named `branch` keeps
-- working under a name of its own, `branch-<first 8 of its id>`: its sessions' grants of it and the standing approvals
-- of requests for it move with it, so none of them comes to mean the built-in.
update session_grants g set capability = 'branch-' || left(d.id::text, 8)
from sessions s, capability_definitions d
where g.capability = 'branch' and s.id = g.session_id and d.owner = s.owner and d.name = 'branch';

update standing_approvals a set target = 'branch-' || left(d.id::text, 8)
from capability_definitions d
where a.kind = 'sloppod.grant.request' and a.target = 'branch' and d.owner = a.owner and d.name = 'branch';

-- A standing approval of requests for `branch` left over without such a definition would approve the built-in, which
-- only a human approves, request by request.
delete from standing_approvals where kind = 'sloppod.grant.request' and target = 'branch';

update capability_definitions set name = 'branch-' || left(id::text, 8) where name = 'branch';

-- Grants of `branch` that are no definition's can't be told apart from the built-in's; there are none before it.
delete from session_grants where capability = 'branch';

-- One grant per branch of a repository a session holds, however its approvals race.
create unique index session_grants_one_branch on session_grants
    (session_id, lower(params->>'repo'), (params->>'branch'))
    where capability = 'branch';
