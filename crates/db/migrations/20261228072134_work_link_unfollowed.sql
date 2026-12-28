-- Why a link to an issue or pull request isn't followed, while it isn't: on a Forgejo, no bot's token of the owner's
-- reaches its repository (ADR 40), and a person's is never used outside a session (ADR 29).
alter table work_links add column unfollowed text;
