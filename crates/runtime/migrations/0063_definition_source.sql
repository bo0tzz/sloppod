-- A definition added from a definition source (ADR 2, 2026-12-05, #405) records the object it came from,
-- {reference, kind, object}, and is served at that object's current URL rather than its own mcp_url.
alter table capability_definitions add column source jsonb;
