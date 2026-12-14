-- The `kube` capability's RBAC bindings (ADR 11, 2026-12-10), each recorded with its grant before the runtime asks the
-- API server to make it, and cleared only once the API server says it isn't there. The authorizer refuses all of a
-- session's API requests while one is recorded for a grant that's no longer live as it was approved.
create table kube_bindings (
    session_id uuid not null references sessions on delete cascade,
    grant_id uuid not null,
    -- `RoleBinding` or `ClusterRoleBinding`.
    kind text not null,
    -- The RoleBinding's namespace; empty for a ClusterRoleBinding.
    namespace text not null default '',
    name text not null,
    -- A hash of the grant's params it was made for: a grant narrowed or approved again under other rules is another.
    params_hash text not null,
    created_at timestamptz not null default now(),
    primary key (kind, namespace, name)
);
create index kube_bindings_by_session on kube_bindings (session_id);

-- A session whose `kube` access is being taken away: its kube listener deleted, its bindings that no longer hold
-- deleted, and its listener written again for the grants left. The authorizer refuses all of its API requests until
-- the row is cleared, which any replica resumes after a restart.
create table kube_teardowns (
    session_id uuid primary key references sessions on delete cascade,
    started_at timestamptz not null default now()
);

-- Which kube listener a session has: advanced each time its access is cut, so the listener written for the grants
-- left has a name it never had, and a stream opened before can't go on through it.
create table kube_listeners (
    session_id uuid primary key references sessions on delete cascade,
    epoch bigint not null default 0
);
