-- `host` becomes a built-in capability (ADR 11, 2026-12-10). An owner's own capability already named `host` keeps
-- working under a name of its own that's free for them: `host-` and the shortest start of its id's hex digits (8
-- to 27) that's free, or else `host-<first 8>-<n>` for the first n that is. Its sessions' grants of it, the grant
-- requests for it, the standing approvals of those and autopilot's starting grants move with it, so none of them
-- comes to mean the built-in.
do $$
declare
    d record;
    hex text;
    renamed text;
    n int;
begin
    for d in select id, owner from capability_definitions where name = 'host' loop
        hex := replace(d.id::text, '-', '');
        n := 8;
        renamed := 'host-' || left(hex, n);
        -- A definition's name is at most 32 characters, so up to 27 of its id's; past those, the first 8 and a count.
        while n < 27 and (exists (select 1 from capability_definitions where owner = d.owner and name = renamed)
                or exists (select 1 from standing_approvals where owner = d.owner and target = renamed)) loop
            n := n + 1;
            renamed := 'host-' || left(hex, n);
        end loop;
        n := 1;
        while (exists (select 1 from capability_definitions where owner = d.owner and name = renamed)
                or exists (select 1 from standing_approvals where owner = d.owner and target = renamed)) loop
            renamed := 'host-' || left(hex, 8) || '-' || n;
            n := n + 1;
        end loop;
        update session_grants set capability = renamed
            where capability = 'host' and params->>'definition' = d.id::text;
        update proposals set payload = jsonb_set(payload, '{capability}', to_jsonb(renamed))
            where kind = 'sloppod.grant.request' and payload->>'capability' = 'host'
              and payload->'params'->>'definition' = d.id::text;
        update standing_approvals set target = renamed
            where kind = 'sloppod.grant.request' and target = 'host' and owner = d.owner;
        -- The starting grants autopilot gives the sessions of this owner's graphs name it too.
        update autopilot_settings s set grants = (
            select jsonb_agg(
                case when e->>'capability' = 'host' then jsonb_set(e, '{capability}', to_jsonb(renamed)) else e end
                order by i)
            from jsonb_array_elements(s.grants) with ordinality as t(e, i))
        from work_graphs w
        where w.id = s.graph_id and w.owner = d.owner and s.grants @> '[{"capability": "host"}]';
        update capability_definitions set name = renamed where id = d.id;
    end loop;
end $$;


-- Grants of `host` that are no definition's can't be told apart from the built-in's; there are none before it.
delete from session_grants where capability = 'host';

-- One grant per host a session reaches, however its approvals race.
create unique index if not exists session_grants_one_host on session_grants (session_id, (params->>'host'))
    where capability = 'host';

-- The hosts an owner lets all their sessions reach directly (#95), on top of the deployment's package hosts.
create table owner_hosts (
    owner text not null,
    host text not null,
    -- The grant request it was approved from, if it was.
    proposal_id uuid,
    added_at timestamptz not null default now(),
    primary key (owner, host)
);
