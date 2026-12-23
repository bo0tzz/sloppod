use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_contracts::{Grant, SessionContext, SessionRole};
use sloppod_protocol::api::{
    self, Phase, Proposal, ProposalStatus, ReviewPolicy, Session, SessionKind,
};
use sloppod_protocol::link::Checkout;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{AssertSqlSafe, FromRow, Row};
use uuid::Uuid;

/// The migrations, run at startup. A database that has a migration this binary doesn't know, as a newer release leaves
/// it after a rollback, is accepted rather than refused: migrations stay additive for a release (expand, then contract
/// in a later one), so the previous release still runs on the newer schema (`docs/deploy.md`, "Rolling back").
/// `ignore_missing` has no const setter, so it's set on the struct `migrate!` builds.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate::Migrator {
    ignore_missing: true,
    ..sqlx::migrate!("./migrations")
};

pub async fn connect(url: &str) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .connect(url)
        .await?;
    migrate(&pool, MIGRATION_LOCK_TIMEOUT).await?;
    Ok(pool)
}

/// How long a migration's statement waits for a lock. During a roll the previous release still serves on this
/// database (ADR 38), and a statement queued for a table's lock, like `alter table`'s, holds every later query on that
/// table behind it, so a migration waiting on a long transaction would stall the serving replica's queries.
const MIGRATION_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs [`MIGRATOR`], trying again while a statement gives up on its lock: each try's transaction rolls back and lets
/// the queries behind it through. The other replicas starting wait the same way on the migrator's advisory lock. Each
/// try has a connection of its own, closed after it, since a failed run can leave the advisory lock held on it.
async fn migrate(pool: &PgPool, lock_timeout: std::time::Duration) -> anyhow::Result<()> {
    use sqlx::Connection;
    loop {
        let mut conn = sqlx::PgConnection::connect_with(&pool.connect_options()).await?;
        sqlx::query(AssertSqlSafe(format!(
            "set lock_timeout = {}",
            lock_timeout.as_millis()
        )))
        .execute(&mut conn)
        .await?;
        // `run_direct` is `run` without the `Acquire` bound, which isn't general enough for a future that's spawned.
        let result = MIGRATOR.run_direct(None, &mut conn, false).await;
        let _ = conn.close().await;
        match result {
            Err(e) if gave_up_on_a_lock(&e) => {
                tracing::warn!(error = %e, "a migration waited too long for a lock; trying again");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            result => return Ok(result?),
        }
    }
}

fn gave_up_on_a_lock(e: &sqlx::migrate::MigrateError) -> bool {
    use sqlx::migrate::MigrateError;
    let (MigrateError::Execute(e) | MigrateError::ExecuteMigration(e, _)) = e else {
        return false;
    };
    // lock_not_available
    e.as_database_error().and_then(|d| d.code()).as_deref() == Some("55P03")
}

#[cfg(test)]
mod migration_tests {
    use super::MIGRATOR;
    use std::collections::HashSet;

    /// The migrations numbered in sequence before new ones took a timestamp.
    const LAST_SEQUENTIAL: i64 = 75;

    /// New migrations are named by UTC timestamp (`YYYYMMDDHHMMSS_name.sql`) so parallel branches don't take the
    /// same number. `sqlx::migrate!` doesn't reject two files with one version, so this checks that too.
    #[test]
    fn migration_versions_are_unique_and_new_ones_are_timestamps() {
        let mut seen = HashSet::new();
        for m in MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
        {
            assert!(
                seen.insert(m.version),
                "two migrations have version {}",
                m.version
            );
            if m.version > LAST_SEQUENTIAL {
                assert!(
                    chrono::NaiveDateTime::parse_from_str(&m.version.to_string(), "%Y%m%d%H%M%S")
                        .is_ok(),
                    "migration {} ({}) isn't named by a UTC timestamp (YYYYMMDDHHMMSS)",
                    m.version,
                    m.description
                );
            }
        }
    }

    /// The newest migration from before the check below. Older ones aren't checked: #685 and #771 broke the rule.
    const LAST_BEFORE_CONTRACT_CHECK: i64 = 20261213150613;

    /// What a migration does that the previous release may not survive, found by keywords in its SQL: what each is,
    /// in words. Comments and string literals are left out first. It's a list of patterns, not a parser: other
    /// changes (a new meaning for existing values, or anything said in a way it doesn't know) still need the
    /// author's own care.
    fn contractions(sql: &str) -> Vec<&'static str> {
        use regex::Regex;
        let comments_and_strings = Regex::new(r"(?s)--[^\n]*|/\*.*?\*/|'(?:[^']|'')*'").unwrap();
        let sql = comments_and_strings.replace_all(sql, " ").to_lowercase();
        let mut found = Vec::new();
        let mut note = |what| {
            if !found.contains(&what) {
                found.push(what);
            }
        };
        let drop_table = Regex::new(r"\bdrop\s+table\b").unwrap();
        let rename = Regex::new(r"\brename\b").unwrap();
        let set_not_null = Regex::new(r"\bset\s+not\s+null\b").unwrap();
        let constraint =
            Regex::new(r"\badd\s+(?:constraint|primary\s+key|unique|foreign\s+key|check)\b")
                .unwrap();
        let alter_table = Regex::new(r"^\s*alter\s+table\b").unwrap();
        // `drop` in `alter table`, with what it drops. Dropping a constraint, a default or NOT NULL only loosens.
        let drop = Regex::new(r"\bdrop\s+(column\s+)?(?:if\s+exists\s+)?([a-z_]+)").unwrap();
        let retype = Regex::new(r"\balter\s+(?:column\s+)?\S+\s+(?:set\s+data\s+)?type\b").unwrap();
        // A unique index on a table the same migration creates is part of the new shape; on an existing table it
        // refuses writes the previous release makes, like a constraint. Only an unconditional `create table` makes one:
        // `if not exists` may find the table there already.
        let create_table =
            Regex::new(r#"\bcreate\s+table\s+(if\s+not\s+exists\s+)?([a-z_."]+)"#).unwrap();
        let unique_index =
            Regex::new(r#"\bcreate\s+unique\s+index\b[^;]*?\son\s+(?:only\s+)?([a-z_."]+)"#)
                .unwrap();
        let created: Vec<&str> = create_table
            .captures_iter(&sql)
            .filter(|c| c.get(1).is_none())
            .map(|c| c.get(2).unwrap().as_str())
            .collect();
        if unique_index
            .captures_iter(&sql)
            .any(|c| !created.contains(&c.get(1).unwrap().as_str()))
        {
            note("adds a unique index to an existing table");
        }
        for statement in sql.split(';') {
            if drop_table.is_match(statement) {
                note("drops a table");
            }
            if rename.is_match(statement) {
                note("renames something");
            }
            if set_not_null.is_match(statement) {
                note("sets NOT NULL");
            }
            if constraint.is_match(statement) {
                note("adds a constraint");
            }
            if !alter_table.is_match(statement) {
                continue;
            }
            if drop.captures_iter(statement).any(|c| {
                c.get(1).is_some()
                    || !["constraint", "default", "not", "expression", "identity"].contains(&&c[2])
            }) {
                note("drops a column");
            }
            if retype.is_match(statement) {
                note("changes a column's type");
            }
        }
        found
    }

    /// Whether a migration says which change stopped using what it drops, renames or tightens.
    fn says_contract(sql: &str) -> bool {
        regex::Regex::new(r"(?im)^\s*--\s*contract:.*#\d+")
            .unwrap()
            .is_match(sql)
    }

    /// Migrations are expand, then contract (ADR 38): the previous release has to keep running on the schema after a
    /// rollback (`docs/deploy.md`, "Rolling back"). A new migration that matches one of `contractions`' patterns (drops,
    /// renames, NOT NULL, constraints, type changes) fails here unless it says, in a `-- contract:` comment, which pull
    /// request's code stopped using the old shape. It can't see a change in meaning, like #771's rename of owners'
    /// `branch` capabilities by `update`, or a change it has no pattern for.
    #[test]
    fn new_migrations_are_additive_or_say_what_stopped_using_the_old_shape() {
        for m in MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .filter(|m| m.version > LAST_BEFORE_CONTRACT_CHECK)
        {
            let sql = m.sql.as_str();
            let found = contractions(sql);
            assert!(
                found.is_empty() || says_contract(sql),
                "migration {}_{} {}. Migrations are expand, then contract (ADR 38; docs/deploy.md, \"Rolling \
                 back\"): the previous release must still run on the new schema after a rollback, so a migration \
                 only adds, and drops, renames or tightens only a release after the code stopped using the old \
                 shape. If that's so, say where, with a comment such as `-- contract: the code stopped using this \
                 in #NNN`; otherwise add the new shape now and remove the old one in a later release. This check \
                 only looks for a few patterns in the SQL: it can't see a change in what existing values mean (like \
                 #771's), or one said in a way it has no pattern for, so other changes need the same care",
                m.version,
                m.description.replace(' ', "_"),
                found.join(", ")
            );
        }
    }

    #[test]
    fn the_contract_check_tells_contractions_from_additions() {
        // #685's migration, which the check would have refused.
        let dropped = MIGRATOR
            .iter()
            .find(|m| m.version == 20261206194119)
            .expect("the migration that dropped autopilot_suggest_left");
        assert_eq!(contractions(dropped.sql.as_str()), ["drops a column"]);
        assert!(!says_contract(dropped.sql.as_str()));

        for sql in [
            "drop table if exists old_things;",
            "ALTER TABLE t RENAME COLUMN a TO b;",
            "alter table t rename to u;",
            "alter table t alter column a set not null;",
            "alter table t add constraint t_a check (a > 0);",
            "alter table t add constraint t_a check (a > 0) not valid;",
            "alter table t add primary key (a);",
            "alter table user_settings drop timezone;",
            "alter table t drop constraint t_a, drop if exists b;",
            "alter table t alter column a type bigint;",
            "alter table t alter a set data type bigint;",
            // #812's, on `session_grants`, which was there before it.
            "create unique index if not exists session_grants_one_host on session_grants (session_id, (params->>'host'))\n    where capability = 'host';",
            "create unique index concurrently t_a on only t (lower(a));",
            "create table u (a text); create unique index t_a on t (a);",
            // The table may be there already.
            "create table if not exists t (a text);\ncreate unique index t_a on t (a) where a is not null;",
        ] {
            assert!(!contractions(sql).is_empty(), "{sql}");
        }
        for sql in [
            "create table t (a text not null);",
            "alter table t add column b text;",
            "create index t_a on t (a);",
            "alter table t alter column a drop not null, alter column b drop default;",
            "alter table t drop constraint t_a;",
            "alter table t add column kind text not null default 'rename';",
            "insert into t (a) values ('-- drop table t; rename');",
            "-- this doesn't drop column a or rename anything\nalter table t add column c int;",
            "create table t (a text); create unique index t_a on t (a);",
        ] {
            assert!(contractions(sql).is_empty(), "{sql}");
        }

        assert!(says_contract(
            "-- contract: the code stopped using this in #685\nalter table t drop column a;"
        ));
        assert!(!says_contract(
            "-- contract: later\nalter table t drop column a;"
        ));
        assert!(!says_contract("alter table t drop column a;"));
    }

    /// `crates/db/latest-migration` names the newest migration. Every pull request that adds one changes that line,
    /// so two open at once conflict in git, and the second can't merge until it's rebased on the first and these
    /// tests have run on both. Without it, two pull requests that each passed CI against an older main merged with
    /// one version between them (#811 and #818, both `20261210120000`).
    #[test]
    fn latest_migration_names_the_newest_migration() {
        let newest = MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .max_by_key(|m| m.version)
            .expect("there are migrations");
        let newest = format!(
            "{}_{}",
            newest.version,
            newest.description.replace(' ', "_")
        );
        let recorded = include_str!("../latest-migration").trim();
        assert_eq!(
            recorded, newest,
            "crates/db/latest-migration must name the newest migration, `{newest}`. If you added a migration and \
             that isn't it, rename yours to a timestamp later than `{newest}` and write your migration's name into \
             the file instead; a new migration is always the newest"
        );
    }

    /// After a rollback, the database has the newer release's migrations, which this binary doesn't know. It runs
    /// its own and starts rather than refusing them.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_migration_from_a_newer_release_doesnt_stop_the_start(db: sqlx::PgPool) {
        sqlx::query(
            "insert into _sqlx_migrations (version, description, success, checksum, execution_time) \
             values (99991231235959, 'from a newer release', true, '\\x00', 0)",
        )
        .execute(&db)
        .await
        .unwrap();
        MIGRATOR.run(&db).await.expect("starts on the newer schema");
    }

    /// A migration that can't get its lock gives up and tries again, rather than queueing every query behind it while
    /// the previous release serves.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_migration_gives_up_on_a_lock_and_tries_again(db: sqlx::PgPool) {
        let mut holder = db.begin().await.unwrap();
        sqlx::query("lock table _sqlx_migrations in access exclusive mode")
            .execute(&mut *holder)
            .await
            .unwrap();
        let migrating = tokio::spawn({
            let db = db.clone();
            async move { super::migrate(&db, std::time::Duration::from_millis(100)).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!migrating.is_finished(), "it waits while the lock is held");
        // Each try gives up after 100 ms, so nothing has queued on a lock for long: a migrator that waited on the table
        // would have been for the whole 500 ms, holding every later query behind it.
        let queued: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and clock_timestamp() - query_start > interval '300 milliseconds'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(queued, 0, "a migration waited on its lock past its timeout");
        holder.rollback().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), migrating)
            .await
            .expect("it gets the lock once it's free")
            .unwrap()
            .unwrap();
    }

    /// The migration that made `branch` a built-in renames an owner's own `branch` to a name that's free for them, and
    /// moves its grants, the grant requests for it and their standing approvals with it. It's run again here on rows
    /// made the way they were before it.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_owners_branch_capability_is_renamed_to_a_free_name(db: sqlx::PgPool) {
        use serde_json::json;
        use uuid::Uuid;

        let migration = MIGRATOR
            .iter()
            .find(|m| m.version == 20261209143429)
            .expect("the branch grants migration");
        let session = crate::test_util::session(&db, "dev").await;
        let id = Uuid::parse_str("0123abcd-ef01-7000-8000-000000000000").unwrap();
        for (definition, name) in [(id, "branch"), (Uuid::now_v7(), "branch-0123abcd")] {
            sqlx::query(
                "insert into capability_definitions (id, owner, name, description, mcp_url) \
                 values ($1, 'dev', $2, 'mine', 'http://mcp.example/')",
            )
            .bind(definition)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
        }
        let params = json!({"definition": id, "description": "mine"});
        crate::db::add_grant(
            &db,
            session,
            &sloppod_contracts::Grant::new("branch", params.clone()),
        )
        .await
        .unwrap();
        crate::db::insert_proposal(
            &db,
            session,
            "sloppod.grant.request",
            sloppod_protocol::api::ProposalStatus::Pending,
            &json!({"capability": "branch", "params": params}),
        )
        .await
        .unwrap();
        sqlx::query(
            "insert into standing_approvals (id, owner, kind, target) \
             values ($1, 'dev', 'sloppod.grant.request', 'branch')",
        )
        .bind(Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();

        // A name a standing approval of the owner's names already isn't free: it would approve requests for this one.
        sqlx::query(
            "insert into standing_approvals (id, owner, kind, target) \
             values ($1, 'dev', 'sloppod.grant.request', 'branch-0123abcde')",
        )
        .bind(Uuid::now_v7())
        .execute(&db)
        .await
        .unwrap();
        let graph = Uuid::now_v7();
        sqlx::query("insert into work_graphs (id, owner, name) values ($1, 'dev', 'plan')")
            .bind(graph)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("insert into autopilot_settings (graph_id, grants) values ($1, $2)")
            .bind(graph)
            .bind(json!([{"capability": "github"}, {"capability": "branch"}]))
            .execute(&db)
            .await
            .unwrap();

        // Another owner, with every start of its id taken already: a count follows the first 8.
        let crowded = Uuid::parse_str("0123abcd-ef01-7000-8000-000000000001").unwrap();
        let hex = crowded.simple().to_string();
        let mut names = vec![(crowded, "branch".to_owned())];
        names.extend((8..=25).map(|n| (Uuid::now_v7(), format!("branch-{}", &hex[..n]))));
        for (definition, name) in names {
            sqlx::query(
                "insert into capability_definitions (id, owner, name, description, mcp_url) \
                 values ($1, 'crowded', $2, 'theirs', 'http://mcp.example/')",
            )
            .bind(definition)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
        }

        sqlx::raw_sql(migration.sql.clone())
            .execute(&db)
            .await
            .unwrap();

        let renamed = "branch-0123abcdef";
        let scalar = |query: &'static str| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, String>(query)
                    .fetch_one(&db)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            scalar("select name from capability_definitions where id = '0123abcd-ef01-7000-8000-000000000000'").await,
            renamed
        );
        assert_eq!(
            scalar("select capability from session_grants").await,
            renamed
        );
        assert_eq!(
            scalar("select payload->>'capability' from proposals").await,
            renamed
        );
        assert_eq!(
            scalar("select string_agg(target, ',' order by target) from standing_approvals").await,
            "branch-0123abcde,branch-0123abcdef"
        );
        assert_eq!(
            scalar("select name from capability_definitions where id = '0123abcd-ef01-7000-8000-000000000001'").await,
            "branch-0123abcd-1"
        );
        assert_eq!(
            sqlx::query_scalar::<_, serde_json::Value>("select grants from autopilot_settings")
                .fetch_one(&db)
                .await
                .unwrap(),
            json!([{"capability": "github"}, {"capability": renamed}])
        );
    }
}

/// A row of a list that this release may not be able to read: after a rollback, the previous release reads rows a newer
/// one wrote, which can hold a value it doesn't know (a session's kind, review policy or phase, a proposal's status).
/// A list read through it skips such a row with a warning instead of failing as a whole, so one row can't stop the
/// runtime's work on the others (docs/deploy.md, "Rolling back"). Other errors still fail the list.
pub struct Readable<T>(Option<T>);

impl<'r, T: FromRow<'r, sqlx::postgres::PgRow>> FromRow<'r, sqlx::postgres::PgRow> for Readable<T> {
    fn from_row(row: &'r sqlx::postgres::PgRow) -> sqlx::Result<Self> {
        match T::from_row(row) {
            Ok(read) => Ok(Readable(Some(read))),
            Err(sqlx::Error::ColumnDecode { index, source }) => {
                let id = row.try_get::<Uuid, _>("id").ok();
                tracing::warn!(
                    row = std::any::type_name::<T>(),
                    id = ?id,
                    column = %index,
                    error = %source,
                    "skipping a row this release can't read; a newer release may have written it"
                );
                Ok(Readable(None))
            }
            Err(e) => Err(e),
        }
    }
}

/// The rows of a list read through [`Readable`] that this release could read.
pub fn readable_rows<T>(rows: Vec<Readable<T>>) -> Vec<T> {
    rows.into_iter().filter_map(|row| row.0).collect()
}

/// A condition on a row of `sessions`: its kind, review policy and phase are ones this release knows. For a query that
/// changes the rows it returns, such as a claim, which mustn't change one that [`Readable`] then leaves out.
fn known_session() -> String {
    fn any(names: impl Iterator<Item = &'static str>) -> String {
        names
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ")
    }
    format!(
        "kind in ({}) and review in ({}) and phase in ({})",
        any(SessionKind::ALL.iter().map(|k| k.as_str())),
        any(ReviewPolicy::ALL.iter().map(|r| r.as_str())),
        any(Phase::ALL.iter().map(|p| p.as_str())),
    )
}

/// Whether the row of `sessions` in a query is held after its run ended (the runtime's `autopilot::held`, ADR 32).
pub const HELD: &str = "exists (select 1 from autopilot_runs r where r.id = sessions.autopilot_run \
                        and r.stopped_at is not null)";

#[derive(Debug, Clone, FromRow)]
pub struct SessionRow {
    pub id: Uuid,
    pub owner: String,
    pub title: String,
    /// Whether a person or a parent session chose the title: the agent doesn't name the session then.
    pub custom_title: bool,
    /// Read strictly, like `kind` and `review`: a phase a newer release wrote fails the row, which lists skip
    /// ([`Readable`]), rather than reading as a phase this release would act on.
    #[sqlx(try_from = "String")]
    pub phase: Phase,
    /// The agent the session runs, e.g. `claude-code`.
    pub agent: String,
    #[sqlx(try_from = "String")]
    pub kind: SessionKind,
    #[sqlx(try_from = "String")]
    pub review: ReviewPolicy,
    pub agent_session_id: Option<String>,
    pub agent_state: Option<Value>,
    /// The session's current model, used whenever its agent starts.
    pub model: Option<String>,
    /// A model the user picked that the session moves onto before its next message (#461).
    pub pending_model: Option<String>,
    /// The repository the session is about, checked out as its working directory (ADR 1).
    pub repo: Option<String>,
    grants: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// When an event was last recorded; the session list is ordered by it.
    pub active_at: DateTime<Utc>,
    /// When it was deleted; it's restorable until it's purged.
    pub deleted_at: Option<DateTime<Utc>>,
    pub agent_status: Option<String>,
    pub agent_error: Option<String>,
    /// Why the repository's tools weren't installed as its pod last started; kept once the agent is ready.
    pub tools_problem: Option<String>,
    /// The session that spawned this one, for a sub-session (ADR 27).
    pub parent_id: Option<Uuid>,
    /// When the session, which hit its usage limit, carries on by itself (#251).
    pub limited_until: Option<DateTime<Utc>>,
    /// The session image its agent was last asked to move off: the one its pod ran then (#416).
    pub image_nudged: Option<String>,
    /// How much of its workspace volume is used, and its size, in bytes, as its supervisor last said, and when (#455).
    pub disk_used: Option<i64>,
    pub disk_size: Option<i64>,
    pub disk_seen_at: Option<DateTime<Utc>>,
    /// How many tokens of its context are used, of how many, as its agent last said (#508).
    pub context_used: Option<i64>,
    pub context_size: Option<i64>,
    /// Whether the user keeps a stopped session's volume rather than have it removed a while after it stopped.
    pub volume_kept: bool,
    /// Whether it existed before its repositories were tracked and its owner hasn't verified its history, which is closed to
    /// other sessions until they do (#506).
    pub history_unverified: bool,
    /// The session whose workspace volume this session's started as a copy of (#478), until the copy has been taken
    /// over; null for a workspace of its own.
    pub workspace_copied_from: Option<Uuid>,
    /// Where a copy of its workspace that was given up on stands (#478): `dropping` while what the copy left is
    /// still in the cluster, `placing` while a fresh workspace is brought up; null when nothing is pending.
    pub workspace_copy_stage: Option<String>,
    /// When it settled (#509): parked once every pull request it opened had merged or closed. Any change of phase
    /// clears it.
    pub settled_at: Option<DateTime<Utc>>,
    /// Whether the user pinned it (ADR 25): it's never archived by itself, and the UI lists it first.
    pub pinned: bool,
    /// Its checkouts as its supervisor last said (ADR 25), a list of [`Checkout`]; null when it hasn't.
    checkouts: Option<Value>,
    /// Whether that report could read every checkout; an incomplete one can't show the work is all pushed.
    pub checkouts_complete: bool,
    /// Whether that report was taken as the pod stopped, so nothing has changed the workspace since; cleared when the
    /// session is placed again.
    pub checkouts_final: bool,
    /// When it was archived (ADR 25): parked, with its pod, volume, keys and policy gone. Waking it clears it.
    pub archived_at: Option<DateTime<Utc>>,
    /// When the owner asked for it to be archived, until it is.
    pub archive_requested_at: Option<DateTime<Utc>>,
    /// When archiving began removing what it holds, until it's done: it's finished before the session is placed again.
    pub archive_started_at: Option<DateTime<Utc>>,
    /// When its agent declared it done (`finish_session`), and what it said it did: it settles once quiet, as when its
    /// pull requests have landed. Waking it, a new turn or the user writing to it clears both.
    pub finished_at: Option<DateTime<Utc>>,
    pub finish_summary: Option<String>,
    /// The seq of its last agent message, so UIs can tell a reply the user hasn't read; null before it has one.
    pub reply_seq: Option<i64>,
    /// What its agent says it's working on (`set_status`, ADR 35), and when it said so.
    pub status: Option<String>,
    pub status_at: Option<DateTime<Utc>>,
    /// How far along its agent's latest plan is (ADR 35), an [`api::PlanProgress`].
    pub(crate) plan: Option<Value>,
    /// Its tags (ADR 31), as `{id, name}` objects in the order they were added.
    tags: Value,
    /// How many times a wait of its fired and asked it to act (#72).
    pub condition_wakes: i32,
    /// How many of its waits are open (#72).
    pub open_waits: i64,
    /// What only its owner knows live, a [`LiveFields`], as the owner last stored it (ADR 38); null when none is
    /// stored or the replica that stored it is gone.
    pub(crate) live: Option<Value>,
}

/// What only a session's owner knows live (ADR 38), stored for every replica's reads of the session
/// (`session_live`): its open questions and permission requests, its agent's running commands, what the agent did
/// last and how many messages wait behind its turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveFields {
    pub questions: usize,
    pub permissions: usize,
    /// `None` until the session's supervisor says, and from supervisors that don't.
    pub commands: Option<usize>,
    pub command_lines: Vec<String>,
    pub doing: Option<api::Doing>,
    pub queued: usize,
    /// `Session::heard_at`: when the agent was last heard from, or its turn started; RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard_at: Option<String>,
}

impl SessionRow {
    /// Archived, being archived or asked to be, so news doesn't wake it (ADR 25); [`archived_for_news`] reads the same from the
    /// database.
    pub fn archived_for_news(&self) -> bool {
        self.archived_at.is_some()
            || self.archive_started_at.is_some()
            || self.archive_requested_at.is_some()
    }

    /// A fresh session as the tests need it.
    #[cfg(any(test, feature = "test-util"))]
    pub fn for_test(id: Uuid, owner: &str) -> Self {
        Self {
            id,
            owner: owner.to_owned(),
            title: String::new(),
            custom_title: false,
            phase: Phase::Starting,
            agent: "claude-code".to_owned(),
            kind: SessionKind::Work,
            review: ReviewPolicy::Off,
            agent_session_id: None,
            agent_state: None,
            model: None,
            pending_model: None,
            repo: None,
            grants: Value::Array(Vec::new()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            active_at: Utc::now(),
            deleted_at: None,
            agent_status: None,
            agent_error: None,
            tools_problem: None,
            parent_id: None,
            limited_until: None,
            image_nudged: None,
            disk_used: None,
            disk_size: None,
            disk_seen_at: None,
            context_used: None,
            context_size: None,
            volume_kept: false,
            history_unverified: false,
            workspace_copied_from: None,
            workspace_copy_stage: None,
            settled_at: None,
            pinned: false,
            checkouts: None,
            checkouts_complete: false,
            checkouts_final: false,
            archived_at: None,
            archive_requested_at: None,
            archive_started_at: None,
            finished_at: None,
            finish_summary: None,
            reply_seq: None,
            status: None,
            status_at: None,
            plan: None,
            tags: Value::Array(Vec::new()),
            condition_wakes: 0,
            open_waits: 0,
            live: None,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn set_grants(&mut self, grants: &[Grant]) {
        self.grants = serde_json::to_value(grants).expect("grants serialize");
    }

    pub fn grants(&self) -> Vec<Grant> {
        serde_json::from_value(self.grants.clone()).unwrap_or_default()
    }

    pub fn context(&self) -> SessionContext {
        SessionContext {
            session_id: self.id.to_string(),
            owner: self.owner.clone(),
            grants: self.grants(),
            role: self.role(),
        }
    }

    /// What the session is for, from its kind and parent: every reader of a session's role goes through here.
    pub fn role(&self) -> SessionRole {
        match (self.kind, self.parent_id) {
            (SessionKind::Review, _) => SessionRole::Review,
            (SessionKind::Utility, _) => SessionRole::Utility,
            (SessionKind::Work, Some(parent)) => SessionRole::SubSession {
                parent: parent.to_string(),
            },
            (SessionKind::Work, None) => SessionRole::Work,
        }
    }

    /// What its owner last stored of what only it knows live (ADR 38); all empty when nothing current is.
    pub fn live(&self) -> LiveFields {
        self.live
            .clone()
            .and_then(|live| serde_json::from_value(live).ok())
            .unwrap_or_default()
    }

    pub fn to_api(&self) -> Session {
        let context = self.context();
        let live = self.live();
        let repo = match &self.repo {
            Some(repo) => context.writable_repo_for(repo),
            None => context.writable_repo(),
        };
        Session {
            id: self.id,
            title: self.title.clone(),
            repo: repo
                .as_ref()
                .map(|r| r.repo.to_owned())
                .or(self.repo.clone()),
            branch: repo.as_ref().and_then(|r| r.branch).map(str::to_owned),
            grants: self
                .grants
                .as_array()
                .into_iter()
                .flatten()
                .zip(&context.grants)
                .map(|(row, g)| api::Grant {
                    capability: g.capability.clone(),
                    params: g.params.clone(),
                    description: Some(sloppod_base::capabilities::describe(g)),
                    id: row["id"].as_str().and_then(|id| id.parse().ok()),
                    created_at: row["created_at"].as_str().map(str::to_owned),
                    expires_at: row["expires_at"].as_str().map(str::to_owned),
                    idle_for: row["idle_for"].as_i64(),
                })
                .collect(),
            phase: self.phase,
            agent: self.agent.clone(),
            model: self.model.clone(),
            pending_model: self.pending_model.clone(),
            kind: self.kind,
            review: self.review,
            created_at: self.created_at.to_rfc3339(),
            updated_at: self.updated_at.to_rfc3339(),
            active_at: self.active_at.to_rfc3339(),
            deleted_at: self.deleted_at.map(|d| d.to_rfc3339()),
            agent_status: self.agent_status.clone(),
            agent_error: self.agent_error.clone(),
            tools_problem: self.tools_problem.clone(),
            parent_id: self.parent_id,
            limited_until: self.limited_until.map(|d| d.to_rfc3339()),
            commands: live.commands,
            command_lines: live.command_lines,
            waiting: api::Waiting {
                questions: live.questions,
                permissions: live.permissions,
                ..Default::default()
            },
            unschedulable: None,
            disk: match (self.disk_used, self.disk_size, self.disk_seen_at) {
                (Some(used), Some(size), Some(seen_at)) => Some(api::Disk {
                    used: used.max(0) as u64,
                    size: size.max(0) as u64,
                    seen_at: seen_at.to_rfc3339(),
                }),
                _ => None,
            },
            context: match (self.context_used, self.context_size) {
                (Some(used), Some(size)) => Some(api::Context {
                    used: used.max(0) as u64,
                    size: size.max(0) as u64,
                }),
                _ => None,
            },
            volume_kept: self.volume_kept,
            history_unverified: self.history_unverified,
            settled_at: self.settled_at.map(|d| d.to_rfc3339()),
            pinned: self.pinned,
            unpushed_work: self.unpushed_work(),
            archived_at: self.archived_at.map(|d| d.to_rfc3339()),
            archiving: self.archive_requested_at.is_some(),
            finished: self.finished_at.map(|at| api::Finished {
                at: at.to_rfc3339(),
                summary: self.finish_summary.clone().unwrap_or_default(),
            }),
            tags: serde_json::from_value(self.tags.clone()).unwrap_or_default(),
            read_seq: None,
            reply_seq: self.reply_seq,
            doing: live.doing,
            queued: live.queued,
            heard_at: live.heard_at,
            work_item: None,
            status: self
                .status
                .clone()
                .zip(self.status_at)
                .map(|(text, at)| api::Status {
                    text,
                    at: at.to_rfc3339(),
                }),
            plan: self
                .plan
                .clone()
                .and_then(|plan| serde_json::from_value(plan).ok()),
            waits: self.open_waits.max(0) as usize,
            condition_wakes: self.condition_wakes.max(0) as u32,
        }
    }

    /// Its checkouts that have work not pushed, as its supervisor last said; `None` when it hasn't said (ADR 25), or
    /// its last report couldn't read every checkout and found none: that isn't knowing there's none.
    pub fn unpushed_work(&self) -> Option<Vec<Checkout>> {
        let checkouts: Vec<Checkout> = serde_json::from_value(self.checkouts.clone()?).ok()?;
        let unpushed: Vec<Checkout> = checkouts
            .into_iter()
            .filter(Checkout::has_unpushed_work)
            .collect();
        (self.checkouts_complete || !unpushed.is_empty()).then_some(unpushed)
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Why the session can't act any more, if it can't: it's stopped, parked or deleted. A pod of it that's still up
    /// gets nothing done in its name: no egress through the authorizer, no tools, no memory (#60).
    pub fn not_acting(&self) -> Option<&'static str> {
        if self.deleted_at.is_some() {
            return Some("deleted");
        }
        match self.phase() {
            Phase::Stopped => Some("stopped"),
            Phase::Parked => Some("parked"),
            _ => None,
        }
    }
}

pub(crate) const SESSION_COLUMNS: &str = "id, owner, title, custom_title, phase, agent, kind, review, agent_session_id, agent_state, model, pending_model, repo, created_at, updated_at, active_at, deleted_at, agent_status, agent_error, tools_problem, parent_id, limited_until, image_nudged, disk_used, disk_size, disk_seen_at, context_used, context_size, volume_kept, workspace_copied_from, workspace_copy_stage, settled_at, finished_at, finish_summary, pinned, checkouts, checkouts_complete, checkouts_final, archived_at, archive_requested_at, archive_started_at, reply_seq, status, status_at, plan, condition_wakes, \
     (select count(*) from session_waits w where w.session_id = sessions.id and w.ended_at is null) as open_waits, \
     coalesce((select jsonb_agg(jsonb_build_object('id', g.id, 'capability', g.capability, 'params', g.params, \
     'created_at', g.created_at, 'expires_at', g.expires_at, \
     'idle_for', extract(epoch from g.idle_for)::bigint) order by g.created_at) \
     from session_grants g where g.session_id = sessions.id and (g.expires_at is null or g.expires_at > now())), \
     '[]'::jsonb) as grants, \
     exists(select 1 from history_unverified h where h.session_id = sessions.id) as history_unverified, \
     coalesce((select jsonb_agg(jsonb_build_object('id', t.id, 'name', t.name) order by st.added_at, t.name) \
     from session_tags st join tags t on t.id = st.tag_id where st.session_id = sessions.id), '[]'::jsonb) as tags, \
     (select l.fields from session_live l where l.session_id = sessions.id and (l.replica is null or exists \
     (select 1 from runtime_replicas r where r.id = l.replica and r.heartbeat_at > now() - interval '20 seconds'))) \
     as live";

pub struct NewSessionRow<'a> {
    pub id: Uuid,
    pub owner: &'a str,
    pub title: &'a str,
    pub custom_title: bool,
    pub pending_prompt: &'a str,
    pub agent: &'a str,
    pub kind: SessionKind,
    pub review: ReviewPolicy,
    pub model: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub grants: &'a [Grant],
}

/// Keeps the span a session was started from, as a W3C traceparent (#487).
pub async fn set_session_trace(db: &PgPool, id: Uuid, traceparent: &str) -> sqlx::Result<()> {
    sqlx::query("update sessions set trace_parent = $2 where id = $1")
        .bind(id)
        .bind(traceparent)
        .execute(db)
        .await?;
    Ok(())
}

/// The span each session still about was started from, where it was kept.
pub async fn session_traces(db: &PgPool) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as(
        "select id, trace_parent from sessions where trace_parent is not null and deleted_at is null",
    )
    .fetch_all(db)
    .await
}

/// The items a session is linked to, in its owner's graphs: id, title, state, whether unattended, and the graph's
/// name.
pub async fn linked_work(
    db: &PgPool,
    session: &SessionContext,
) -> Vec<(Uuid, String, String, bool, String)> {
    sqlx::query_as(
        "select i.id, i.title, i.state, i.unattended, g.name from work_links l join work_items i on i.id = l.item_id \
         join work_graphs g on g.id = i.graph_id \
         where l.kind = 'session' and l.target = $1 and g.owner = $2 order by g.name, i.rank",
    )
    .bind(&session.session_id)
    .bind(&session.owner)
    .fetch_all(db)
    .await
    .unwrap_or_default()
}

/// Makes `child` a sub-session of `parent` (ADR 27).
pub async fn set_parent(db: &PgPool, child: Uuid, parent: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set parent_id = $2 where id = $1")
        .bind(child)
        .bind(parent)
        .execute(db)
        .await?;
    Ok(())
}

/// A session's sub-sessions, oldest first.
pub async fn children(db: &PgPool, parent: Uuid) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where parent_id = $1 and deleted_at is null order by created_at"
    )))
    .bind(parent)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Whether `session` or any session it's a sub-session of is deleted.
pub async fn deleted_in_line(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "with recursive up as (select id, parent_id, deleted_at from sessions where id = $1 \
           union all select s.id, s.parent_id, s.deleted_at from sessions s join up on s.id = up.parent_id) \
         select exists(select 1 from up where deleted_at is not null)",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// Every sub-session below `session` that isn't deleted, at any depth, also below sub-sessions that are.
/// Read strictly, unlike other lists: deleting a session stops each of these, so one this release can't read fails
/// the whole list rather than being left running.
pub async fn descendants(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with recursive down as (select id from sessions where parent_id = $1 \
           union all select s.id from sessions s join down on s.parent_id = down.id) \
         select {SESSION_COLUMNS} from sessions where id in (select id from down) and deleted_at is null \
         order by created_at"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// Whether `session` is below `ancestor` at any depth, deleted or not. A session isn't its own descendant.
pub async fn descendant_of(db: &PgPool, session: Uuid, ancestor: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "with recursive up as (select id, parent_id from sessions where id = $1 \
           union all select s.id, s.parent_id from sessions s join up on s.id = up.parent_id) \
         select exists(select 1 from up where id = $2 and id <> $1)",
    )
    .bind(session)
    .bind(ancestor)
    .fetch_one(db)
    .await
}

/// The root of `session`'s tree: the session at the top of its line of parents, itself if it has none (or isn't there).
pub async fn root_of(db: &PgPool, session: Uuid) -> sqlx::Result<Uuid> {
    let root: Option<Uuid> = sqlx::query_scalar(
        "with recursive up as (select id, parent_id from sessions where id = $1 \
           union all select s.id, s.parent_id from sessions s join up on s.id = up.parent_id) \
         select id from up where parent_id is null",
    )
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(root.unwrap_or(session))
}

/// How many sub-sessions of `session`'s tree, its root's descendants, are running: what ADR 27's limit counts.
pub async fn running_in_tree(db: &PgPool, session: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "with recursive up as (select id, parent_id from sessions where id = $1 \
           union all select s.id, s.parent_id from sessions s join up on s.id = up.parent_id), \
         down as (select id from up where parent_id is null \
           union all select s.id from sessions s join down on s.parent_id = down.id) \
         select count(*) from sessions where id in (select id from down) and parent_id is not null \
           and deleted_at is null and phase not in ('stopped', 'parked')",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

pub async fn insert_session(db: &PgPool, new: NewSessionRow<'_>) -> sqlx::Result<SessionRow> {
    let mut tx = db.begin().await?;
    let id = new.id;
    insert_session_in(&mut tx, new).await?;
    tx.commit().await?;
    Ok(get_session(db, id).await?.expect("session just inserted"))
}

/// [`insert_session`] for a proposal's reviewer, made its reviewer in the same transaction: unlinked for a moment, a
/// review session looks done to [`idle_review_sessions`], and a replica sweeping kept reviewers then would retire it
/// before it was ever placed.
pub async fn insert_review_session(
    db: &PgPool,
    new: NewSessionRow<'_>,
    proposal: Uuid,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let id = new.id;
    insert_session_in(&mut tx, new).await?;
    set_review_session(&mut *tx, proposal, id).await?;
    tx.commit().await?;
    Ok(())
}

async fn insert_session_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: NewSessionRow<'_>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into sessions (id, owner, title, custom_title, pending_prompt, model, repo, agent, kind, review) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(new.id)
    .bind(new.owner)
    .bind(new.title)
    .bind(new.custom_title)
    .bind(new.pending_prompt)
    .bind(new.model)
    .bind(new.repo)
    .bind(new.agent)
    .bind(new.kind.as_str())
    .bind(new.review.as_str())
    .execute(&mut **tx)
    .await?;
    for grant in new.grants {
        insert_grant(&mut **tx, new.id, grant, grant.expires_at.as_deref()).await?;
    }
    Ok(())
}

pub async fn list_sessions(db: &PgPool, owner: &str) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where owner = $1 and kind = 'work' and deleted_at is null \
         order by active_at desc"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The owner's work sessions that are live: not deleted, and not below a deleted one (restoring a sub-session leaves its
/// deleted parent deleted). `only` narrows it to one session. What a session may read of the others' histories starts
/// from this list (`history::readable`).
pub async fn live_work_sessions(
    db: &PgPool,
    owner: &str,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with recursive up as (select id as root, id, parent_id, deleted_at from sessions \
           where owner = $1 and kind = 'work' \
           union all select up.root, p.id, p.parent_id, p.deleted_at from sessions p join up on p.id = up.parent_id) \
         select {SESSION_COLUMNS} from sessions where owner = $1 and kind = 'work' \
         and ($2::uuid is null or id = $2) \
         and id not in (select root from up where deleted_at is not null) order by active_at desc"
    )))
    .bind(owner)
    .bind(only)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The owner's sessions that are deleted but not purged yet, most recently deleted first.
pub async fn deleted_sessions(db: &PgPool, owner: &str) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where owner = $1 and kind = 'work' and deleted_at is not null \
         and purge_started_at is null order by deleted_at desc"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Ends a session's preview logins, the tokens not yet used and its public links (ADR 34), in the transaction that
/// deletes or archives it, under the lock trading a token takes for the session: they go with the change, or neither
/// does.
async fn end_previews(tx: &mut sqlx::PgConnection, id: Uuid) -> sqlx::Result<()> {
    lock_session_previews(&mut *tx, id).await?;
    // Its public links end with it (ADR 34, 2026-12-21); the sweep deletes their snapshots.
    sqlx::query(
        "update publications set revoked_at = now() where session_id = $1 and revoked_at is null",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from preview_tokens where session_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from preview_logins where session_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Holds, until the transaction ends, the lock that trading a token for a preview login takes for its owner: ending
/// the owner's logins takes it too, so no login is made after they were ended. Taken before the session's.
pub async fn lock_owner_previews(tx: &mut sqlx::PgConnection, owner: &str) -> sqlx::Result<()> {
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('sloppod.previews.owner:' || $1, 0))",
    )
    .bind(owner)
    .execute(tx)
    .await
    .map(|_| ())
}

/// The same for a session, which deleting or archiving it takes to end its logins.
pub async fn lock_session_previews(tx: &mut sqlx::PgConnection, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('sloppod.previews.session:' || $1::text, 0))",
    )
    .bind(id)
    .execute(tx)
    .await
    .map(|_| ())
}

/// Marks a session deleted, ending its preview logins.
pub async fn mark_deleted(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    end_previews(&mut tx, id).await?;
    sqlx::query("update sessions set deleted_at = now() where id = $1 and deleted_at is null")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Restores a deleted session, unless a purge has claimed it; returns whether it did.
pub async fn restore(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update sessions set deleted_at = null where id = $1 and deleted_at is not null and purge_started_at is null",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Claims the sessions deleted longer than `age` ago for purging, including ones an earlier purge didn't finish.
/// A claimed session can no longer be restored.
pub async fn claim_purges(
    db: &PgPool,
    age: chrono::Duration,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<SessionRow>> {
    let known = known_session();
    sqlx::query_as(AssertSqlSafe(format!(
        "update sessions set purge_started_at = coalesce(purge_started_at, now()) \
         where deleted_at < $1 and purged_at is null and ($2::uuid is null or id = $2) and {known} returning {SESSION_COLUMNS}"
    )))
    .bind(Utc::now() - age)
    .bind(only)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Records that a purge removed everything of the session, its volume's disk use with it, in one update (#455).
pub async fn finish_purge(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "with attached as (delete from session_attached_accounts where session_id = $1::text) \
         update sessions set purged_at = now(), disk_used = null, disk_size = null, disk_seen_at = null where id = $1",
    )
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// A pull request the runtime opened for a session, and what it last saw of it (`pulls`).
#[derive(Debug, Clone, FromRow)]
pub struct WatchedPull {
    pub session_id: Uuid,
    pub owner: String,
    pub repo: String,
    pub number: i64,
    /// When the proposal that opened it was made.
    pub proposed_at: DateTime<Utc>,
    pub observed: Option<Value>,
    /// When what was seen was saved: a generation of the watch, which a change told from it is named under.
    pub observed_at: Option<DateTime<Utc>>,
}

/// The pull requests the runtime opened, as `(session_id, repo, number, proposed_at)`: from executed pull request and
/// stack proposals.
const OPENED_PULLS: &str = "\
    select p.session_id, lower(p.payload->>'repo') as repo, (p.result->>'number')::bigint as number, \
      p.created_at as proposed_at \
    from proposals p where p.kind = 'github.pr.create' and p.status = 'executed' and p.result ? 'number' \
    union \
    select p.session_id, lower(p.payload->>'repo'), (pull->>'number')::bigint, p.created_at \
    from proposals p, jsonb_array_elements(p.result->'pull_requests') pull \
    where p.kind = 'github.stack.create' and p.status = 'executed' and pull ? 'number'";

/// The pull requests the runtime set to merge for a session (`github.pr.merge`), in [`OPENED_PULLS`]'s shape and ending in
/// `union` to go before it: watched like those it opened, but not counted as the session's work landing.
const SET_TO_MERGE: &str = "\
    select p.session_id, lower(p.payload->>'repo') as repo, (p.result->>'number')::bigint as number, \
      p.created_at as proposed_at \
    from proposals p where p.kind = 'github.pr.merge' and p.status = 'executed' and p.result ? 'number' \
    union ";

/// The open pull requests the runtime opened or set to merge ([`SET_TO_MERGE`]), of sessions that aren't stopped or
/// deleted. One last seen merged or closed isn't watched any more.
pub async fn watched_pulls(db: &PgPool) -> sqlx::Result<Vec<WatchedPull>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with {} \
         select o.session_id, o.owner, o.repo, o.number, o.proposed_at, w.observed, w.updated_at as observed_at \
         from watching o \
         left join pull_watches w on w.repo = o.repo and w.number = o.number \
         where coalesce(w.observed->>'state', 'OPEN') = 'OPEN' \
         order by o.repo, o.number, o.proposed_at desc",
        watching()
    )))
    .fetch_all(db)
    .await
}

/// Records a GitHub webhook delivery by its id (#204); false for one already taken, which is a replay.
pub async fn take_delivery(db: &PgPool, id: &str) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("insert into github_deliveries (id) values ($1) on conflict do nothing")
            .bind(id)
            .execute(db)
            .await?
            .rows_affected()
            == 1,
    )
}

/// Forgets the webhook deliveries taken longer ago than `days`.
pub async fn purge_deliveries(db: &PgPool, days: i32) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "delete from github_deliveries where received_at < now() - make_interval(days => $1)",
    )
    .bind(days)
    .execute(db)
    .await?
    .rows_affected())
}

/// What the runtime last saw of each pull request it watches for a session.
pub async fn session_pull_watches(
    db: &PgPool,
    session: Uuid,
) -> sqlx::Result<Vec<(String, i64, Value)>> {
    sqlx::query_as("select repo, number, observed from pull_watches where session_id = $1")
        .bind(session)
        .fetch_all(db)
        .await
}

/// Whether a session is archived, being archived or asked to be, so news doesn't wake it (ADR 25): the test the runtime's wake for
/// news makes (`lifecycle::wake_as`). False for one that doesn't exist.
pub async fn archived_for_news(db: impl sqlx::PgExecutor<'_>, id: Uuid) -> sqlx::Result<bool> {
    Ok(sqlx::query_scalar(
        "select archived_at is not null or archive_started_at is not null or archive_requested_at is not null \
         from sessions where id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .unwrap_or(false))
}

/// The owner's utility session (ADR 26), if they have one that isn't stopped.
pub async fn utility_session(db: &PgPool, owner: &str) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where owner = $1 and kind = 'utility' and phase <> 'stopped' \
         and deleted_at is null order by created_at limit 1"
    )))
    .bind(owner)
    .fetch_optional(db)
    .await
}

/// Every owner's utility session that isn't stopped.
pub async fn utility_sessions(db: &PgPool) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where kind = 'utility' and phase <> 'stopped' and deleted_at is null"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Keeps what was last seen of a pull request.
/// What was last seen of pull request `number` of `repo`, if anything was, and when it was saved.
pub async fn pull_watch_observed(
    db: &PgPool,
    repo: &str,
    number: i64,
) -> sqlx::Result<Option<(Value, DateTime<Utc>)>> {
    sqlx::query_as("select observed, updated_at from pull_watches where repo = $1 and number = $2")
        .bind(repo)
        .bind(number)
        .fetch_optional(db)
        .await
}

pub async fn save_pull_watch(
    db: impl sqlx::PgExecutor<'_>,
    repo: &str,
    number: i64,
    session: Uuid,
    observed: &Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into pull_watches (repo, number, session_id, observed) values ($1, $2, $3, $4) \
         on conflict (repo, number) do update set observed = excluded.observed, updated_at = now()",
    )
    .bind(repo)
    .bind(number)
    .bind(session)
    .bind(observed)
    .execute(db)
    .await?;
    Ok(())
}

/// The watches of pull requests that a session may have, as a `watching` table of `(session_id, owner, repo, number,
/// proposed_at)` after `with`: those the runtime opened or set to merge, of sessions that aren't stopped or deleted.
/// Polling them and taking back the highlights of those that went (#706) read it alike.
fn watching() -> String {
    format!(
        "opened as ({SET_TO_MERGE}{OPENED_PULLS}), watching as (select o.session_id, s.owner, o.repo, o.number, \
         o.proposed_at from opened o join sessions s on s.id = o.session_id \
         where s.phase <> 'stopped' and s.deleted_at is null)"
    )
}

/// The owner's highlights of stuck pull requests (#706) that nothing watches any more, as `(repo, number, highlight)`:
/// the watch's last session that isn't stopped or deleted went, so no check will take them back.
pub async fn unwatched_owner_highlights(db: &PgPool) -> sqlx::Result<Vec<(String, i64, Value)>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with {} select w.repo, w.number, w.observed->'owner_highlight' from pull_watches w \
         where jsonb_typeof(w.observed->'owner_highlight') = 'object' \
           and not exists (select 1 from watching o where o.repo = w.repo and o.number = w.number)",
        watching()
    )))
    .fetch_all(db)
    .await
}

/// Forgets the owner's highlight `id` of a pull request nothing watches, if that's still so: still nothing watches it,
/// and its highlight is still that one. False when either changed, so it isn't to be taken back.
pub async fn forget_unwatched_owner_highlight(
    db: impl sqlx::PgExecutor<'_>,
    repo: &str,
    number: i64,
    id: Uuid,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(AssertSqlSafe(format!(
        "with {} update pull_watches w set observed = observed - 'owner_highlight' \
         where w.repo = $1 and w.number = $2 and w.observed->'owner_highlight'->>'id' = $3::text \
           and not exists (select 1 from watching o where o.repo = w.repo and o.number = w.number)",
        watching()
    )))
    .bind(repo)
    .bind(number)
    .bind(id)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

pub async fn active_sessions(db: &PgPool) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where phase not in ('stopped', 'parked')"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Notes whether the session was woken by news it has to act on (#539); any other wake, or the user writing to it,
/// clears it.
pub async fn set_woken_for_news(db: &PgPool, session: Uuid, woken: bool) -> sqlx::Result<()> {
    sqlx::query("update sessions set woken_for_news = $2 where id = $1 and woken_for_news <> $2")
        .bind(session)
        .bind(woken)
        .execute(db)
        .await?;
    Ok(())
}

/// Nothing in the session waits on the user: no proposal pending their decision, no open highlight, no question
/// unanswered, no secret request open (ADR 36).
fn nothing_for_the_user() -> String {
    format!(
        "not exists (select 1 from proposals p where p.session_id = sessions.id and p.status = 'pending') \
         and not exists (select 1 from highlights where session_id = sessions.id {OPEN_HIGHLIGHT}) \
         and not exists (select 1 from session_questions q where q.session_id = sessions.id) \
         and not exists (select 1 from secret_requests s where s.session_id = sessions.id and s.state = 'open')"
    )
}

/// The work sessions woken by news (#539) that are idle now and have been quiet since `quiet_since`, with nothing
/// waiting on the user.
pub async fn settled_after_news(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where woken_for_news and kind = 'work' and phase = 'idle' \
           and deleted_at is null and active_at <= $1 and {}",
        nothing_for_the_user()
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The work sessions, sub-sessions included, idle since `quiet_since`: what idle parking (ADR 25) looks at. An `ask_user`
/// question open keeps only a sub-session up: its answer wakes a session, but can find a sub-session's tree full.
/// Whether a turn, the queue, the agent's permission request or a command keeps one up is the hub's to say as it
/// parks it.
pub async fn idle_since(db: &PgPool, quiet_since: DateTime<Utc>) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where kind = 'work' and phase = 'idle' and deleted_at is null \
           and active_at <= $1 \
           and (parent_id is null or not exists (select 1 from session_questions q where q.session_id = sessions.id))"
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The work sessions, not sub-sessions, whose work has landed (#509): they opened at least one pull request or
/// declared themselves done, every one they opened was last seen merged or closed, nothing of theirs is on its way to becoming another (in review,
/// sent back, pending or approved), they're idle and have been quiet since `quiet_since` (`finished_quiet_since` for
/// those that declared themselves done), and nothing waits on the user.
pub async fn settled_after_pulls(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
    finished_quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with opened as ({OPENED_PULLS}) \
         select {SESSION_COLUMNS} from sessions where phase = 'idle' \
           and active_at <= case when finished_at is null then $1 else $2 end and {}",
        work_landed()
    )))
    .bind(quiet_since)
    .bind(finished_quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The parked work sessions held to an autopilot run, during it or after it (ADR 32), whose work has landed as
/// [`settled_after_pulls`] has it: parked already, they settle without having to go quiet.
pub async fn landed_in_runs(db: &PgPool) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with opened as ({OPENED_PULLS}) \
         select {SESSION_COLUMNS} from sessions where phase = 'parked' and autopilot_run is not null \
           and settled_at is null and {}",
        work_landed()
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Whether a session of an autopilot run's can still move it (ADR 32): one held to it that holds a slot, or is parked
/// with an item it's on, or any it started or woke with an open pull request or a pending proposal.
pub async fn run_moving(db: &PgPool, run: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "with opened as ({OPENED_PULLS}) \
         select exists (select 1 from sessions s where s.autopilot_run = $1 and s.deleted_at is null \
             and (s.phase not in ('parked', 'stopped') \
               or (s.phase = 'parked' and exists (select 1 from work_links l where l.kind = 'session' \
                 and l.target = s.id::text and l.status = 'open')))) \
           or exists (select 1 from autopilot_run_sessions r join proposals p on p.session_id = r.session_id \
             where r.run_id = $1 and p.status in ('pending', 'in_review', 'changes_requested', 'approved')) \
           or exists (select 1 from autopilot_run_sessions r join opened o on o.session_id = r.session_id \
             left join pull_watches w on w.repo = o.repo and w.number = o.number \
             where r.run_id = $1 and coalesce(w.observed->>'state', 'OPEN') = 'OPEN')"
    )))
    .bind(run)
    .fetch_one(db)
    .await
}

/// A work session, not a sub-session, whose work has landed (#509): it opened at least one pull request (`opened`, as
/// [`OPENED_PULLS`] lists them) or declared itself done (`finished_at`), every one it opened was last seen merged or
/// closed, nothing of its is on its way to becoming another, it has no wait open (#72), and nothing waits on the user.
fn work_landed() -> String {
    format!(
        "kind = 'work' and parent_id is null and deleted_at is null \
           and (finished_at is not null or exists (select 1 from opened o where o.session_id = sessions.id)) \
           and {}",
        nothing_at_stake()
    )
}

/// Nothing of the session's is open or on its way: no pull request it opened (`opened`, as [`OPENED_PULLS`] lists
/// them) last seen open, no proposal on its way to becoming one (in review, sent back or approved), no wait open
/// (#72), and nothing waits on the user.
fn nothing_at_stake() -> String {
    format!(
        "not exists (select 1 from opened o \
           left join pull_watches w on w.repo = o.repo and w.number = o.number \
           where o.session_id = sessions.id and coalesce(w.observed->>'state', 'OPEN') = 'OPEN') \
         and not exists (select 1 from proposals p where p.session_id = sessions.id \
           and p.status in ('in_review', 'changes_requested', 'approved')) \
         and not {WAITING} and {}",
        nothing_for_the_user()
    )
}

/// The work sessions, not sub-sessions, idle since `quiet_since` with nothing at stake: their last checkout report
/// read every checkout and shows no work unpushed, and nothing of theirs is open, on its way or waiting on the user
/// ([`nothing_at_stake`]). What parking them sooner than idle parking would (ADR 25) looks at; whether a turn, the
/// queue, a permission request or a command keeps one up is the hub's to say as it parks it.
pub async fn idle_and_clear_since(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with opened as ({OPENED_PULLS}) \
         select {SESSION_COLUMNS} from sessions where kind = 'work' and parent_id is null and phase = 'idle' \
           and deleted_at is null and active_at <= $1 \
           and checkouts is not null and checkouts_complete and not {HAS_UNPUSHED_WORK} and {}",
        nothing_at_stake()
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Notes that the session settled (#509), or that the park meant to follow didn't happen: cleared again unless it's
/// parked.
pub async fn set_settled(db: &PgPool, session: Uuid, settled: bool) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set settled_at = case when $2 then now() else null end \
         where id = $1 and ($2 or phase <> 'parked')",
    )
    .bind(session)
    .bind(settled)
    .execute(db)
    .await?;
    Ok(())
}

/// Notes that the session's agent declared it done (`finish_session`), with what it said it did, whose summary takes
/// its status's place (ADR 35), or with `None` takes that back; says whether it changed anything.
pub async fn set_finished(db: &PgPool, session: Uuid, summary: Option<&str>) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "update sessions set finished_at = case when $2::text is null then null else now() end, finish_summary = $2, \
         status = case when $2::text is null then status end, status_at = case when $2::text is null then status_at end \
         where id = $1 and (finished_at is not null or $2::text is not null)",
    )
    .bind(session)
    .bind(summary)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Sets what the session's agent says it's working on (`set_status`, ADR 35), or with `None` clears it, as when it
/// settles; says whether it changed anything.
pub async fn set_status(db: &PgPool, session: Uuid, text: Option<&str>) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "update sessions set status = $2, status_at = case when $2::text is null then null else now() end \
         where id = $1 and ($2::text is not null or status is not null)",
    )
    .bind(session)
    .bind(text)
    .execute(db)
    .await?;
    Ok(changed.rows_affected() > 0)
}

/// Keeps how far along the session's agent's latest plan is (ADR 35), or with `None` that it has none; says whether
/// that changed what was kept.
pub async fn set_plan(
    db: &PgPool,
    session: Uuid,
    plan: Option<&api::PlanProgress>,
) -> sqlx::Result<bool> {
    let plan = plan.map(|p| serde_json::to_value(p).expect("a plan serializes"));
    let changed =
        sqlx::query("update sessions set plan = $2 where id = $1 and plan is distinct from $2")
            .bind(session)
            .bind(plan)
            .execute(db)
            .await?;
    Ok(changed.rows_affected() > 0)
}

/// Stores what only the session's owner, `replica`, knows live (ADR 38), replacing what was stored.
pub async fn set_live(
    db: &PgPool,
    session: Uuid,
    replica: Option<Uuid>,
    version: i64,
    fields: &LiveFields,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into session_live (session_id, replica, version, fields) select $1, $2, $3, $4 \
         where exists (select 1 from sessions where id = $1) \
         on conflict (session_id) do update set replica = excluded.replica, version = excluded.version, \
         fields = excluded.fields, written_at = now()",
    )
    .bind(session)
    .bind(replica)
    .bind(version)
    .bind(serde_json::to_value(fields).expect("live fields serialize"))
    .execute(db)
    .await?;
    Ok(())
}

/// Clears what `replica` stored of the session's live fields (ADR 38) as it dropped its live state, unless it has
/// stored more since `version`.
pub async fn clear_live(
    db: &PgPool,
    session: Uuid,
    replica: Option<Uuid>,
    version: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "delete from session_live where session_id = $1 and replica is not distinct from $2 and version <= $3",
    )
    .bind(session)
    .bind(replica)
    .bind(version)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn parked_sessions(db: &PgPool) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where phase = 'parked'"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

pub async fn get_session(
    db: impl sqlx::PgExecutor<'_>,
    id: Uuid,
) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// A session, if it belongs to `owner`.
pub async fn owned_session(db: &PgPool, id: Uuid, owner: &str) -> sqlx::Result<Option<SessionRow>> {
    Ok(get_session(db, id).await?.filter(|s| s.owner == owner))
}

pub async fn set_phase(db: &PgPool, id: Uuid, phase: Phase) -> sqlx::Result<Option<SessionRow>> {
    set_phase_on(db, id, phase).await
}

/// [`set_phase`] by the session's owner, under the lease `fence` (ADR 38): it does nothing if that isn't current.
/// No fence writes it whoever owns the session.
pub async fn set_phase_fenced(
    db: &PgPool,
    id: Uuid,
    phase: Phase,
    fence: Option<crate::owners::Fence>,
) -> sqlx::Result<crate::owners::Fenced<Option<SessionRow>>> {
    let Some(fence) = fence else {
        return Ok(crate::owners::Fenced::Written(
            set_phase(db, id, phase).await?,
        ));
    };
    let mut tx = db.begin().await?;
    if !crate::owners::hold(&mut tx, id, fence).await? {
        return Ok(crate::owners::Fenced::Stale);
    }
    let row = set_phase_on(&mut *tx, id, phase).await?;
    tx.commit().await?;
    Ok(crate::owners::Fenced::Written(row))
}

async fn set_phase_on<'c>(
    db: impl sqlx::PgExecutor<'c>,
    id: Uuid,
    phase: Phase,
) -> sqlx::Result<Option<SessionRow>> {
    let stopped = phase == Phase::Stopped;
    sqlx::query_as(AssertSqlSafe(format!(
        "update sessions set phase = $2, updated_at = now(), stopped_at = case when $3 then coalesce(stopped_at, now()) else stopped_at end, \
         settled_at = case when $2 = 'parked' then settled_at end, \
         last_settled_at = case when $2 = 'parked' and settled_at is not null then settled_at else last_settled_at end, \
         archive_quiet_at = case when $2 in ('working', 'waiting') then null else archive_quiet_at end \
         where id = $1 and (phase <> 'stopped' or $3) returning {SESSION_COLUMNS}"
    )))
    .bind(id)
    .bind(phase.as_str())
    .bind(stopped)
    .fetch_optional(db)
    .await
}

/// Says what the pod is doing while the agent starts.
pub async fn set_agent_status(db: &PgPool, id: Uuid, status: &str) -> sqlx::Result<()> {
    sqlx::query("update sessions set agent_status = $2 where id = $1")
        .bind(id)
        .bind(status)
        .execute(db)
        .await?;
    Ok(())
}

/// Records why the agent failed; returns whether that's news, rather than the failure it had last time.
pub async fn set_agent_error(db: &PgPool, id: Uuid, error: &str) -> sqlx::Result<bool> {
    let (news,): (bool,) = sqlx::query_as(
        "update sessions s set agent_status = null, agent_error = $2 from sessions old \
         where s.id = $1 and old.id = s.id returning old.agent_error is distinct from $2",
    )
    .bind(id)
    .bind(error)
    .fetch_one(db)
    .await?;
    Ok(news)
}

/// Keeps why the repository's tools weren't installed as the pod started, or that they were (`None`); returns the
/// problem it had before.
pub async fn set_tools_problem(
    db: &PgPool,
    id: Uuid,
    problem: Option<&str>,
) -> sqlx::Result<Option<String>> {
    let (before,): (Option<String>,) = sqlx::query_as(
        "update sessions s set tools_problem = $2 from sessions old \
         where s.id = $1 and old.id = s.id returning old.tools_problem",
    )
    .bind(id)
    .bind(problem)
    .fetch_one(db)
    .await?;
    Ok(before)
}

/// The agent is ready: what it was doing and why it failed before no longer apply.
pub async fn clear_agent_status(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set agent_status = null, agent_error = null where id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Sets the agent adapter's automatic title, unless the person chose one or the agent named the session itself; returns
/// whether it changed.
pub async fn set_auto_title(db: &PgPool, id: Uuid, title: &str) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update sessions set title = $2, updated_at = now() \
         where id = $1 and not custom_title and not agent_named and title <> $2",
    )
    .bind(id)
    .bind(title)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Sets the title the user chose: neither the agent's adapter nor the agent itself changes it after this.
pub async fn set_custom_title(db: &PgPool, id: Uuid, title: &str) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set title = $2, custom_title = true, updated_at = now() where id = $1",
    )
    .bind(id)
    .bind(title)
    .execute(db)
    .await
    .map(|_| ())
}

/// Keeps the state of the session's checkouts its supervisor reported (ADR 25), taken at `taken_at`, unless it has
/// one taken later: reports taken one after the other may arrive, or be handled, the other way round. Says whether it
/// kept it.
pub async fn set_checkouts(
    db: &PgPool,
    id: Uuid,
    checkouts: &[Checkout],
    complete: bool,
    last: bool,
    taken_at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update sessions set checkouts = $2, checkouts_complete = $3, checkouts_seen_at = $4, \
         checkouts_final = $5 and (checkouts_running_since is null or $4 > checkouts_running_since) \
         where id = $1 and (checkouts_seen_at is null or checkouts_seen_at < $4)",
    )
    .bind(id)
    .bind(serde_json::to_value(checkouts).unwrap_or_default())
    .bind(complete)
    .bind(taken_at)
    .bind(last)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// A pod of the session is running again: its last report no longer shows the workspace as it's left, and no report
/// taken before now, arriving late, counts as final either.
pub async fn unfinal_checkouts(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set checkouts_final = false, checkouts_running_since = now() where id = $1",
    )
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// Whether a checkout report, a jsonb list of [`Checkout`]s, has work not pushed in it: as
/// [`Checkout::has_unpushed_work`] says.
const HAS_UNPUSHED_WORK: &str = "exists (select 1 from jsonb_array_elements(checkouts) c \
     where (c->>'uncommitted')::boolean or (c->>'unpushed')::int > 0 \
       or jsonb_array_length(coalesce(c->'branches', '[]')) > 0 \
       or coalesce((c->>'stashes')::int, 0) > 0)";

/// Which parked sessions are to be archived (ADR 25), with `$1` the time they have to have been quiet since (null
/// when archiving by time is off): one whose archiving began and didn't finish, one the owner asked to have archived,
/// and one held by none of [`ARCHIVE_HOLDS`]. Not deleted ones, nor archived already.
fn archive_due() -> String {
    let free = ARCHIVE_HOLDS
        .iter()
        .map(|(_, held)| format!("({}) is false", held()))
        .collect::<Vec<_>>()
        .join(" and ");
    format!(
        "phase = 'parked' and archived_at is null and deleted_at is null and purged_at is null \
         and (archive_started_at is not null or archive_requested_at is not null or ({free}))"
    )
}

/// A condition on a session's row, as SQL.
type Condition = fn() -> String;

/// What holds a parked session from being archived by time, in the order [`session_storage`] names a session's hold
/// by, each with the condition that holds it, `$1` as in [`archive_due`]. A session is free of a hold only where its
/// condition is false, so a null holds it. Pinned; no final checkout report (one whose supervisor never reported may
/// have work no report has shown, until a check takes one ([`due_for_archive_check`]), whose wake doesn't count as it
/// being active); work not pushed; an open wait (#72); an `ask_user` question open, whose answer wakes it; not quiet
/// since `$1`, its quiet counting from when its last wait ended.
const ARCHIVE_HOLDS: [(&str, Condition); 8] = [
    ("pinned", || "pinned".to_owned()),
    ("never_reported", || "checkouts is null".to_owned()),
    ("incomplete", || "not checkouts_complete".to_owned()),
    ("not_final", || "not checkouts_final".to_owned()),
    ("unpushed", || HAS_UNPUSHED_WORK.to_owned()),
    ("waiting", || WAITING.to_owned()),
    ("question", || QUESTION_OPEN.to_owned()),
    ("quiet", || format!("not ({QUIET_SINCE} <= $1)")),
];

/// What a session's volume holds, as last reported, and why it's still there: one row per phase and hold, with the
/// sessions in it and their volumes' provisioned and used bytes (none for those without a disk report, counted
/// apart). Every session whose volume isn't gone (archived, removed or purged). Its hold is `deleted` for a deleted
/// one waiting to be purged, `none` for one that isn't parked, `archiving` for one whose archiving began or was
/// asked for, the first of [`ARCHIVE_HOLDS`] that holds a parked one, with `$1` as in [`archive_due`], or `due`.
pub async fn session_storage(
    db: &PgPool,
    quiet_since: Option<DateTime<Utc>>,
) -> sqlx::Result<Vec<SessionStorage>> {
    let holds: String = ARCHIVE_HOLDS
        .iter()
        .map(|(name, held)| format!("when ({}) is not false then '{name}' ", held()))
        .collect();
    sqlx::query_as(AssertSqlSafe(format!(
        "select phase, hold, count(*) as sessions, count(disk_size) as reported, \
           coalesce(sum(disk_size), 0)::bigint as disk_size, coalesce(sum(disk_used), 0)::bigint as disk_used \
         from (select phase, disk_size, disk_used, case \
             when deleted_at is not null then 'deleted' \
             when phase <> 'parked' then 'none' \
             when archive_started_at is not null or archive_requested_at is not null then 'archiving' \
             {holds}else 'due' end as hold \
           from sessions where archived_at is null and volume_removed_at is null and purged_at is null) s \
         group by phase, hold order by phase, hold"
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
}

/// A group of sessions' volumes ([`session_storage`]).
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct SessionStorage {
    pub phase: String,
    pub hold: String,
    pub sessions: i64,
    /// How many of them have a disk report.
    pub reported: i64,
    pub disk_size: i64,
    pub disk_used: i64,
}

/// Whether the session has a wait open (#72).
pub(crate) const WAITING: &str = "exists (select 1 from session_waits w where w.session_id = sessions.id and w.ended_at is null)";

/// Whether one of the session's `ask_user` questions waits for the user's answer.
const QUESTION_OPEN: &str =
    "exists (select 1 from session_questions q where q.session_id = sessions.id)";

/// When a parked session went quiet, for archiving: its last activity, or its last wait ending (#72), whichever is later.
const QUIET_SINCE: &str = "greatest(coalesce(archive_quiet_at, active_at), \
     (select max(w.ended_at) from session_waits w where w.session_id = sessions.id))";

/// Whether the session's last checkout report read every checkout and was taken as its pod stopped.
const FINAL_REPORT: &str = "checkouts is not null and checkouts_complete and checkouts_final";

/// The parked sessions that would be archived by time but for a final checkout report (ADR 25), quiet since `$1`, the
/// longest quiet first: from before the report was taken as the pod stops, or whose last one couldn't read every
/// checkout. Each is checked once: woken, without a turn, and parked again, which takes one. Not one held after its
/// autopilot run (ADR 32), which would take the news waiting for it in a turn.
pub async fn due_for_archive_check(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where phase = 'parked' and archived_at is null \
           and archive_started_at is null and archive_requested_at is null and deleted_at is null \
           and purged_at is null and not pinned and {QUIET_SINCE} <= $1 and archive_checked_at is null \
           and not ({FINAL_REPORT}) and not {WAITING} and not {QUESTION_OPEN} and not {} order by active_at",
        HELD
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The parked sessions quiet since `$1` that archiving by time holds back: not pinned, nor archived, asked to be or
/// being, so the hold is one the owner didn't choose ([`ArchiveHold::reasons`] says what it is).
pub async fn held_from_archive(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<ArchiveHold>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select id, checkouts, checkouts_complete, checkouts_final, archive_checked_at is not null as checked, \
           {WAITING} as waiting, {QUESTION_OPEN} as question, {HELD} as held_by_run from sessions where phase = 'parked' \
           and archived_at is null and archive_started_at is null and archive_requested_at is null \
           and deleted_at is null and purged_at is null and not pinned and {QUIET_SINCE} <= $1 \
           and not ({FINAL_REPORT} and not {HAS_UNPUSHED_WORK} and not {WAITING} and not {QUESTION_OPEN}) \
           order by active_at"
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
}

/// A parked session that archiving by time holds back ([`held_from_archive`]).
#[derive(Debug, Clone, FromRow)]
pub struct ArchiveHold {
    pub id: Uuid,
    checkouts: Option<Value>,
    checkouts_complete: bool,
    checkouts_final: bool,
    /// Whether it was woken once to take a final checkout report ([`begin_archive_check`]).
    checked: bool,
    waiting: bool,
    /// Whether it has an `ask_user` question open, which also keeps it from being checked.
    question: bool,
    /// Whether it's held after its autopilot run (ADR 32), which keeps it from being checked.
    held_by_run: bool,
}

/// Why archiving by time holds a parked session back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldReason {
    /// It has no final checkout report though it was checked for one: this part of it is missing.
    NoFinalReport(MissingReport),
    /// Its last report shows work not pushed, in the checkouts at these paths.
    Unpushed(Vec<String>),
    /// It has a wait open (#72).
    Waiting,
    /// It has no final checkout report and is held after its autopilot run, which keeps it from being checked.
    HeldAfterRun,
    /// It has an `ask_user` question open, whose answer wakes it.
    Question,
}

/// Which part of a final checkout report a session lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReport {
    /// Its supervisor never reported.
    NeverReported,
    /// Its last report couldn't read every checkout.
    Incomplete,
    /// Its last report wasn't taken as its pod stopped.
    NotFinal,
}

impl MissingReport {
    pub fn as_str(self) -> &'static str {
        match self {
            MissingReport::NeverReported => "never reported",
            MissingReport::Incomplete => "incomplete",
            MissingReport::NotFinal => "not final",
        }
    }
}

impl HoldReason {
    /// The kind of hold, the same whatever its details.
    pub fn kind(&self) -> &'static str {
        match self {
            HoldReason::NoFinalReport(_) => "no_final_report",
            HoldReason::Unpushed(_) => "unpushed_work",
            HoldReason::Waiting => "open_wait",
            HoldReason::HeldAfterRun => "held_after_autopilot_run",
            HoldReason::Question => "question",
        }
    }
}

impl ArchiveHold {
    /// What holds it back. One without a final report that's still to be checked for one has no reason for that
    /// yet: the check decides it.
    pub fn reasons(&self) -> Vec<HoldReason> {
        let mut reasons = Vec::new();
        let missing = if self.checkouts.is_none() {
            Some(MissingReport::NeverReported)
        } else if !self.checkouts_complete {
            Some(MissingReport::Incomplete)
        } else if !self.checkouts_final {
            Some(MissingReport::NotFinal)
        } else {
            None
        };
        if let Some(missing) = missing {
            if self.checked {
                reasons.push(HoldReason::NoFinalReport(missing));
            } else if self.held_by_run {
                reasons.push(HoldReason::HeldAfterRun);
            }
        }
        let unpushed: Vec<String> = self
            .checkouts
            .clone()
            .and_then(|c| serde_json::from_value::<Vec<Checkout>>(c).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(Checkout::has_unpushed_work)
            .map(|c| c.path)
            .collect();
        if !unpushed.is_empty() {
            reasons.push(HoldReason::Unpushed(unpushed));
        }
        if self.waiting {
            reasons.push(HoldReason::Waiting);
        }
        if self.question {
            reasons.push(HoldReason::Question);
        }
        reasons
    }
}

/// Notes that a parked session is woken to check it for archiving: once, and its quiet counts from before this.
pub async fn begin_archive_check(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set archive_checked_at = now(), archive_quiet_at = active_at where id = $1",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// Whether a session woken since `since` to check it for archiving is still up for it.
pub async fn archive_check_running(db: &PgPool, since: DateTime<Utc>) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from sessions where archive_checked_at > $1 and archive_quiet_at is not null \
         and phase <> 'parked')",
    )
    .bind(since)
    .fetch_one(db)
    .await
}

/// The sessions woken to check them for archiving that are idle, with nothing but the check having happened: to park
/// again.
pub async fn checked_for_archive(db: &PgPool) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where archive_quiet_at is not null and phase = 'idle'"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Something other than a check for archiving woke the session: its quiet counts from its activity again.
pub async fn end_archive_quiet(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set archive_quiet_at = null where id = $1 and archive_quiet_at is not null",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// The parked sessions to archive ([`archive_due`]).
pub async fn due_for_archive(
    db: &PgPool,
    quiet_since: Option<DateTime<Utc>>,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where {} and ($2::uuid is null or id = $2)",
        archive_due()
    )))
    .bind(quiet_since)
    .bind(only)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Notes that archiving a session begins, if it's still due for it ([`archive_due`], decided on the row as it is now,
/// so a pin or a report of unpushed work that came in since it was listed holds it back), and says whether it is. From
/// here it's finished whatever fails, by the next sweep or before the session is placed again.
pub async fn begin_archive(
    db: &PgPool,
    id: Uuid,
    quiet_since: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    let result = sqlx::query(AssertSqlSafe(format!(
        "update sessions set archive_started_at = coalesce(archive_started_at, now()) where id = $2 and {}",
        archive_due()
    )))
    .bind(quiet_since)
    .bind(id)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The owner asks for a parked session to be archived, which happens once its pod is gone.
pub async fn request_archive(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set archive_requested_at = coalesce(archive_requested_at, now()) \
         where id = $1 and archived_at is null",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// Records that a parked session was archived: what was released with its volume is gone, and what it used goes with
/// it, its preview logins with it. Waking it clears this ([`set_unarchived`]).
pub async fn set_archived(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    end_previews(&mut tx, id).await?;
    sqlx::query(
        "update sessions set archived_at = now(), archive_requested_at = null, archive_started_at = null, \
         released_at = coalesce(released_at, now()), disk_used = null, disk_size = null, disk_seen_at = null, \
         checkouts = null, checkouts_complete = false, checkouts_final = false, checkouts_seen_at = null, status = null, status_at = null, updated_at = now() where id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// A session placed again after its archive, or before an archive it was asked for, is an ordinary one again.
pub async fn set_unarchived(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    // Archiving revoked its public links (ADR 34); one a release without them archived past is revoked here, before
    // waking would make it serve again.
    sqlx::query(
        "update publications set revoked_at = now() where session_id = $1 and revoked_at is null \
         and exists (select 1 from sessions where id = $1 and archived_at is not null)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update sessions set archived_at = null, archive_requested_at = null, archive_started_at = null \
         where id = $1 \
         and (archived_at is not null or archive_requested_at is not null or archive_started_at is not null)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Notes that the session's agent is being nudged to push the work of its checkouts in the state `nudged` stands for,
/// unless it was nudged for that state already. Gives what it was nudged for before, to put back if the nudge isn't
/// sent; `None` when it was nudged for this state already.
pub async fn claim_checkouts_nudge(
    db: &PgPool,
    id: Uuid,
    nudged: &str,
) -> sqlx::Result<Option<Option<String>>> {
    let before: Option<(Option<String>,)> = sqlx::query_as(
        "update sessions s set checkouts_nudged = $2 from sessions o \
         where s.id = $1 and o.id = $1 and s.checkouts_nudged is distinct from $2 \
         returning o.checkouts_nudged",
    )
    .bind(id)
    .bind(nudged)
    .fetch_optional(db)
    .await?;
    Ok(before.map(|(before,)| before))
}

/// Puts back what the session's agent was nudged for before a nudge for `nudged` that wasn't sent, unless another
/// nudge was noted since.
pub async fn unclaim_checkouts_nudge(
    db: &PgPool,
    id: Uuid,
    nudged: &str,
    before: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("update sessions set checkouts_nudged = $3 where id = $1 and checkouts_nudged = $2")
        .bind(id)
        .bind(nudged)
        .bind(before)
        .execute(db)
        .await
        .map(|_| ())
}

/// Pins or unpins a session (ADR 25).
pub async fn set_pinned(db: &PgPool, id: Uuid, pinned: bool) -> sqlx::Result<()> {
    sqlx::query("update sessions set pinned = $2, updated_at = now() where id = $1")
        .bind(id)
        .bind(pinned)
        .execute(db)
        .await
        .map(|_| ())
}

/// Sets the title the agent named its session with (`name_session`), unless the person chose one; returns whether the
/// session took it.
pub async fn set_agent_title(db: &PgPool, id: Uuid, title: &str) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update sessions set title = $2, agent_named = true, updated_at = now() where id = $1 and not custom_title",
    )
    .bind(id)
    .bind(title)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn set_agent_session(
    db: &PgPool,
    id: Uuid,
    agent_session_id: &str,
    agent_state: &Value,
) -> sqlx::Result<()> {
    sqlx::query("update sessions set agent_session_id = $2, agent_state = $3 where id = $1")
        .bind(id)
        .bind(agent_session_id)
        .bind(agent_state)
        .execute(db)
        .await
        .map(|_| ())
}

/// [`save_queue`] by the session's owner, under the lease `fence` (ADR 38): it does nothing if that isn't current.
/// No fence writes it whoever owns the session.
pub async fn save_queue_fenced(
    db: &PgPool,
    id: Uuid,
    queue: &[Value],
    fence: Option<crate::owners::Fence>,
) -> sqlx::Result<crate::owners::Fenced<()>> {
    let Some(fence) = fence else {
        return save_queue(db, id, queue)
            .await
            .map(crate::owners::Fenced::Written);
    };
    let mut tx = db.begin().await?;
    if !crate::owners::hold(&mut tx, id, fence).await? {
        return Ok(crate::owners::Fenced::Stale);
    }
    save_queue(&mut *tx, id, queue).await?;
    tx.commit().await?;
    Ok(crate::owners::Fenced::Written(()))
}

/// Replaces a session's kept queue (#39); an empty one is removed.
pub async fn save_queue<'c>(
    db: impl sqlx::PgExecutor<'c>,
    id: Uuid,
    queue: &[Value],
) -> sqlx::Result<()> {
    if queue.is_empty() {
        sqlx::query("delete from session_queues where session_id = $1")
            .bind(id)
            .execute(db)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "insert into session_queues (session_id, messages) values ($1, $2) \
         on conflict (session_id) do update set messages = excluded.messages, updated_at = now()",
    )
    .bind(id)
    .bind(Value::from(queue.to_vec()))
    .execute(db)
    .await
    .map(|_| ())
}

/// Keeps how much of the session's workspace volume is used, and its size, as its supervisor says (#455).
pub async fn set_disk(db: &PgPool, id: Uuid, used: u64, size: u64) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set disk_used = $2, disk_size = $3, disk_seen_at = now() where id = $1",
    )
    .bind(id)
    .bind(i64::try_from(used).unwrap_or(i64::MAX))
    .bind(i64::try_from(size).unwrap_or(i64::MAX))
    .execute(db)
    .await
    .map(|_| ())
}

/// Keeps how full the session's context is, as its agent said at `at` (#508); says whether that changed what was kept. A
/// report from before the one kept changes nothing, so one that was slow to get here can't undo a newer one.
pub async fn set_context(
    db: &PgPool,
    id: Uuid,
    used: u64,
    size: u64,
    at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let (used, size) = (
        i64::try_from(used).unwrap_or(i64::MAX),
        i64::try_from(size).unwrap_or(i64::MAX),
    );
    let mut tx = db.begin().await?;
    type Kept = (Option<i64>, Option<i64>, Option<DateTime<Utc>>);
    let kept: Option<Kept> = sqlx::query_as(
        "select context_used, context_size, context_seen_at from sessions where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((kept_used, kept_size, seen_at)) = kept else {
        return Ok(false);
    };
    if seen_at.is_some_and(|seen_at| seen_at > at) {
        return Ok(false);
    }
    sqlx::query(
        "update sessions set context_used = $2, context_size = $3, context_seen_at = $4 where id = $1",
    )
    .bind(id)
    .bind(used)
    .bind(size)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((kept_used, kept_size) != (Some(used), Some(size)))
}

/// Whether the session has been told its workspace volume is full and can't grow any more (#479).
pub async fn disk_full_told(db: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    let told: Option<bool> =
        sqlx::query_scalar("select disk_full_told from sessions where id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(told.unwrap_or(false))
}

/// Records whether the session has been told its workspace volume can't grow any more (#479).
pub async fn set_disk_full_told(db: &PgPool, id: Uuid, told: bool) -> sqlx::Result<()> {
    sqlx::query("update sessions set disk_full_told = $2 where id = $1")
        .bind(id)
        .bind(told)
        .execute(db)
        .await
        .map(|_| ())
}

/// Records whether the session's pod-side objects are removed (`true`) or it has been placed again (`false`). Removed
/// is recorded only of a parked or stopped session: one woken meanwhile has them back.
pub async fn set_released(db: &PgPool, id: Uuid, released: bool) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set released_at = case when $2 then coalesce(released_at, now()) end where id = $1 \
         and (not $2 or phase in ('parked', 'stopped'))",
    )
    .bind(id)
    .bind(released)
    .execute(db)
    .await
    .map(|_| ())
}

/// Sessions whose pod-side objects (egress policy, keys) are still there though they have no use for them: parked
/// ones, which only need them back when they wake, and stopped ones, which never start again. Not deleted ones,
/// which the purge removes, nor any purged.
pub async fn unreleased(db: &PgPool, only: Option<Uuid>) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where phase in ('parked', 'stopped') and released_at is null \
         and deleted_at is null and purged_at is null and volume_removed_at is null \
         and ($1::uuid is null or id = $1)"
    )))
    .bind(only)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Of `ids`, the parked and stopped sessions whose volumes are still there, each with whether its egress was released
/// (`released_at`): what reconciling checks the cluster's objects of against (#71).
pub async fn not_acting(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<(Uuid, bool)>> {
    sqlx::query_as(
        "select id, released_at is not null from sessions where id = any($1) and phase in ('parked', 'stopped') \
         and purged_at is null and volume_removed_at is null",
    )
    .bind(ids)
    .fetch_all(db)
    .await
}

/// Claims stopped sessions, stopped longer than `age` ago, whose volumes the user doesn't keep, for their volumes'
/// removal, and any claimed before whose removal hasn't finished. Their transcripts and proposals stay in the
/// database; the claim is kept apart from a deleted session's purge, so such a session can still be deleted and
/// restored.
pub async fn claim_stopped_purges(
    db: &PgPool,
    age: chrono::Duration,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<SessionRow>> {
    let known = known_session();
    sqlx::query_as(AssertSqlSafe(format!(
        "update sessions set volume_removal_started_at = coalesce(volume_removal_started_at, now()) \
         where phase = 'stopped' and (stopped_at < $1 or volume_removal_started_at is not null) and not volume_kept \
         and volume_removed_at is null and deleted_at is null and purged_at is null \
         and ($2::uuid is null or id = $2) \
         and {known} \
         returning {SESSION_COLUMNS}"
    )))
    .bind(Utc::now() - age)
    .bind(only)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Records that a stopped session's volume was removed, and forgets its disk use, in one update.
pub async fn finish_volume_removal(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set volume_removed_at = now(), disk_used = null, disk_size = null, disk_seen_at = null \
         where id = $1",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// Keeps a stopped session's volume, or lets it go to be removed a week after the session stopped. Says whether it
/// did: not once the volume's removal has been claimed (`claim_stopped_purges`), when keeping it would be a promise the
/// removal under way breaks.
pub async fn set_volume_kept(db: &PgPool, id: Uuid, kept: bool) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update sessions set volume_kept = $2 where id = $1 and volume_removal_started_at is null \
         and volume_removed_at is null and purged_at is null",
    )
    .bind(id)
    .bind(kept)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Records that the session's workspace volume is a copy of `from`'s (#478), so that it's placed as a clone of it and
/// its supervisor is told to take the copy over.
pub async fn set_workspace_copied_from(db: &PgPool, id: Uuid, from: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set workspace_copied_from = $2 where id = $1")
        .bind(id)
        .bind(from)
        .execute(db)
        .await
        .map(|_| ())
}

/// Gives up on a copied workspace (#478): the copy is forgotten, and the session starts waiting for what the copy
/// left to be removed — one update, so a removal or a placement that fails after it is still found by the next sweep.
pub async fn drop_workspace_copy(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set workspace_copied_from = null, workspace_copy_stage = 'dropping' where id = $1",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// What the copy left is gone, so the session moves on to being placed fresh (#478). Recorded before the placement,
/// so a placement that fails, or a runtime that restarts during it, is retried without removing anything again.
pub async fn begin_workspace_placing(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set workspace_copy_stage = 'placing' where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// The session has been placed fresh, so it's done with a copy that was given up on (#478).
pub async fn finish_workspace_fresh(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set workspace_copy_stage = null where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// The sessions whose workspace copy was given up on and where that stands (#478), for a sweep to carry each on
/// until the session is placed fresh.
pub async fn copies_awaiting_fresh(
    db: &PgPool,
    only: Option<Uuid>,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as(
        "select id, workspace_copy_stage from sessions where workspace_copy_stage is not null \
         and deleted_at is null and ($1::uuid is null or id = $1) order by created_at",
    )
    .bind(only)
    .fetch_all(db)
    .await
}

/// Forgets that the session's workspace was copied (#478): the copy has been taken over, or it was never made, and
/// nothing of it is left to undo.
pub async fn clear_workspace_copied_from(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set workspace_copied_from = null where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// The sessions whose workspace was placed as a copy of another's, for a sweep to check that it provisioned: their
/// id and the session each was copied from (#478).
pub async fn copied_workspaces(db: &PgPool, only: Option<Uuid>) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select id, workspace_copied_from from sessions where workspace_copied_from is not null \
         and deleted_at is null and ($1::uuid is null or id = $1)",
    )
    .bind(only)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// The sessions with these ids, whoever owns them and whatever became of them.
/// Read strictly, unlike other lists: a session left out would make its volume look like nobody's.
pub async fn sessions_by_id(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where id = any($1)"
    )))
    .bind(ids)
    .fetch_all(db)
    .await
}

/// Of `ids`, the sessions the database knows, and of those the ones it has purged: whose objects may go.
pub async fn known_sessions(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<(Vec<Uuid>, Vec<Uuid>)> {
    let rows: Vec<(Uuid, bool)> =
        sqlx::query_as(
            "select id, purged_at is not null or volume_removed_at is not null from sessions where id = any($1)",
        )
            .bind(ids)
            .fetch_all(db)
            .await?;
    let purged = rows.iter().filter(|(_, p)| *p).map(|(id, _)| *id).collect();
    Ok((rows.into_iter().map(|(id, _)| id).collect(), purged))
}

/// Records that the session's agent was asked to move off `image`, the one its pod runs (#416).
pub async fn set_image_nudged(db: &PgPool, id: Uuid, image: &str) -> sqlx::Result<()> {
    sqlx::query("update sessions set image_nudged = $2 where id = $1")
        .bind(id)
        .bind(image)
        .execute(db)
        .await
        .map(|_| ())
}

/// Sets when the session, waiting for its usage limit, carries on; none when it isn't waiting. A wait set or moved
/// (e.g. by a quota update) for an autopilot run's digest session is recorded on its run in the same statement, so
/// one moved to before the run's end is held at the end as any digest the reset carried on before it (ADR 32).
pub async fn set_limited_until(
    db: &PgPool,
    id: Uuid,
    until: Option<DateTime<Utc>>,
) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with digest as ( \
           update autopilot_runs set digest_limited_until = $2 \
           where digest_session = $1 and $2::timestamptz is not null) \
         update sessions set limited_until = $2 where id = $1 returning {SESSION_COLUMNS}"
    )))
    .bind(id)
    .bind(until)
    .fetch_optional(db)
    .await
}

/// Ends a session's wait for its usage limit at `at`, and in the same transaction the wait of a review round it works
/// on as a reviewer, so no restart can come between the two and count its downtime as waiting.
pub async fn end_limit(
    db: &PgPool,
    id: Uuid,
    at: DateTime<Utc>,
) -> sqlx::Result<Option<SessionRow>> {
    let mut tx = db.begin().await?;
    let row = sqlx::query_as(AssertSqlSafe(format!(
        "update sessions set limited_until = null where id = $1 returning {SESSION_COLUMNS}"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        "update reviews r set paused_seconds = r.paused_seconds + greatest(0, extract(epoch from $2 - r.paused_since))::bigint, \
         paused_since = null from proposals p \
         where p.review_session_id = $1 and r.proposal_id = p.id and r.paused_since is not null",
    )
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// The sessions waiting for their usage limit, and when they carry on.
pub async fn limited_sessions(db: &PgPool) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>> {
    sqlx::query_as(
        "select id, limited_until from sessions where limited_until is not null and phase <> 'stopped' and deleted_at is null",
    )
    .fetch_all(db)
    .await
}

/// Every kept queue, oldest change first.
pub async fn queues(db: &PgPool) -> sqlx::Result<Vec<(Uuid, Vec<Value>)>> {
    let rows: Vec<(Uuid, Value)> =
        sqlx::query_as("select session_id, messages from session_queues order by updated_at")
            .fetch_all(db)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, messages)| (id, messages.as_array().cloned().unwrap_or_default()))
        .collect())
}

/// Session `id`'s kept queue; empty when it has none.
pub async fn queue_of(db: &PgPool, id: Uuid) -> sqlx::Result<Vec<Value>> {
    let messages: Option<Value> =
        sqlx::query_scalar("select messages from session_queues where session_id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(messages
        .and_then(|m| m.as_array().cloned())
        .unwrap_or_default())
}

/// Keeps questions the session's agent asked with `ask_user`, until they're answered (#39).
pub async fn save_question(
    db: &PgPool,
    id: Uuid,
    question: Uuid,
    questions: &Value,
) -> sqlx::Result<()> {
    sqlx::query("insert into session_questions (id, session_id, questions) values ($1, $2, $3)")
        .bind(question)
        .bind(id)
        .bind(questions)
        .execute(db)
        .await
        .map(|_| ())
}

/// Forgets an answered question, giving when it was asked, if it was still kept.
pub async fn forget_question(db: &PgPool, question: Uuid) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar("delete from session_questions where id = $1 returning created_at")
        .bind(question)
        .fetch_optional(db)
        .await
}

/// Every kept question, `(session, question, questions)`, oldest first.
pub async fn questions(db: &PgPool) -> sqlx::Result<Vec<(Uuid, Uuid, Value)>> {
    sqlx::query_as(
        "select session_id, id, questions from session_questions order by created_at, id",
    )
    .fetch_all(db)
    .await
}

/// Session `id`'s kept questions, `(question, questions)`, oldest first.
pub async fn questions_of(db: &PgPool, id: Uuid) -> sqlx::Result<Vec<(Uuid, Value)>> {
    sqlx::query_as(
        "select id, questions from session_questions where session_id = $1 order by created_at, id",
    )
    .bind(id)
    .fetch_all(db)
    .await
}

/// The images sent with the session's first message, as ACP image blocks.
pub async fn set_pending_images(db: &PgPool, id: Uuid, images: &[Value]) -> sqlx::Result<()> {
    sqlx::query("update sessions set pending_images = $2 where id = $1")
        .bind(id)
        .bind(Value::from(images))
        .execute(db)
        .await
        .map(|_| ())
}

/// The session's first message as prompt blocks (its text, then its images), until a turn has started with it.
pub async fn pending_prompt(db: &PgPool, id: Uuid) -> sqlx::Result<Option<Vec<Value>>> {
    let row: Option<(Option<String>, Option<Value>)> =
        sqlx::query_as("select pending_prompt, pending_images from sessions where id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(text, images)| Some(prompt_blocks(&text?, images))))
}

/// A first message's blocks: its text, unless there's none, then its images.
pub fn prompt_blocks(text: &str, images: Option<Value>) -> Vec<Value> {
    let text = (!text.is_empty()).then(|| serde_json::json!({"type": "text", "text": text}));
    let images = match images {
        Some(Value::Array(images)) => images,
        _ => Vec::new(),
    };
    text.into_iter().chain(images).collect()
}

pub async fn clear_pending_prompt(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("update sessions set pending_prompt = null, pending_images = null where id = $1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// Appends to the session's event log; returns the event's sequence number and when it was recorded.
pub async fn append_event(
    db: &PgPool,
    id: Uuid,
    payload: &Value,
) -> sqlx::Result<(i64, DateTime<Utc>)> {
    match append_event_fenced(db, id, payload, None).await? {
        crate::owners::Fenced::Written(appended) => Ok(appended),
        crate::owners::Fenced::Stale => unreachable!("an unfenced write is never stale"),
    }
}

/// [`append_event`] by the session's owner, under the lease `fence` (ADR 38): it appends nothing if that isn't
/// current. No fence appends whoever owns the session.
pub async fn append_event_fenced(
    db: &PgPool,
    id: Uuid,
    payload: &Value,
    fence: Option<crate::owners::Fence>,
) -> sqlx::Result<crate::owners::Fenced<(i64, DateTime<Utc>)>> {
    // The event and its search index are stored together, so a stop between them can't leave the event unindexed.
    let mut tx = db.begin().await?;
    if let Some(fence) = fence
        && !crate::owners::hold(&mut tx, id, fence).await?
    {
        return Ok(crate::owners::Fenced::Stale);
    }
    crate::history::lock(&mut tx, id).await?;
    let previous = crate::history::previous_event(&mut *tx, id, i64::MAX).await?;
    let previous = previous.as_ref().map(|(seq, payload)| (*seq, payload));
    let (seq, at): (i64, DateTime<Utc>) = sqlx::query_as(
        "insert into session_events (session_id, payload) values ($1, $2) returning seq, created_at",
    )
    .bind(id)
    .bind(payload)
    .fetch_one(&mut *tx)
    .await?;
    // A chunk that carries on a message costs the log a row and nothing else: the session's row and the search index
    // are written once a message, at its start and end (#64).
    if previous.is_some_and(|(_, previous)| crate::history::continues(previous, payload)) {
        tx.commit().await?;
        return Ok(crate::owners::Fenced::Written((seq, at)));
    }
    let replied = previous.filter(|(_, p)| p["sessionUpdate"] == "agent_message_chunk");
    touch(
        &mut tx,
        id,
        if payload["sessionUpdate"] == "agent_message_chunk" {
            Some(seq)
        } else {
            replied.map(|(seq, _)| seq)
        },
    )
    .await?;
    // What's searched is derived from the log: an index that fails costs the event a place in search, not the event
    // its place in the log. The failure is kept to be tried again (`history::reconcile`).
    let mut indexing = sqlx::Acquire::begin(&mut *tx).await?;
    match crate::history::index(&mut indexing, id, seq, payload, previous).await {
        Ok(_) => indexing.commit().await?,
        Err(e) => {
            tracing::warn!(session = %id, seq, error = %e, "indexing an event for search; it will be tried again");
            indexing.rollback().await?;
            sqlx::query("insert into session_text_gaps (session_id, seq) values ($1, $2) on conflict do nothing")
                .bind(id)
                .bind(seq)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(crate::owners::Fenced::Written((seq, at)))
}

/// Notes on the session's row that its log moved: when, and where the agent's latest reply reaches if it moved.
async fn touch(db: &mut sqlx::PgConnection, id: Uuid, reply: Option<i64>) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set updated_at = now(), active_at = now(), reply_seq = coalesce($2, reply_seq) where id = $1",
    )
    .bind(id)
    .bind(reply)
    .execute(db)
    .await
    .map(|_| ())
}

/// Ends the message the session's log ends in, if it does, as the next event would: indexes it for search, and notes
/// it on the session's row. For when nothing follows it yet, at a turn's end.
pub async fn close_message(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    crate::history::lock(&mut tx, id).await?;
    let Some((last, payload)) = crate::history::previous_event(&mut *tx, id, i64::MAX).await?
    else {
        return Ok(());
    };
    if payload["sessionUpdate"] == "agent_message_chunk" {
        touch(&mut tx, id, Some(last)).await?;
    }
    let mut indexing = sqlx::Acquire::begin(&mut *tx).await?;
    match crate::history::close(&mut indexing, id).await {
        Ok(_) => indexing.commit().await?,
        Err(e) => {
            // The next event, or `history::reconcile` at the next start, indexes it.
            tracing::warn!(session = %id, seq = last, error = %e, "indexing a message for search");
            indexing.rollback().await?;
        }
    }
    tx.commit().await
}

/// The sequence number of the session's latest event; 0 when it has none.
pub async fn last_event(db: &PgPool, id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar("select coalesce(max(seq), 0) from session_events where session_id = $1")
        .bind(id)
        .fetch_one(db)
        .await
}

/// Whether the session has a user message with this id, as its UI gave it.
pub async fn has_message(db: &PgPool, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists(select 1 from session_events where session_id = $1 \
         and payload->>'sessionUpdate' = 'user_message_chunk' and payload->>'messageId' = $2)",
    )
    .bind(id)
    .bind(message_id.to_string())
    .fetch_one(db)
    .await
}

/// Notes that the user took the message with this id back out of the session's queue.
pub async fn remove_message(db: &PgPool, id: Uuid, message_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "insert into session_removed_messages (session_id, message_id) values ($1, $2) \
         on conflict do nothing",
    )
    .bind(id)
    .bind(message_id)
    .execute(db)
    .await
    .map(|_| ())
}

/// Whether the user took the message with this id back out of the session's queue.
pub async fn message_removed(db: &PgPool, id: Uuid, message_id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists(select 1 from session_removed_messages where session_id = $1 and message_id = $2)",
    )
    .bind(id)
    .bind(message_id)
    .fetch_one(db)
    .await
}

/// The text of the session's first message, e.g. a sub-session's task.
pub async fn first_message(db: &PgPool, id: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "select payload->'content'->>'text' from session_events where session_id = $1 \
         and payload->>'sessionUpdate' = 'user_message_chunk' order by seq limit 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map(Option::flatten)
}

/// Where each of the session's turns starts: a user message that isn't steered into a running turn, by the id it was
/// recorded under, with the sequence number and time of its first event. In order.
pub async fn turn_starts(db: &PgPool, id: Uuid) -> sqlx::Result<Vec<(i64, DateTime<Utc>, String)>> {
    sqlx::query_as(
        "select min(seq), min(created_at), payload->>'messageId' from session_events where session_id = $1 \
         and payload->>'sessionUpdate' = 'user_message_chunk' and payload->>'messageId' is not null \
         and coalesce(payload->'_meta'->'sloppod'->>'steering', 'false') <> 'true' \
         group by payload->>'messageId' order by 1",
    )
    .bind(id)
    .fetch_all(db)
    .await
}

/// The session's events from `from` on, and before `to` if given, with when each was recorded, in order.
pub async fn events_between(
    db: &PgPool,
    id: Uuid,
    from: i64,
    to: Option<i64>,
) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
    sqlx::query_as(
        "select seq, created_at, payload from session_events where session_id = $1 and seq >= $2 \
         and ($3::bigint is null or seq < $3) order by seq",
    )
    .bind(id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await
}

/// Up to `limit` of the session's latest events before `before`, in order, each with when it was recorded.
pub async fn events_before(
    db: &PgPool,
    id: Uuid,
    before: i64,
    limit: i64,
) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
    let rows = sqlx::query(
        "select seq, created_at, payload from (select seq, created_at, payload from session_events \
         where session_id = $1 and seq < $2 order by seq desc limit $3) latest order by seq",
    )
    .bind(id)
    .bind(before)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect())
}

/// Whether the session's log still holds the event with this sequence number: what a `session/load` resuming from a
/// UI's own place asks, since events below it may have been dropped (#449).
pub async fn has_event(db: &PgPool, id: Uuid, seq: i64) -> sqlx::Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "select seq from session_events where session_id = $1 and seq = $2",
    )
    .bind(id)
    .bind(seq)
    .fetch_optional(db)
    .await?
    .is_some())
}

/// Whether any of the session's events holds `text`: a clipboard card is kept nowhere but in the session's log (#53),
/// so this is how its id is known to be the session's.
pub async fn log_mentions(db: &PgPool, id: Uuid, text: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from session_events where session_id = $1 and strpos(payload::text, $2) > 0)",
    )
    .bind(id)
    .bind(text)
    .fetch_one(db)
    .await
}

/// Up to `limit` of the session's events after `after` and before `before`, oldest first, each with when it was
/// recorded.
pub async fn events_after(
    db: &PgPool,
    id: Uuid,
    after: i64,
    before: i64,
    limit: i64,
) -> sqlx::Result<Vec<(i64, DateTime<Utc>, Value)>> {
    sqlx::query_as(
        "select seq, created_at, payload from session_events where session_id = $1 and seq > $2 and seq < $3 \
         order by seq limit $4",
    )
    .bind(id)
    .bind(after)
    .bind(before)
    .bind(limit)
    .fetch_all(db)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct ProposalRow {
    pub id: Uuid,
    pub session_id: Uuid,
    pub kind: String,
    #[sqlx(try_from = "String")]
    pub status: ProposalStatus,
    pub payload: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decided_by: Option<String>,
    /// The session reviewing it, while it's in review (ADR 24).
    pub review_session_id: Option<Uuid>,
    /// What carrying it out waits on, while it does.
    pub progress: Option<Value>,
    /// Whether it waits for the user at a version no review covers (ADR 24).
    pub review_skipped: bool,
    /// Why it reached its owner without the review it was to have, until a round starts again.
    pub unreviewed: Option<String>,
}

impl ProposalRow {
    pub fn to_api(&self) -> Proposal {
        Proposal {
            id: self.id,
            session_id: self.session_id,
            kind: self.kind.clone(),
            status: self.status,
            payload: self.payload.clone(),
            result: self.result.clone(),
            error: self.error.clone(),
            reason: self.reason.clone(),
            created_at: self.created_at.to_rfc3339(),
            decided_at: self.decided_at.map(|d| d.to_rfc3339()),
            decided_by: self.decided_by.clone(),
            review_session_id: self.review_session_id,
            review_skipped: self.review_skipped,
            summary: None,
            version: Some(proposal_version(&self.payload)),
            progress: self
                .progress
                .clone()
                .and_then(|progress| serde_json::from_value(progress).ok()),
            unreviewed: self.unreviewed.clone(),
        }
    }
}

/// A digest of a proposal's payload: what an approval names to apply only to the proposal as its user saw it, since
/// an undecided one follows its branch.
pub fn proposal_version(payload: &Value) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(payload.to_string());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, FromRow)]
pub struct StandingApprovalRow {
    pub id: Uuid,
    pub kind: String,
    pub target: Option<String>,
    pub session_id: Option<Uuid>,
    pub edits: Value,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// Paths it leaves out: a change touching one waits for the owner.
    pub excluded_paths: Vec<String>,
}

impl StandingApprovalRow {
    pub fn to_api(&self) -> sloppod_protocol::api::StandingApproval {
        sloppod_protocol::api::StandingApproval {
            id: self.id,
            kind: self.kind.clone(),
            target: self.target.clone(),
            session_id: self.session_id,
            edits: self.edits.clone(),
            expires_at: self.expires_at.map(|d| d.to_rfc3339()),
            created_at: self.created_at.to_rfc3339(),
            excluded_paths: self.excluded_paths.clone(),
        }
    }
}

const STANDING_APPROVAL_COLUMNS: &str =
    "id, kind, target, session_id, edits, expires_at, created_at, excluded_paths";

/// The owner's standing approvals that are neither revoked nor expired.
pub async fn standing_approvals(
    db: &PgPool,
    owner: &str,
) -> sqlx::Result<Vec<StandingApprovalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {STANDING_APPROVAL_COLUMNS} from standing_approvals \
         where owner = $1 and revoked_at is null and (expires_at is null or expires_at > now()) order by created_at"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

/// A standing approval to make: what [`insert_standing_approval`] takes.
pub struct NewStandingApproval<'a> {
    pub owner: &'a str,
    pub kind: &'a str,
    pub target: Option<&'a str>,
    pub session_id: Option<Uuid>,
    pub edits: &'a Value,
    pub expires_at: Option<DateTime<Utc>>,
    pub excluded_paths: &'a [String],
}

pub async fn insert_standing_approval(
    db: &PgPool,
    new: NewStandingApproval<'_>,
) -> sqlx::Result<StandingApprovalRow> {
    sqlx::query_as(AssertSqlSafe(format!(
        "insert into standing_approvals (id, owner, kind, target, session_id, edits, expires_at, excluded_paths) \
         values ($1, $2, $3, $4, $5, $6, $7, $8) returning {STANDING_APPROVAL_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(new.owner)
    .bind(new.kind)
    .bind(new.target)
    .bind(new.session_id)
    .bind(new.edits)
    .bind(new.expires_at)
    .bind(new.excluded_paths)
    .fetch_one(db)
    .await
}

/// Revokes one of the owner's standing approvals; returns whether there was one to revoke.
pub async fn revoke_standing_approval(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update standing_approvals set revoked_at = now() where id = $1 and owner = $2 and revoked_at is null",
    )
    .bind(id)
    .bind(owner)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The oldest live standing approval of `owner` that covers a proposal of `kind` on `target` from `session_id`. None
/// covers the kinds an autopilot run approves while the session is held to a run that doesn't approve them (ADR 32's
/// note of 2026-12-22).
pub async fn matching_standing_approval(
    db: &PgPool,
    owner: &str,
    kind: &str,
    target: Option<&str>,
    session_id: Uuid,
) -> sqlx::Result<Option<StandingApprovalRow>> {
    if crate::autopilot::APPROVED_KINDS.contains(&kind)
        && !crate::autopilot::approving(db, session_id).await?
    {
        return Ok(None);
    }
    sqlx::query_as(AssertSqlSafe(format!(
        "select {STANDING_APPROVAL_COLUMNS} from standing_approvals \
         where owner = $1 and kind = $2 and revoked_at is null and (expires_at is null or expires_at > now()) \
         and (target is null or lower(target) = lower($3)) and (session_id is null or session_id = $4) \
         order by created_at limit 1"
    )))
    .bind(owner)
    .bind(kind)
    .bind(target)
    .bind(session_id)
    .fetch_optional(db)
    .await
}

pub(crate) const PROPOSAL_COLUMNS: &str = "id, session_id, kind, status, payload, result, error, reason, created_at, decided_at, decided_by, review_session_id, progress, review_skipped, unreviewed";

/// A new proposal, `pending` a human's review or `in_review` by a review session first (ADR 24).
pub async fn insert_proposal(
    db: &PgPool,
    session_id: Uuid,
    kind: &str,
    status: ProposalStatus,
    payload: &Value,
) -> sqlx::Result<ProposalRow> {
    insert_proposal_unreviewed(db, session_id, kind, status, payload, None).await
}

/// [`insert_proposal`], saying why it goes to its owner without the review it was to have, if it does.
pub async fn insert_proposal_unreviewed(
    db: &PgPool,
    session_id: Uuid,
    kind: &str,
    status: ProposalStatus,
    payload: &Value,
    unreviewed: Option<&str>,
) -> sqlx::Result<ProposalRow> {
    sqlx::query_as(AssertSqlSafe(format!(
        "insert into proposals (id, session_id, kind, status, payload, unreviewed) values ($1, $2, $3, $4, $5, $6) \
         returning {PROPOSAL_COLUMNS}"
    )))
    .bind(Uuid::now_v7())
    .bind(session_id)
    .bind(kind)
    .bind(status.as_str())
    .bind(payload)
    .bind(unreviewed)
    .fetch_one(db)
    .await
}

/// Keeps the span a proposal was made in, as a W3C traceparent (#487).
pub async fn set_proposal_trace(db: &PgPool, id: Uuid, traceparent: &str) -> sqlx::Result<()> {
    sqlx::query("update proposals set trace_parent = $2 where id = $1")
        .bind(id)
        .bind(traceparent)
        .execute(db)
        .await?;
    Ok(())
}

/// The span a proposal was made in, if it was kept.
pub async fn proposal_trace(db: &PgPool, id: Uuid) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("select trace_parent from proposals where id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .map(Option::flatten)
}

pub async fn proposals_with_status(
    db: &PgPool,
    status: ProposalStatus,
) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where status = $1"
    )))
    .bind(status.as_str())
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The executions that set pull request `$2` of repository `$1` to merge, the one in effect first: opened with
/// auto-merge, or set to merge later (`github.pr.merge`).
const APPROVED_TO_MERGE: &str = "from proposals where status = 'executed' and lower(payload->>'repo') = lower($1) \
     and (result->>'number')::bigint = $2 \
     and (kind = 'github.pr.merge' or (kind = 'github.pr.create' and (payload->>'auto_merge')::boolean)) \
     order by decided_at desc nulls last, created_at desc limit 1";

/// The fingerprint of the change a pull request made when it was last approved to merge itself, if it was and that
/// approval has one: one without (a binary change, a diff that couldn't be read) leaves none, not an older one.
pub async fn pull_fingerprint(
    db: impl sqlx::PgExecutor<'_>,
    repo: &str,
    number: u64,
) -> sqlx::Result<Option<String>> {
    let found: Option<Option<String>> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select result->>'fingerprint' {APPROVED_TO_MERGE}"
    )))
    .bind(repo)
    .bind(number as i64)
    .fetch_optional(db)
    .await?;
    Ok(found.flatten())
}

/// The head commit a pull request was last approved to merge itself at, if it was, from the approval
/// [`pull_fingerprint`] reads.
pub async fn pull_approved_head(
    db: impl sqlx::PgExecutor<'_>,
    repo: &str,
    number: u64,
) -> sqlx::Result<Option<String>> {
    let found: Option<Option<String>> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select payload->>'head_sha' {APPROVED_TO_MERGE}"
    )))
    .bind(repo)
    .bind(number as i64)
    .fetch_optional(db)
    .await?;
    Ok(found.flatten())
}

/// An undecided proposal to set pull request `number` of `repo` to merge, if there is one.
pub async fn undecided_merge_proposal(
    db: &PgPool,
    repo: &str,
    number: u64,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where kind = 'github.pr.merge' \
         and status in ('pending', 'in_review', 'changes_requested') and lower(payload->>'repo') = lower($1) \
         and (payload->>'number')::bigint = $2 order by created_at desc limit 1"
    )))
    .bind(repo)
    .bind(number as i64)
    .fetch_optional(db)
    .await
}

/// Stacks that were set to merge themselves, and pull requests set to merge by the latest `github.pr.merge` of each whose
/// head the push guard doesn't see (`watch_head`), whose watch hasn't ended ([`end_stack_watch`]).
pub async fn merging_stacks(db: &PgPool) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals p where status = 'executed' and (result->>'auto_merge')::boolean \
         and not coalesce((result->>'watch_ended')::boolean, false) \
         and (kind = 'github.stack.create' or (kind = 'github.pr.merge' and (result->>'watch_head')::boolean \
           and not exists (select 1 from proposals later where later.kind = 'github.pr.merge' \
             and later.status = 'executed' and later.created_at > p.created_at \
             and lower(later.payload->>'repo') = lower(p.payload->>'repo') \
             and later.payload->'number' = p.payload->'number')))"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Pull requests approved to merge themselves but opened onto another branch, still waiting to be on the default
/// branch (#531).
pub async fn pulls_waiting_to_merge(db: &PgPool) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where kind = 'github.pr.create' and status = 'executed' \
         and (result->>'auto_merge_waits')::boolean"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Records that the watch of a stack set to merge itself ([`merging_stacks`]) ended: it merged, or moved and was told,
/// or its session is gone.
pub async fn end_stack_watch(db: impl sqlx::PgExecutor<'_>, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update proposals set result = result || jsonb_build_object('watch_ended', true) where id = $1",
    )
    .bind(id)
    .execute(db)
    .await
    .map(|_| ())
}

/// Records that a pull request no longer waits to merge, and whether it was set to; only while it still waits, so a
/// worker that read it before another recorded the outcome doesn't set that back.
pub async fn stop_waiting_to_merge(
    db: impl sqlx::PgExecutor<'_>,
    id: Uuid,
    auto_merge: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "update proposals set result = result || jsonb_build_object('auto_merge_waits', false, 'auto_merge', $2) \
         where id = $1 and (result->>'auto_merge_waits')::boolean",
    )
    .bind(id)
    .bind(auto_merge)
    .execute(db)
    .await
    .map(|_| ())
}

/// Withdraws one of the session's pending proposals; `None` if it isn't one.
pub async fn withdraw_proposal(
    db: &PgPool,
    id: Uuid,
    session_id: Uuid,
    reason: Option<&str>,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = 'withdrawn', reason = $3, decided_by = 'agent', decided_at = now() \
         where id = $1 and session_id = $2 and status in ('pending', 'in_review', 'changes_requested') \
         returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(session_id)
    .bind(reason)
    .fetch_optional(db)
    .await
}

/// Withdraws the proposals sent back by their review whose sessions are archived: news doesn't wake an archived
/// session (ADR 25), so it can't ask for the next round, and they'd wait on it for good.
pub async fn withdraw_sent_back_of_archived(db: &PgPool) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = 'withdrawn', reason = 'its session was archived with the review''s findings \
         unanswered', decided_by = 'sloppod', decided_at = now() \
         where status = 'changes_requested' \
         and session_id in (select id from sessions where archived_at is not null) \
         returning {PROPOSAL_COLUMNS}"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

pub async fn get_proposal(db: &PgPool, id: Uuid) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn list_proposals(
    db: &PgPool,
    owner: &str,
    session: Option<Uuid>,
    status: Option<ProposalStatus>,
) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where session_id in (select id from sessions where owner = $1) \
         and ($2::uuid is null or session_id = $2) and ($3::text is null or status = $3) order by created_at"
    )))
    .bind(owner)
    .bind(session)
    .bind(status.map(ProposalStatus::as_str))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Moves a pending proposal to a decided state; returns `None` if it was no longer pending.
pub async fn decide_proposal(
    db: &PgPool,
    id: Uuid,
    status: ProposalStatus,
    payload: &Value,
    reason: Option<&str>,
    decided_by: &str,
) -> sqlx::Result<Option<ProposalRow>> {
    decide_proposal_as_seen(db, id, None, status, Some(payload), reason, decided_by).await
}

/// Decides a pending proposal, if its payload is still `was` when that's given, the one decided on: one that followed
/// its branch meanwhile is left as it is. Without a `payload`, it keeps the one it has.
pub async fn decide_proposal_as_seen(
    db: &PgPool,
    id: Uuid,
    was: Option<&Value>,
    status: ProposalStatus,
    payload: Option<&Value>,
    reason: Option<&str>,
    decided_by: &str,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = $2, payload = coalesce($3, payload), reason = $4, decided_by = $5, decided_at = now() \
         where id = $1 and status = 'pending' and ($6::jsonb is null or payload = $6) returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(status.as_str())
    .bind(payload)
    .bind(reason)
    .bind(decided_by)
    .bind(was)
    .fetch_optional(db)
    .await
}

pub async fn finish_proposal(
    db: &PgPool,
    id: Uuid,
    status: ProposalStatus,
    result: Option<&Value>,
    error: Option<&str>,
) -> sqlx::Result<ProposalRow> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = $2, result = $3, error = $4, progress = null where id = $1 returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(status.as_str())
    .bind(result)
    .bind(error)
    .fetch_one(db)
    .await
}

#[derive(Debug, Clone, FromRow)]
pub struct ChangeRequestRow {
    pub id: Uuid,
    pub proposal_id: Uuid,
    pub version: String,
    pub note: Option<String>,
    pub comments: Value,
    pub requested_by: String,
    pub created_at: DateTime<Utc>,
    pub answered_at: Option<DateTime<Utc>>,
    pub replies: Option<String>,
}

impl ChangeRequestRow {
    pub fn to_api(&self) -> api::ChangeRequest {
        api::ChangeRequest {
            id: self.id,
            version: self.version.clone(),
            note: self.note.clone(),
            comments: self.comments.clone(),
            requested_by: self.requested_by.clone(),
            created_at: self.created_at.to_rfc3339(),
            answered_at: self.answered_at.map(|d| d.to_rfc3339()),
            replies: self.replies.clone(),
        }
    }
}

const CHANGE_REQUEST_COLUMNS: &str =
    "id, proposal_id, version, note, comments, requested_by, created_at, answered_at, replies";

/// Rejects a proposal waiting for the user with `reason` and their line `comments`, only while it's `pending` with
/// `payload` (what they commented on), and keeps the comments with it as a request already answered, so they're there to
/// read whatever becomes of the notice. `None` when it isn't any more.
pub async fn reject_with_comments(
    db: &PgPool,
    id: Uuid,
    payload: &Value,
    reason: Option<&str>,
    comments: &Value,
    decided_by: &str,
) -> sqlx::Result<Option<ProposalRow>> {
    let mut tx = db.begin().await?;
    let row: Option<ProposalRow> = sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = 'rejected', reason = $3, decided_by = $4, decided_at = now() \
         where id = $1 and status = 'pending' and payload = $2 returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(payload)
    .bind(reason)
    .bind(decided_by)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    sqlx::query(
        "insert into change_requests (id, proposal_id, version, note, comments, requested_by, answered_at) \
         values ($1, $2, $3, $4, $5, $6, now())",
    )
    .bind(Uuid::now_v7())
    .bind(id)
    .bind(proposal_version(payload))
    .bind(reason)
    .bind(comments)
    .bind(decided_by)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// What the user said on a proposal's lines: the comments rejections carried, and requests for changes from before
/// Reject took them (#52); first to last.
pub async fn change_requests(db: &PgPool, proposal: Uuid) -> sqlx::Result<Vec<ChangeRequestRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {CHANGE_REQUEST_COLUMNS} from change_requests where proposal_id = $1 order by created_at, id"
    )))
    .bind(proposal)
    .fetch_all(db)
    .await
}

/// Grants a session `grant` until `expires_at`, if it runs out; returns its id.
pub async fn grant(
    db: &PgPool,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<Uuid> {
    let expires_at = expires_at.map(|at| at.to_rfc3339());
    insert_grant(db, session, grant, expires_at.as_deref()).await
}

/// Every grant is stored through here. A model grant that names no accounts is given all of the owner's of its kind,
/// the default first (ADR 29), and keeps that list until the owner changes it: making another account the default
/// changes what new grants get, not what sessions use. One that names its accounts keeps them, e.g. a sub-session's
/// copy of its parent's.
pub(crate) async fn insert_grant(
    db: impl sqlx::PgExecutor<'_>,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<&str>,
) -> sqlx::Result<Uuid> {
    // One given without an expiry that runs out once it's idle (`web:read`) gets one now, which each use moves on.
    let idle = expires_at
        .is_none()
        .then(|| crate::capabilities::idle_expiry(&grant.capability))
        .flatten()
        .map(|idle| idle.num_seconds());
    sqlx::query_scalar(
        "insert into session_grants (session_id, capability, params, expires_at, idle_for) \
         select $1, $2, case when $5::text is null or $3 ? 'credentials' then $3 \
           else $3 || coalesce((select jsonb_build_object('credentials', \
               jsonb_agg(c.id::text order by c.is_default desc, c.created_at)) \
             from credentials c join sessions s on s.owner = c.owner where s.id = $1 and c.kind = $5 \
             having count(*) > 0), '{}') end, \
           coalesce($4::timestamptz, now() + $6::bigint * interval '1 second'), \
           $6::bigint * interval '1 second' \
         returning id",
    )
    .bind(session)
    .bind(&grant.capability)
    .bind(&grant.params)
    .bind(expires_at)
    .bind(crate::capabilities::account_kind(&grant.capability))
    .bind(idle)
    .fetch_one(db)
    .await
}

/// One of a session's grants that hasn't run out, as `(capability, params)`.
pub async fn session_grant(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<Grant>> {
    let row: Option<(String, Value)> = sqlx::query_as(
        "select capability, params from session_grants where id = $2 and session_id = $1 \
         and (expires_at is null or expires_at > now())",
    )
    .bind(session)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(capability, params)| Grant::new(&capability, params)))
}

/// Takes `credential` off the accounts a session's grant of `capability` names (ADR 29), so it acts with the next one,
/// unless it's the only one left. How many it names now, if it was taken off.
pub async fn drop_grant_credential(
    db: &PgPool,
    session: Uuid,
    capability: &str,
    credential: &str,
) -> sqlx::Result<Option<i32>> {
    sqlx::query_scalar(
        "update session_grants set params = jsonb_set(params, '{credentials}', (params->'credentials') - $3) \
         where session_id = $1 and capability = $2 and jsonb_typeof(params->'credentials') = 'array' \
           and params->'credentials' ? $3 and jsonb_array_length(params->'credentials') > 1 \
           and (expires_at is null or expires_at > now()) \
         returning jsonb_array_length(params->'credentials')",
    )
    .bind(session)
    .bind(capability)
    .bind(credential)
    .fetch_optional(db)
    .await
}

/// Changes one of a session's grants in one transaction: new params (e.g. narrowed), a new expiry (`Some(None)`: never),
/// or both. Says whether the session had it.
pub async fn change_grant(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    params: Option<&Value>,
    expires_at: Option<Option<DateTime<Utc>>>,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    let mut found = false;
    if let Some(params) = params {
        found |=
            sqlx::query("update session_grants set params = $3 where id = $2 and session_id = $1")
                .bind(session)
                .bind(id)
                .bind(params)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
    }
    if let Some(expires_at) = expires_at {
        found |= sqlx::query(
            "update session_grants set expires_at = $3, idle_for = null where id = $2 and session_id = $1",
        )
        .bind(session)
        .bind(id)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
    }
    tx.commit().await?;
    Ok(found)
}

/// Moves the expiry of a session's live grants of `capability` that run out once idle to that long from now: it used
/// them just now.
pub async fn slide_grants(db: &PgPool, session: Uuid, capability: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "update session_grants set expires_at = now() + idle_for \
         where session_id = $1 and capability = $2 and idle_for is not null and expires_at > now()",
    )
    .bind(session)
    .bind(capability)
    .execute(db)
    .await?
    .rows_affected())
}

/// Revokes one of a session's grants; returns what it was.
pub async fn revoke_grant(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Option<Grant>> {
    let row: Option<(String, Value)> = sqlx::query_as(
        "delete from session_grants where id = $2 and session_id = $1 returning capability, params",
    )
    .bind(session)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(capability, params)| Grant::new(&capability, params)))
}

/// Removes the grants that have run out, and returns them with their sessions, for telling those sessions.
pub async fn sweep_expired_grants(db: &PgPool) -> sqlx::Result<Vec<(Uuid, Grant)>> {
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "delete from session_grants where expires_at <= now() returning session_id, capability, params",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(session, capability, params)| (session, Grant::new(&capability, params)))
        .collect())
}

/// Replaces a session's `work` grant of the graph `grant` names with `grant`, e.g. at a higher level, expiry and all.
/// Says whether the session had one.
pub async fn replace_work_grant(
    db: &PgPool,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update session_grants set params = $3, expires_at = $4 \
         where session_id = $1 and capability = 'work' and params->>'graph' = $2",
    )
    .bind(session)
    .bind(grant.param("graph"))
    .bind(&grant.params)
    .bind(expires_at)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// The row and params of the session's live grant of `branch` on `repo`, if it holds one: what a request for that
/// branch is told apart by, and the row a raise to force-push names (ADR 2, 2026-12-09).
pub async fn live_branch_grant(
    db: &PgPool,
    session: Uuid,
    repo: &str,
    branch: &str,
) -> sqlx::Result<Option<(Uuid, Value)>> {
    sqlx::query_as(
        "select id, params from session_grants where session_id = $1 and capability = 'branch' \
         and lower(params->>'repo') = lower($2) and params->>'branch' = $3 \
         and (expires_at is null or expires_at > now())",
    )
    .bind(session)
    .bind(repo)
    .bind(branch)
    .fetch_optional(db)
    .await
}

/// Replaces the session's grant `held` of a branch, still live and without force-push, with `grant`, of the same branch
/// with force-push (ADR 2, 2026-12-09). False if that grant is gone, e.g. revoked meanwhile, even if the branch was
/// granted again since.
pub async fn replace_branch_grant(
    db: &PgPool,
    session: Uuid,
    held: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update session_grants set params = $5, expires_at = $6 \
         where id = $2 and session_id = $1 and capability = 'branch' and lower(params->>'repo') = lower($3) \
         and params->>'branch' = $4 and (params->>'force') is distinct from 'true' \
         and (expires_at is null or expires_at > now())",
    )
    .bind(session)
    .bind(held)
    .bind(grant.param("repo"))
    .bind(grant.param("branch"))
    .bind(&grant.params)
    .bind(expires_at)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Another session that holds a live grant of `branch` on `repo`, can still push there (a live writable grant of `repo`)
/// and isn't purged, if one does (an archived session still holds it, since it can be woken): where sessions name
/// their own branches, a branch is one session's (ADR 2, 2026-12-10). With `named` (the asking session names its
/// branches there) any holder counts; otherwise only one that names its branches there, whose branch it is. A
/// session's parent or child doesn't count, so a parent can be granted the branch its sub-session reports its work on.
pub async fn branch_holder(
    db: impl sqlx::PgExecutor<'_>,
    session: Uuid,
    repo: &str,
    branch: &str,
    named: bool,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "select g.session_id from session_grants g join sessions s on s.id = g.session_id \
         where g.session_id <> $1 and g.capability = 'branch' and lower(g.params->>'repo') = lower($2) \
         and g.params->>'branch' = $3 and (g.expires_at is null or g.expires_at > now()) \
         and s.purged_at is null and s.parent_id is distinct from $1 \
         and s.id is distinct from (select parent_id from sessions where id = $1) \
         and exists (select 1 from session_grants r where r.session_id = g.session_id \
           and r.capability = 'repo' and lower(r.params->>'repo') = lower($2) and r.params->>'access' = 'rw' \
           and (r.expires_at is null or r.expires_at > now()) and ($4 or r.params->>'branches' = 'named')) \
         order by g.session_id limit 1",
    )
    .bind(session)
    .bind(repo)
    .bind(branch)
    .bind(named)
    .fetch_optional(db)
    .await
}

/// What granting a session a branch came to.
#[derive(Debug, PartialEq, Eq)]
pub enum BranchGranted {
    Granted,
    /// The session holds that branch already, however the requests for it raced.
    Held,
    /// Another session holds it ([`branch_holder`]), checked under a lock on the branch so two approvals can't both
    /// grant it.
    HeldElsewhere(Uuid),
}

/// Grants the session a branch (ADR 2, 2026-12-09), once: false if it holds that branch already, however the requests
/// for it raced. A grant of it that has run out but wasn't swept yet makes way.
pub async fn grant_branch(
    db: &PgPool,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    Ok(grant_branch_once(db, session, grant, expires_at, false).await? == BranchGranted::Granted)
}

/// [`grant_branch`], only if no other session holds the branch as [`branch_holder`] counts them (`named`: the session
/// names its branches there, ADR 2, 2026-12-10). The check and the grant are made under a transaction lock on the
/// repository and branch, so two approvals can't both grant it.
pub async fn grant_branch_once(
    db: &PgPool,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
    named: bool,
) -> sqlx::Result<BranchGranted> {
    let (repo, branch) = (
        grant.param("repo").unwrap_or_default(),
        grant.param("branch").unwrap_or_default(),
    );
    let mut tx = db.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended(lower($1) || ' ' || $2, 0))")
        .bind(repo)
        .bind(branch)
        .execute(&mut *tx)
        .await?;
    if let Some(holder) = branch_holder(&mut *tx, session, repo, branch, named).await? {
        return Ok(BranchGranted::HeldElsewhere(holder));
    }
    sqlx::query(
        "delete from session_grants where session_id = $1 and capability = 'branch' \
         and lower(params->>'repo') = lower($2) and params->>'branch' = $3 and expires_at <= now()",
    )
    .bind(session)
    .bind(repo)
    .bind(branch)
    .execute(&mut *tx)
    .await?;
    let expires_at = expires_at.map(|at| at.to_rfc3339());
    match insert_grant(&mut *tx, session, grant, expires_at.as_deref()).await {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Ok(BranchGranted::Held),
        Err(e) => return Err(e),
    }
    tx.commit().await?;
    Ok(BranchGranted::Granted)
}

/// Grants a session one host it reaches directly (a `host` grant), unless it holds that host already; says whether it
/// was granted. A grant of the host that ran out but wasn't swept yet makes way for it.
pub async fn grant_host(
    db: &PgPool,
    session: Uuid,
    grant: &Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "delete from session_grants where session_id = $1 and capability = 'host' \
         and params->>'host' = $2 and expires_at <= now()",
    )
    .bind(session)
    .bind(grant.param("host"))
    .execute(&mut *tx)
    .await?;
    let expires_at = expires_at.map(|at| at.to_rfc3339());
    match insert_grant(&mut *tx, session, grant, expires_at.as_deref()).await {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Ok(false),
        Err(e) => return Err(e),
    }
    tx.commit().await?;
    Ok(true)
}

/// One of the hosts an owner lets all their sessions reach directly (#95).
#[derive(Debug, Clone, PartialEq, FromRow, serde::Serialize)]
pub struct OwnerHost {
    pub host: String,
    /// The grant request it was approved from, if it was.
    pub proposal_id: Option<Uuid>,
    pub added_at: DateTime<Utc>,
}

/// The hosts `owner` lets all their sessions reach directly, by name.
pub async fn owner_hosts(db: &PgPool, owner: &str) -> sqlx::Result<Vec<OwnerHost>> {
    sqlx::query_as(
        "select host, proposal_id, added_at from owner_hosts where owner = $1 order by host",
    )
    .bind(owner)
    .fetch_all(db)
    .await
}

/// Adds a host for all of `owner`'s sessions; says whether it's new.
pub async fn add_owner_host(
    db: &PgPool,
    owner: &str,
    host: &str,
    proposal: Option<Uuid>,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "insert into owner_hosts (owner, host, proposal_id) values ($1, $2, $3) on conflict do nothing",
    )
    .bind(owner)
    .bind(host)
    .bind(proposal)
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

/// Removes one of `owner`'s hosts; says whether they had it.
pub async fn remove_owner_host(db: &PgPool, owner: &str, host: &str) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("delete from owner_hosts where owner = $1 and host = $2")
            .bind(owner)
            .bind(host)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

/// `owner`'s sessions that are acting (not deleted, stopped or parked), of every kind: those whose egress follows a
/// change to the owner's hosts. The others get theirs when they're placed.
pub async fn owner_acting_session_ids(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select id from sessions where owner = $1 and deleted_at is null and phase not in ('stopped', 'parked')",
    )
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn add_grant(db: &PgPool, session: Uuid, grant: &Grant) -> sqlx::Result<()> {
    insert_grant(db, session, grant, None).await.map(|_| ())
}

/// Every endpoint grant still held, by session id: of sessions that haven't stopped or been purged (#461). What a
/// model provider made for any other is swept.
pub async fn endpoint_grants_held(db: &PgPool) -> sqlx::Result<Vec<(String, Grant)>> {
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "select g.session_id, g.capability, g.params from session_grants g join sessions s on s.id = g.session_id \
         where g.capability = $1 and s.phase <> 'stopped' and s.purged_at is null",
    )
    .bind(sloppod_contracts::capability::ENDPOINT)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(session, capability, params)| (session.to_string(), Grant::new(&capability, params)))
        .collect())
}

/// Moves a session onto `model`, with its endpoint grant following it (#461): the endpoint grant `endpoint` replaces
/// any it had, or none is left. In one transaction, so the session is never on one model with another's grant.
pub async fn set_model_and_endpoint(
    db: &PgPool,
    session: Uuid,
    model: &str,
    endpoint: Option<&Grant>,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("update sessions set model = $2, pending_model = null where id = $1")
        .bind(session)
        .bind(model)
        .execute(&mut *tx)
        .await?;
    sqlx::query("delete from session_grants where session_id = $1 and capability = $2")
        .bind(session)
        .bind(sloppod_contracts::capability::ENDPOINT)
        .execute(&mut *tx)
        .await?;
    if let Some(grant) = endpoint {
        insert_grant(&mut *tx, session, grant, None).await?;
    }
    tx.commit().await
}

/// Records the model the session moves onto before its next message, or that there's none (#461).
pub async fn set_pending_model(
    db: &PgPool,
    session: Uuid,
    model: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("update sessions set pending_model = $2 where id = $1")
        .bind(session)
        .bind(model)
        .execute(db)
        .await
        .map(|_| ())
}

/// Has the session act on `repo` with one of the owner's GitHub tokens (ADR 29), `credential` its id and `login` whose
/// it is, or with the GitHub App again (`None`). Says whether the session had a grant of `repo` to change.
pub async fn set_repo_credential(
    db: &PgPool,
    session: Uuid,
    repo: &str,
    credential: Option<(&str, &str)>,
) -> sqlx::Result<bool> {
    let params = match credential {
        Some((id, login)) => serde_json::json!({"credential": id, "as": login}),
        None => serde_json::json!({}),
    };
    sqlx::query(
        "update session_grants set params = (params - 'credential' - 'as') || $3 \
         where session_id = $1 and capability = 'repo' and lower(params->>'repo') = lower($2)",
    )
    .bind(session)
    .bind(repo)
    .bind(params)
    .execute(db)
    .await
    .map(|done| done.rows_affected() > 0)
}

pub async fn set_session_model(db: &PgPool, id: Uuid, model: &str) -> sqlx::Result<()> {
    sqlx::query("update sessions set model = $2 where id = $1")
        .bind(id)
        .bind(model)
        .execute(db)
        .await
        .map(|_| ())
}

pub async fn set_session_review(db: &PgPool, id: Uuid, review: ReviewPolicy) -> sqlx::Result<()> {
    sqlx::query("update sessions set review = $2 where id = $1")
        .bind(id)
        .bind(review.as_str())
        .execute(db)
        .await
        .map(|_| ())
}

/// The owner's review policy for new sessions (ADR 24).
pub async fn user_review(db: &PgPool, owner: &str) -> sqlx::Result<ReviewPolicy> {
    let row: Option<(String,)> =
        sqlx::query_as("select review from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    row.map_or(Ok(ReviewPolicy::Off), |(review,)| {
        review
            .parse()
            .map_err(|e: String| sqlx::Error::Decode(e.into()))
    })
}

pub async fn set_user_review(db: &PgPool, owner: &str, review: ReviewPolicy) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, review) values ($1, $2) \
         on conflict (owner) do update set review = excluded.review, updated_at = now()",
    )
    .bind(owner)
    .bind(review.as_str())
    .execute(db)
    .await
    .map(|_| ())
}

/// The user's timezone as an IANA name, e.g. `Europe/Amsterdam`; `None` until they've set one.
pub async fn user_timezone(db: &PgPool, owner: &str) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("select timezone from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(timezone,)| timezone))
}

pub async fn set_user_timezone(db: &PgPool, owner: &str, timezone: &str) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, timezone) values ($1, $2) \
         on conflict (owner) do update set timezone = excluded.timezone, updated_at = now()",
    )
    .bind(owner)
    .bind(timezone)
    .execute(db)
    .await
    .map(|_| ())
}

/// The user's timezone, or UTC when they have none or it's not one this build knows.
pub async fn user_zone(db: &PgPool, owner: &str) -> sqlx::Result<chrono_tz::Tz> {
    Ok(user_timezone(db, owner)
        .await?
        .and_then(|name| name.parse().ok())
        .unwrap_or(chrono_tz::UTC))
}

pub async fn user_model(db: &PgPool, owner: &str) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("select model from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(model,)| model))
}

pub async fn set_user_model(db: &PgPool, owner: &str, model: Option<&str>) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, model) values ($1, $2) \
         on conflict (owner) do update set model = excluded.model, updated_at = now()",
    )
    .bind(owner)
    .bind(model)
    .execute(db)
    .await
    .map(|_| ())
}

/// The owner's own instructions for their sessions (#342).
pub async fn user_instructions(db: &PgPool, owner: &str) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("select instructions from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(instructions,)| instructions))
}

pub async fn set_user_instructions(
    db: &PgPool,
    owner: &str,
    instructions: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, instructions) values ($1, $2) \
         on conflict (owner) do update set instructions = excluded.instructions, updated_at = now()",
    )
    .bind(owner)
    .bind(instructions)
    .execute(db)
    .await
    .map(|_| ())
}

/// The model the owner's sub-sessions default to (#283), as
/// the runtime's `subsessions::child_model` reads it.
pub async fn user_sub_session_model(db: &PgPool, owner: &str) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("select sub_session_model from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(model,)| model))
}

pub async fn set_user_sub_session_model(
    db: &PgPool,
    owner: &str,
    model: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, sub_session_model) values ($1, $2) \
         on conflict (owner) do update set sub_session_model = excluded.sub_session_model, updated_at = now()",
    )
    .bind(owner)
    .bind(model)
    .execute(db)
    .await
    .map(|_| ())
}

/// The most a session on an endpoint's model may spend, in dollars, where the endpoint keeps a budget per key (#461).
pub async fn user_session_budget(db: &PgPool, owner: &str) -> sqlx::Result<Option<f64>> {
    let row: Option<(Option<f64>,)> =
        sqlx::query_as("select session_budget from user_settings where owner = $1")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    Ok(row.and_then(|(budget,)| budget))
}

pub async fn set_user_session_budget(
    db: &PgPool,
    owner: &str,
    budget: Option<f64>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into user_settings (owner, session_budget) values ($1, $2) \
         on conflict (owner) do update set session_budget = excluded.session_budget, updated_at = now()",
    )
    .bind(owner)
    .bind(budget)
    .execute(db)
    .await
    .map(|_| ())
}

/// The agent's state from the owner's most recently active session on the agent's own models, for the models it offered.
/// On an endpoint's model Claude Code offers its aliases with the endpoint's model behind each (#461), which aren't a choice.
/// With `agent`, from a session of that agent.
pub async fn latest_agent_state(
    db: &PgPool,
    owner: &str,
    agent: Option<&str>,
) -> sqlx::Result<Option<Value>> {
    let row: Option<(Option<Value>,)> = sqlx::query_as(
        "select agent_state from sessions where owner = $1 and agent_state is not null \
         and (model is null or model not like 'endpoint:%') and ($2::text is null or agent = $2) \
         order by updated_at desc limit 1",
    )
    .bind(owner)
    .bind(agent)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|(state,)| state))
}

/// Moves a proposal from `from` to `to`, replacing its payload when given; `None` if it wasn't in `from`.
pub async fn move_proposal(
    db: &PgPool,
    id: Uuid,
    from: ProposalStatus,
    to: ProposalStatus,
    payload: Option<&Value>,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = $3, payload = coalesce($4, payload) where id = $1 and status = $2 \
         returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(from.as_str())
    .bind(to.as_str())
    .bind(payload)
    .fetch_optional(db)
    .await
}

/// Moves a proposal in review that won't get a verdict (its round stalled, or its review couldn't start) to `pending`, marked
/// as no review covering it (ADR 24) and saying why (`reason`), in one write, so it's never pending unmarked or without
/// the reason. `None` if it left review meanwhile.
pub async fn send_on_unreviewed(
    db: &PgPool,
    id: Uuid,
    reason: &str,
) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = 'pending', review_skipped = true, unreviewed = $2 \
         where id = $1 and status = 'in_review' returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(reason)
    .fetch_optional(db)
    .await
}

/// Replaces the payload of a proposal in review, if it's still `before` and its round has no verdict yet, and marks
/// the round edited: an author's update during a round, which mustn't overwrite what the runtime pinned meanwhile, or
/// slip in after a verdict for what it said before. `None` if it's no longer in review, its round has a verdict, or
/// its payload moved.
pub async fn replace_payload_in_review(
    db: &PgPool,
    id: Uuid,
    before: &Value,
    after: &Value,
) -> sqlx::Result<Option<ProposalRow>> {
    let mut tx = db.begin().await?;
    // The proposal's lock first, as a verdict takes it, so a verdict recorded meanwhile is seen below.
    let locked: Option<(Uuid,)> = sqlx::query_as(
        "select id from proposals where id = $1 and status = 'in_review' and payload = $2 for update",
    )
    .bind(id)
    .bind(before)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(None);
    }
    let edited =
        sqlx::query("update reviews set edited = true where proposal_id = $1 and verdict is null")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if edited == 0 {
        return Ok(None);
    }
    let row = sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set payload = $2 where id = $1 returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(after)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// Whether the author updated the proposal during its running round.
pub async fn running_round_edited(db: &PgPool, proposal: Uuid) -> sqlx::Result<bool> {
    let edited: Option<bool> =
        sqlx::query_scalar("select edited from reviews where proposal_id = $1 and verdict is null")
            .bind(proposal)
            .fetch_optional(db)
            .await?;
    Ok(edited.unwrap_or(false))
}

/// Sessions that could be parked to make room for a pod the cluster can't place (`room::check`): up and idle, quiet
/// since before `quiet_since`, not deleted, and not a utility session (ADR 26): judgements don't move its `active_at`,
/// so it would always look the longest quiet, and the next judgement would wake it to wait for room itself. Each with
/// whether it's a review session with nothing to review.
pub async fn room_candidates(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<(SessionRow, bool)>> {
    let rows: Vec<SessionRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where deleted_at is null and phase = 'idle' and active_at < $1 \
         and kind <> 'utility' order by active_at"
    )))
    .bind(quiet_since)
    .fetch_all(db)
    .await
    .map(readable_rows)?;
    let mut candidates = Vec::with_capacity(rows.len());
    for row in rows {
        let kept = row.kind == SessionKind::Review && !reviewing(db, row.id).await?;
        candidates.push((row, kept));
    }
    Ok(candidates)
}

/// Review sessions that are up with nothing to review, quiet since before `quiet_since`, with when each was last
/// active: idle, not deleted, and with no proposal in review. One kept for a carried-over review, or between rounds
/// while its author works on findings, is parked then (`reviews::settle_reviewers`) whatever happened to the park
/// that was meant to follow its verdict.
pub async fn reviewers_to_park(
    db: &PgPool,
    quiet_since: DateTime<Utc>,
) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>> {
    sqlx::query_as(
        "select s.id, s.active_at from sessions s where s.kind = 'review' and s.deleted_at is null and s.phase = 'idle' \
         and s.active_at < $1 \
         and not exists (select 1 from proposals p where p.review_session_id = s.id and p.status = 'in_review') \
         order by s.active_at",
    )
    .bind(quiet_since)
    .fetch_all(db)
    .await
}

/// Review sessions retired (`retire_reviewer`) before `since` whose pod and volume haven't been removed yet, e.g.
/// because the removal meant to follow was lost to a restart.
pub async fn retired_reviewers(db: &PgPool, since: DateTime<Utc>) -> sqlx::Result<Vec<SessionRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {SESSION_COLUMNS} from sessions where kind = 'review' and deleted_at < $1 \
         and purge_started_at is not null and purged_at is null \
         order by deleted_at"
    )))
    .bind(since)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Whether a review session is reviewing a proposal now, as opposed to waiting on its author's fixes.
pub async fn reviewing(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from proposals where review_session_id = $1 and status = 'in_review')",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// Review sessions none of whose proposals is still being reviewed, or was decided after `since`.
pub async fn idle_review_sessions(db: &PgPool, since: DateTime<Utc>) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select s.id from sessions s where s.kind = 'review' and s.deleted_at is null \
         and not exists (select 1 from proposals p where p.review_session_id = s.id \
           and (p.status in ('in_review', 'changes_requested') or coalesce(p.decided_at, p.created_at) > $1))",
    )
    .bind(since)
    .fetch_all(db)
    .await
}

pub async fn set_review_session(
    db: impl sqlx::PgExecutor<'_>,
    proposal: Uuid,
    session: Uuid,
) -> sqlx::Result<()> {
    sqlx::query("update proposals set review_session_id = $2 where id = $1")
        .bind(proposal)
        .bind(session)
        .execute(db)
        .await?;
    Ok(())
}

/// Marks whether a proposal waits for the user at a version no review covers (ADR 24).
pub async fn set_review_skipped(db: &PgPool, proposal: Uuid, skipped: bool) -> sqlx::Result<()> {
    sqlx::query("update proposals set review_skipped = $2 where id = $1")
        .bind(proposal)
        .bind(skipped)
        .execute(db)
        .await?;
    Ok(())
}

/// Points a session's grant of `repo` at `commit`, which the session checks out at its next start.
pub async fn set_repo_commit(
    db: &PgPool,
    session: Uuid,
    repo: &str,
    commit: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "update session_grants set params = jsonb_set(params, '{commit}', to_jsonb($3::text)) \
         where session_id = $1 and capability = 'repo' and lower(params->>'repo') = lower($2)",
    )
    .bind(session)
    .bind(repo)
    .bind(commit)
    .execute(db)
    .await?;
    Ok(())
}

/// How far the user has read a session: the seq of the last event they scrolled past, if they've said (#48).
pub async fn read_seq(db: &PgPool, session: Uuid, owner: &str) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("select seq from session_reads where session_id = $1 and owner = $2")
        .bind(session)
        .bind(owner)
        .fetch_optional(db)
        .await
}

/// Moves the user's read position in a session forward to `seq`: never back, whatever order their UIs report in.
/// Returns where it is now.
pub async fn set_read_seq(db: &PgPool, session: Uuid, owner: &str, seq: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "insert into session_reads (session_id, owner, seq) values ($1, $2, $3) \
         on conflict (session_id, owner) do update \
         set seq = greatest(session_reads.seq, excluded.seq), updated_at = now() returning seq",
    )
    .bind(session)
    .bind(owner)
    .bind(seq)
    .fetch_one(db)
    .await
}

#[derive(sqlx::FromRow)]
pub struct HighlightRow {
    pub id: Uuid,
    pub session_id: Uuid,
    pub text: String,
    pub created_at: DateTime<Utc>,
    pub seen_at: Option<DateTime<Utc>>,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub retracted_at: Option<DateTime<Utc>>,
    pub retraction_reason: Option<String>,
}

impl HighlightRow {
    pub fn to_api(&self) -> sloppod_protocol::api::Highlight {
        sloppod_protocol::api::Highlight {
            id: self.id,
            session_id: self.session_id,
            text: self.text.clone(),
            created_at: self.created_at.to_rfc3339(),
            seen_at: self.seen_at.map(|at| at.to_rfc3339()),
            snoozed_until: self.snoozed_until.map(|at| at.to_rfc3339()),
            retracted_at: self.retracted_at.map(|at| at.to_rfc3339()),
            retraction_reason: self.retraction_reason.clone(),
        }
    }
}

const HIGHLIGHT_COLUMNS: &str = "id, session_id, text, created_at, seen_at, snoozed_until, retracted_at, \
     retraction_reason";

/// Keeps what the agent highlighted for the user (#439).
pub async fn insert_highlight(
    db: impl sqlx::PgExecutor<'_>,
    session: Uuid,
    text: &str,
) -> sqlx::Result<HighlightRow> {
    sqlx::query_as(AssertSqlSafe(format!(
        "insert into highlights (id, session_id, text) values ($1, $2, $3) returning {HIGHLIGHT_COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(session)
    .bind(text)
    .fetch_one(db)
    .await
}

/// [`insert_highlight`], unless one that says the same is open on any of the session's owner's sessions: one the
/// runtime makes each time something happens (a review that can't run) is said once until the user has seen it,
/// however many of their sessions it happens in.
pub async fn insert_highlight_once(
    db: &PgPool,
    session: Uuid,
    text: &str,
) -> sqlx::Result<Option<HighlightRow>> {
    let mut tx = db.begin().await?;
    // Two made at once would each miss the other's uncommitted row.
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended( \
           (select owner from sessions where id = $1) || ':' || $2, 0))",
    )
    .bind(session)
    .bind(text)
    .execute(&mut *tx)
    .await?;
    let row = sqlx::query_as(AssertSqlSafe(format!(
        "insert into highlights (id, session_id, text) select $1, $2, $3 \
         where not exists (select 1 from highlights h join sessions s on s.id = h.session_id \
           where s.owner = (select owner from sessions where id = $2) and s.deleted_at is null and h.text = $3 \
           and h.seen_at is null and h.retracted_at is null) \
         returning {HIGHLIGHT_COLUMNS}"
    )))
    .bind(Uuid::new_v4())
    .bind(session)
    .bind(text)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// One of a session's highlights.
pub async fn get_highlight(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<HighlightRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {HIGHLIGHT_COLUMNS} from highlights where session_id = $1 and id = $2"
    )))
    .bind(session)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// A session's highlights, oldest first: the open ones and the ones marked seen.
pub async fn list_highlights(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<HighlightRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {HIGHLIGHT_COLUMNS} from highlights where session_id = $1 order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// What makes a highlight open, as a condition following others on `highlights`.
const OPEN_HIGHLIGHT: &str = "and seen_at is null and retracted_at is null and (snoozed_until is null or snoozed_until <= now())";

/// How many of the session's highlights are open: neither marked seen by the user nor taken back by the agent, and not
/// put off until later (#467), which stops counting as waiting on them until its time.
pub async fn open_highlights(db: &PgPool, session: Uuid) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
        "select count(*) from highlights where session_id = $1 {OPEN_HIGHLIGHT}"
    )))
    .bind(session)
    .fetch_one(db)
    .await?;
    Ok(count as usize)
}

/// What a session's row doesn't hold of how the API shows it to its owner (`Hub::session_api`), but its work item
/// ([`session_work_items`]).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionExtras {
    /// How far the owner has read it (#48).
    pub read_seq: Option<i64>,
    /// Its open highlights ([`open_highlights`]).
    pub highlights: usize,
    /// The secrets its agent asked for that wait on the user (ADR 36).
    pub secrets: usize,
    /// Its proposals that wait on the user's decision.
    pub proposals: usize,
}

/// [`SessionExtras`] of each of `sessions` for `owner`, in one query: listing sessions doesn't cost round trips per
/// session. Sessions that don't exist are left out.
pub async fn session_extras(
    db: &PgPool,
    sessions: &[Uuid],
    owner: &str,
) -> sqlx::Result<std::collections::HashMap<Uuid, SessionExtras>> {
    let rows: Vec<(Uuid, Option<i64>, i64, i64, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "select s.id, \
         (select r.seq from session_reads r where r.session_id = s.id and r.owner = $2), \
         (select count(*) from highlights where session_id = s.id {OPEN_HIGHLIGHT}), \
         (select count(*) from secret_requests q where q.session_id = s.id and q.state = 'open'), \
         (select count(*) from proposals p where p.session_id = s.id and p.status = 'pending') \
         from sessions s where s.id = any($1)"
    )))
    .bind(sessions)
    .bind(owner)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, read_seq, highlights, secrets, proposals)| {
            let extras = SessionExtras {
                read_seq,
                highlights: highlights as usize,
                secrets: secrets as usize,
                proposals: proposals as usize,
            };
            (id, extras)
        })
        .collect())
}

/// The work item each of `sessions` is for (ADR 30), in one query: one of `owner`'s that an open session link of it
/// completes and that's open or active; the earliest linked, if there are several. Apart from [`session_extras`], so
/// what the work tables can't answer leaves the rest. Sessions without one are left out.
pub async fn session_work_items(
    db: &PgPool,
    sessions: &[Uuid],
    owner: &str,
) -> sqlx::Result<std::collections::HashMap<Uuid, api::WorkItemRef>> {
    let rows: Vec<(Uuid, Uuid, String, i64, i64)> = sqlx::query_as(
        "select s.id, w.id, w.title, w.done, w.total \
         from unnest($1::uuid[]) s(id) join lateral (select i.id, i.title, \
           (select count(*) from work_items p where p.parent_id = i.id and p.state = 'done') as done, \
           (select count(*) from work_items p where p.parent_id = i.id and p.state <> 'dropped') as total \
           from work_links l join work_items i on i.id = l.item_id \
           join work_graphs g on g.id = i.graph_id \
           where l.kind = 'session' and l.target = s.id::text and l.role = 'completes' and l.status = 'open' \
           and i.state in ('open', 'active') and g.owner = $2 order by l.created_at limit 1) w on true",
    )
    .bind(sessions)
    .bind(owner)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(session, id, title, done, total)| {
            let item = api::WorkItemRef {
                id,
                title,
                parts: (total > 0).then_some(api::Parts {
                    done: done as usize,
                    total: total as usize,
                }),
            };
            (session, item)
        })
        .collect())
}

/// The user puts one of the session's open highlights off until `until` (#467); none if it isn't the session's, or is
/// already seen or taken back. Unlike a highlight marked seen, the agent is told nothing here, and it stays the agent's
/// to retract: it counts as not seen.
pub async fn snooze_highlight(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    until: DateTime<Utc>,
) -> sqlx::Result<Option<HighlightRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update highlights set snoozed_until = $3 \
         where id = $1 and session_id = $2 and seen_at is null and retracted_at is null \
         returning {HIGHLIGHT_COLUMNS}"
    )))
    .bind(id)
    .bind(session)
    .bind(until)
    .fetch_optional(db)
    .await
}

/// The open highlights whose snooze has run out, bringing them back and clearing it (#467): each comes back to the
/// user's "for you" list and counts as waiting on them again. Run by the runtime's periodic check.
pub async fn due_highlights(db: &PgPool) -> sqlx::Result<Vec<HighlightRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update highlights set snoozed_until = null \
         where snoozed_until is not null and snoozed_until <= now() and seen_at is null and retracted_at is null \
         returning {HIGHLIGHT_COLUMNS}"
    )))
    .fetch_all(db)
    .await
}

/// What came of the user marking a highlight seen.
pub enum Marked {
    /// It was open, and is seen now: the one outcome the agent hears about (#462).
    Seen(HighlightRow),
    /// The user had marked it seen already, and a second request changes nothing.
    AlreadySeen(HighlightRow),
    /// The agent took it back first, so marking it seen changes nothing.
    Retracted(HighlightRow),
    /// No such highlight of the session's.
    NotFound,
}

impl Marked {
    /// The highlight as it is now, for the answer a UI gets either way.
    pub fn row(self) -> Option<HighlightRow> {
        match self {
            Marked::Seen(row) | Marked::AlreadySeen(row) | Marked::Retracted(row) => Some(row),
            Marked::NotFound => None,
        }
    }
}

/// Marks one of the session's highlights seen, if it's still open, and says what the request came to: only a highlight
/// that was open is one the agent hears the user has seen (#462), so the caller notes just that. A request that changes
/// nothing is answered with the row as it is, so a UI clicking Seen twice, or on a card the agent has taken back, gets
/// the same answer as the first time.
pub async fn mark_highlight_seen(db: &PgPool, session: Uuid, id: Uuid) -> sqlx::Result<Marked> {
    let open: Option<HighlightRow> = sqlx::query_as(AssertSqlSafe(format!(
        "update highlights set seen_at = now() \
         where id = $1 and session_id = $2 and seen_at is null and retracted_at is null \
         returning {HIGHLIGHT_COLUMNS}"
    )))
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await?;
    if let Some(row) = open {
        return Ok(Marked::Seen(row));
    }
    let found: Option<HighlightRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select {HIGHLIGHT_COLUMNS} from highlights where id = $1 and session_id = $2"
    )))
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(match found {
        Some(row) if row.retracted_at.is_some() => Marked::Retracted(row),
        Some(row) => Marked::AlreadySeen(row),
        None => Marked::NotFound,
    })
}

/// What came of the agent taking a highlight back.
pub enum Retraction {
    Retracted(HighlightRow),
    /// The user marked it seen first.
    Seen,
    AlreadyRetracted,
    /// No such highlight of the session's.
    NotFound,
}

/// Takes one of the session's highlights back, with why, if it's open: neither seen nor retracted already.
pub async fn retract_open_highlight(
    db: impl sqlx::PgExecutor<'_>,
    session: Uuid,
    id: Uuid,
    reason: &str,
) -> sqlx::Result<Option<HighlightRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update highlights set retracted_at = now(), retraction_reason = $3 \
         where id = $1 and session_id = $2 and seen_at is null and retracted_at is null \
         returning {HIGHLIGHT_COLUMNS}"
    )))
    .bind(id)
    .bind(session)
    .bind(reason)
    .fetch_optional(db)
    .await
}

/// The agent takes one of the session's highlights back, with why, if the user hasn't marked it seen.
pub async fn retract_highlight(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    reason: &str,
) -> sqlx::Result<Retraction> {
    let retracted = retract_open_highlight(db, session, id, reason).await?;
    if let Some(row) = retracted {
        return Ok(Retraction::Retracted(row));
    }
    let row: Option<(bool,)> = sqlx::query_as(
        "select retracted_at is not null from highlights where id = $1 and session_id = $2",
    )
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None => Retraction::NotFound,
        Some((true,)) => Retraction::AlreadyRetracted,
        Some((false,)) => Retraction::Seen,
    })
}

/// A session's proposals that are still with their reviewer: in review, or waiting on the author's fixes.
pub async fn proposals_in_review(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where session_id = $1 and status in ('in_review', 'changes_requested')"
    )))
    .bind(session)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// Follows an undecided proposal (#141) under its row's lock: `work` runs only while it's still `pending` or
/// `changes_requested`, and may write to GitHub (merging a new base into its head); what it returns, the status and
/// payload to move to, is applied in the same transaction. A withdrawal or a decision meanwhile waits for the lock, so a
/// proposal is never withdrawn between the check and the write, and one withdrawn first is left as it is. `work`
/// returning `None` changes nothing. A restart ends the transaction, and with it the lock: nothing is left claimed.
pub async fn follow_while_undecided<T, F, Fut>(
    db: &PgPool,
    id: Uuid,
    work: F,
) -> anyhow::Result<Option<(ProposalRow, ProposalStatus, T)>>
where
    F: FnOnce(ProposalRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<(ProposalStatus, Value, T)>>>,
{
    follow_while_undecided_marking(db, id, false, work).await
}

/// As [`follow_while_undecided`], and with `unreviewed`, a move to `pending` also marks it as no review covering it
/// (ADR 24), in the same write: an author's version sent on after the last review round.
pub async fn follow_while_undecided_marking<T, F, Fut>(
    db: &PgPool,
    id: Uuid,
    unreviewed: bool,
    work: F,
) -> anyhow::Result<Option<(ProposalRow, ProposalStatus, T)>>
where
    F: FnOnce(ProposalRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<(ProposalStatus, Value, T)>>>,
{
    let mut tx = db.begin().await?;
    let row: Option<ProposalRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where id = $1 and status in ('pending', 'changes_requested') \
         for update"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let was = row.status;
    let Some((to, payload, done)) = work(row).await? else {
        return Ok(None);
    };
    let moved: ProposalRow = sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = $2, payload = $3, \
         review_skipped = review_skipped or ($4 and $2 = 'pending') where id = $1 returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(to.as_str())
    .bind(&payload)
    .bind(unreviewed)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((moved, was, done)))
}

/// Withdraws an undecided proposal (in review or not) for a reason `check` finds under its row's lock (#535), as
/// sloppod: a decision or withdrawal meanwhile waits for it, and one made first leaves it as it is, `check` unrun.
/// `check` returning `None` changes nothing.
pub async fn withdraw_while_undecided<F, Fut>(
    db: &PgPool,
    id: Uuid,
    check: F,
) -> anyhow::Result<Option<ProposalRow>>
where
    F: FnOnce(ProposalRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<String>>>,
{
    let mut tx = db.begin().await?;
    let row: Option<ProposalRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where id = $1 \
         and status in ('pending', 'in_review', 'changes_requested') for update"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(reason) = check(row).await? else {
        return Ok(None);
    };
    let withdrawn: ProposalRow = sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set status = 'withdrawn', reason = $2, decided_by = 'sloppod', decided_at = now() \
         where id = $1 returning {PROPOSAL_COLUMNS}"
    )))
    .bind(id)
    .bind(reason)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(withdrawn))
}

/// Proposals waiting on a decision or on their author, in review or not, of sessions that aren't deleted: what may
/// have to follow what moved under it (#141), or come to conflict with it (#535).
pub async fn undecided_proposals(db: &PgPool) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals p where status in ('pending', 'in_review', 'changes_requested') \
         and exists (select 1 from sessions s where s.id = p.session_id and s.deleted_at is null) \
         order by created_at"
    )))
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The undecided proposals of `kind` whose payload contains `contains` (`@>`), e.g. the marks of a work item.
pub async fn undecided_proposals_containing(
    db: &PgPool,
    kind: &str,
    contains: &Value,
) -> sqlx::Result<Vec<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals p where status in ('pending', 'in_review', 'changes_requested') \
         and kind = $1 and payload @> $2 \
         and exists (select 1 from sessions s where s.id = p.session_id and s.deleted_at is null) \
         order by created_at"
    )))
    .bind(kind)
    .bind(contains)
    .fetch_all(db)
    .await
    .map(readable_rows)
}

/// The proposal a review session reviews.
pub async fn reviewed_proposal(db: &PgPool, session: Uuid) -> sqlx::Result<Option<ProposalRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where review_session_id = $1 \
         order by status in ('in_review', 'changes_requested') desc, created_at desc limit 1"
    )))
    .bind(session)
    .fetch_optional(db)
    .await
}

/// Whether a review session has a proposal it's reviewing now (in review, or waiting on its author for the next
/// round). A reviewer kept after a report (#247) has none until a proposal carries its review over.
pub async fn has_active_review(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists (select 1 from proposals where review_session_id = $1 \
         and status in ('in_review', 'changes_requested'))",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// Takes the lock that claiming a reviewer and retiring it hold, until the end of the transaction.
async fn lock_reviewer(tx: &mut sqlx::PgConnection, reviewer: Uuid) -> sqlx::Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtext($1::text))")
        .bind(reviewer)
        .execute(tx)
        .await
        .map(|_| ())
}

/// Makes `reviewer` the review session of `proposal` if it reviews nothing else now and is neither retired nor
/// stopped, atomically, so two proposals carrying the same review over can't share it and none claims a reviewer
/// that's being deleted (#359). Says whether it did.
pub async fn claim_reviewer(db: &PgPool, proposal: Uuid, reviewer: Uuid) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    lock_reviewer(&mut tx, reviewer).await?;
    let claimed = sqlx::query(
        "update proposals set review_session_id = $2 where id = $1 and not exists (select 1 from proposals \
         where review_session_id = $2 and id <> $1 and status in ('in_review', 'changes_requested')) \
         and exists (select 1 from sessions where id = $2 and deleted_at is null and phase <> 'stopped')",
    )
    .bind(proposal)
    .bind(reviewer)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    Ok(claimed)
}

/// Marks a review session deleted, with its purge started, unless a proposal is reviewing with it now: atomically
/// with [`claim_reviewer`], so a reviewer is either claimed or retired, never claimed and then deleted. Says whether
/// it did.
pub async fn retire_reviewer(db: &PgPool, reviewer: Uuid) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    lock_reviewer(&mut tx, reviewer).await?;
    let retired = sqlx::query(
        "update sessions set deleted_at = now(), purge_started_at = now() where id = $1 and deleted_at is null \
         and not exists (select 1 from proposals where review_session_id = $1 \
           and status in ('in_review', 'changes_requested'))",
    )
    .bind(reviewer)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    Ok(retired)
}

/// Whether a review session has reviewed more than one proposal: its review was carried over (#247), and the report
/// it came from still offers it.
pub async fn reviewer_carried_over(db: &PgPool, reviewer: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("select count(*) > 1 from proposals where review_session_id = $1")
        .bind(reviewer)
        .fetch_one(db)
        .await
}

#[derive(Debug, Clone, FromRow)]
pub struct ReviewRow {
    pub round: i32,
    pub head_sha: String,
    pub replies: Option<String>,
    pub verdict: Option<String>,
    pub summary: Option<String>,
    pub findings: Value,
    pub resolved: Value,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// How long the reviewer has waited for its usage limit in this round, in seconds, not counting a wait still on.
    pub paused_seconds: i64,
    /// When the reviewer's wait for its usage limit that's still on started.
    pub paused_since: Option<DateTime<Utc>>,
    /// Whether its author updated the proposal's title or description during the round (ADR 24).
    pub edited: bool,
}

impl ReviewRow {
    pub fn to_api(&self) -> api::Review {
        api::Review {
            round: self.round,
            head_sha: self.head_sha.clone(),
            replies: self.replies.clone(),
            verdict: self.verdict.clone(),
            summary: self.summary.clone(),
            findings: self.findings.clone(),
            resolved: self.resolved.clone(),
            created_at: self.created_at.to_rfc3339(),
            finished_at: self.finished_at.map(|d| d.to_rfc3339()),
        }
    }
}

const REVIEW_COLUMNS: &str = "round, head_sha, replies, verdict, summary, findings, resolved, created_at, finished_at, paused_seconds, paused_since, edited";

/// A proposal's review rounds, first to last.
pub async fn reviews(db: &PgPool, proposal: Uuid) -> sqlx::Result<Vec<ReviewRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {REVIEW_COLUMNS} from reviews where proposal_id = $1 order by round"
    )))
    .bind(proposal)
    .fetch_all(db)
    .await
}

/// Marks a review round's reviewer as waiting for its usage limit from `at`, unless it already is; kept with the
/// round, so time the runtime is down during the wait counts as waiting too.
pub async fn pause_review(
    db: &PgPool,
    proposal: Uuid,
    round: i32,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "update reviews set paused_since = $3 where proposal_id = $1 and round = $2 and paused_since is null",
    )
    .bind(proposal)
    .bind(round)
    .bind(at)
    .execute(db)
    .await
    .map(|_| ())
}

/// Marks the running review round a reviewer session works on as waiting for its usage limit from `at`, unless it
/// already is; done as the limit hits, so a restart before the round's watcher looks doesn't lose the wait.
pub async fn pause_reviewer(db: &PgPool, reviewer: Uuid, at: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query(
        "update reviews r set paused_since = $2 from proposals p \
         where p.review_session_id = $1 and p.status = 'in_review' and r.proposal_id = p.id \
         and r.verdict is null and r.paused_since is null \
         and r.round = (select max(round) from reviews where proposal_id = p.id)",
    )
    .bind(reviewer)
    .bind(at)
    .execute(db)
    .await
    .map(|_| ())
}

/// Ends a review round's wait for the usage limit at `at`, adding it to the time the round has waited.
pub async fn unpause_review(
    db: &PgPool,
    proposal: Uuid,
    round: i32,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "update reviews set paused_seconds = paused_seconds + greatest(0, extract(epoch from $3 - paused_since))::bigint, \
         paused_since = null where proposal_id = $1 and round = $2 and paused_since is not null",
    )
    .bind(proposal)
    .bind(round)
    .bind(at)
    .execute(db)
    .await
    .map(|_| ())
}

/// Starts the next review round of a proposal, which is no longer unreviewed then; returns its number.
pub async fn start_review_round(
    db: &PgPool,
    proposal: Uuid,
    head_sha: &str,
    replies: Option<&str>,
) -> sqlx::Result<i32> {
    sqlx::query_scalar(
        "with reviewed as (update proposals set unreviewed = null where id = $1 and unreviewed is not null) \
         insert into reviews (proposal_id, round, head_sha, replies) \
         values ($1, coalesce((select max(round) from reviews where proposal_id = $1), 0) + 1, $2, $3) \
         returning round",
    )
    .bind(proposal)
    .bind(head_sha)
    .bind(replies)
    .fetch_one(db)
    .await
}

/// Keeps a review round that ended without a verdict, and why, and says how many of the owner's review rounds in a row
/// had then ended without one, looking at no more than `up_to`: counted back from it until one that passed or asked
/// for changes. `None` if it was kept already. Kept and counted under a lock of the owner's, so two stalls at once
/// each count the streak they make.
pub async fn record_review_stall(
    db: &PgPool,
    proposal: Uuid,
    round: i32,
    owner: &str,
    reason: &str,
    up_to: i64,
) -> sqlx::Result<Option<i64>> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('sloppod.review_stalls:' || $1, 0))",
    )
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    let kept: Option<DateTime<Utc>> = sqlx::query_scalar(
        "insert into review_stalls (proposal_id, round, owner, reason, created_at) \
         values ($1, $2, $3, $4, clock_timestamp()) on conflict do nothing returning created_at",
    )
    .bind(proposal)
    .bind(round)
    .bind(owner)
    .bind(reason)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(at) = kept else {
        return Ok(None);
    };
    let streak = sqlx::query_scalar(
        "with ended as ( \
           (select r.finished_at as at, false as stalled from reviews r \
              join proposals p on p.id = r.proposal_id join sessions s on s.id = p.session_id \
              where s.owner = $1 and r.verdict is not null and r.finished_at <= $3 \
              order by r.finished_at desc limit $2) \
           union all \
           (select created_at, true from review_stalls where owner = $1 and created_at <= $3 \
              order by created_at desc limit $2)), \
         latest as (select at, stalled from ended order by at desc limit $2) \
         select count(*) from (select bool_and(stalled) over (order by at desc) as unbroken from latest) l \
         where unbroken",
    )
    .bind(owner)
    .bind(up_to)
    .bind(at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(streak))
}

/// Records the verdict of a proposal's running review round; `None` if no round is running.
pub async fn finish_review_round(
    db: &PgPool,
    proposal: Uuid,
    verdict: &str,
    summary: &str,
    findings: &Value,
    resolved: &Value,
) -> sqlx::Result<Option<ReviewRow>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "update reviews set verdict = $2, summary = $3, findings = $4, resolved = $5, finished_at = now() \
         where proposal_id = $1 and verdict is null returning {REVIEW_COLUMNS}"
    )))
    .bind(proposal)
    .bind(verdict)
    .bind(summary)
    .bind(findings)
    .bind(resolved)
    .fetch_optional(db)
    .await
}

/// Records the running round's verdict under its proposal's row lock, while the proposal is still in review, after
/// `check` has looked at what it was proposed on: a withdrawal meanwhile waits, so nothing `check` writes to GitHub
/// reaches a proposal that's gone. `check` returns the payload to pin it to instead, the status to move it to instead
/// of leaving that to the caller, and what to hand back; it runs only while a round is running, and an error from it
/// records nothing.
pub async fn finish_review_round_checked<T, F, Fut>(
    db: &PgPool,
    proposal: Uuid,
    verdict: &str,
    summary: &str,
    findings: &Value,
    resolved: &Value,
    check: F,
) -> anyhow::Result<Option<(ReviewRow, ProposalRow, T)>>
where
    F: FnOnce(ProposalRow) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(Option<Value>, Option<ProposalStatus>, T)>>,
{
    let mut tx = db.begin().await?;
    let row: Option<ProposalRow> = sqlx::query_as(AssertSqlSafe(format!(
        "select {PROPOSAL_COLUMNS} from proposals where id = $1 and status = 'in_review' and exists \
         (select 1 from reviews where proposal_id = $1 and verdict is null) for update"
    )))
    .bind(proposal)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (payload, to, done) = check(row).await?;
    let review: ReviewRow = sqlx::query_as(AssertSqlSafe(format!(
        "update reviews set verdict = $2, summary = $3, findings = $4, resolved = $5, finished_at = now() \
         where proposal_id = $1 and verdict is null returning {REVIEW_COLUMNS}"
    )))
    .bind(proposal)
    .bind(verdict)
    .bind(summary)
    .bind(findings)
    .bind(resolved)
    .fetch_one(&mut *tx)
    .await?;
    let row: ProposalRow = sqlx::query_as(AssertSqlSafe(format!(
        "update proposals set payload = coalesce($2, payload), status = coalesce($3, status) where id = $1 \
         returning {PROPOSAL_COLUMNS}"
    )))
    .bind(proposal)
    .bind(payload)
    .bind(to.map(|to| to.as_str()))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((review, row, done)))
}

/// Notes links the user sent a session (#507), as (host, path and query), each open until `expires_at`; one sent
/// again stays open from then.
pub async fn add_links(
    db: &PgPool,
    session: Uuid,
    links: &[(String, String)],
    expires_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (hosts, targets): (Vec<&str>, Vec<&str>) = links
        .iter()
        .map(|(host, target)| (host.as_str(), target.as_str()))
        .unzip();
    sqlx::query(
        "insert into session_links (session_id, host, target, expires_at)
         select $1, host, target, $4 from unnest($2::text[], $3::text[]) as l(host, target)
         on conflict (session_id, host, target) do update set expires_at = greatest(session_links.expires_at, $4)",
    )
    .bind(session)
    .bind(&hosts)
    .bind(&targets)
    .bind(expires_at)
    .execute(db)
    .await
    .map(|_| ())
}

/// The links on `host` a session may still fetch, by their path and query.
pub async fn live_links(db: &PgPool, session: Uuid, host: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "select target from session_links where session_id = $1 and host = $2 and expires_at > now() order by target",
    )
    .bind(session)
    .bind(host)
    .fetch_all(db)
    .await
}

/// The hosts of the links a session may still fetch.
pub async fn linked_hosts(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "select distinct host from session_links where session_id = $1 and expires_at > now() order by host",
    )
    .bind(session)
    .fetch_all(db)
    .await
}

/// A post on a repository's board (ADR 33), as `board_posts` keeps it.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct BoardPost {
    pub id: Uuid,
    pub owner: String,
    pub repo: String,
    /// `session`, `branch`, `pull_request` or `plan`.
    pub kind: String,
    pub session_id: Uuid,
    /// A session post's work item: the one its session is linked to now, read from the work graph, so an item handed
    /// back leaves it. `board_posts.item_id` keeps the one it started for.
    pub item_id: Option<Uuid>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub pull_number: Option<i64>,
    /// `OPEN`, `MERGED` or `CLOSED`, as the pull request watcher last saw it.
    pub pull_state: Option<String>,
    /// A branch's files, or the files and directories a plan touches.
    pub files: Vec<String>,
    /// What a plan says its session means to do.
    pub text: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

const BOARD_COLUMNS: &str = "p.id, p.owner, p.repo, p.kind, p.session_id, \
     case when p.kind = 'session' then (select l.item_id from work_links l where l.kind = 'session' \
       and l.status = 'open' and l.target = p.session_id::text order by l.created_at desc limit 1) end as item_id, p.branch, p.base, p.pull_number, \
     p.pull_state, p.files, p.text, p.created_at, p.updated_at, p.ended_at";

/// Whether post `p` is still on the board: its work hasn't ended, nor has its session (stopped, deleted, settled or
/// archived). A parked session's posts stay.
const BOARD_LIVE: &str = "p.ended_at is null and exists (select 1 from sessions s where s.id = p.session_id \
     and s.phase <> 'stopped' and s.deleted_at is null and s.settled_at is null and s.archived_at is null)";

/// `tree`: the sessions in `$tree_param`'s tree, its root and every session below it (ADR 27).
fn session_tree(param: &str) -> String {
    format!(
        "with recursive up as (select id, parent_id from sessions where id = {param} \
           union all select s.id, s.parent_id from sessions s join up on s.id = up.parent_id), \
         tree as (select id from up where parent_id is null \
           union all select s.id from sessions s join tree on s.parent_id = tree.id)"
    )
}

/// Posts that a session started on `repo`, with the work item it's linked to, if any.
pub async fn post_session_started(
    db: &PgPool,
    owner: &str,
    repo: &str,
    session: Uuid,
    item: Option<Uuid>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into board_posts (id, owner, repo, kind, session_id, item_id) values ($1, $2, lower($3), 'session', $4, $5) \
         on conflict (session_id, repo) where kind = 'session' \
         do update set item_id = coalesce(excluded.item_id, board_posts.item_id), updated_at = now(), ended_at = null",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(repo)
    .bind(session)
    .bind(item)
    .execute(db)
    .await
    .map(|_| ())
}

/// The work item on a session's post on `repo`, once the session has linked itself to one later.
pub async fn post_session_item(
    db: &PgPool,
    repo: &str,
    session: Uuid,
    item: Uuid,
) -> sqlx::Result<bool> {
    sqlx::query(
        "update board_posts set item_id = $3, updated_at = now() \
         where kind = 'session' and repo = lower($1) and session_id = $2",
    )
    .bind(repo)
    .bind(session)
    .bind(item)
    .execute(db)
    .await
    .map(|r| r.rows_affected() > 0)
}

/// Posts the files `branch` changes against `base`. A branch that changes nothing has no post: it's ended, and comes
/// back when a push changes something again.
pub async fn post_branch(
    db: &PgPool,
    owner: &str,
    repo: &str,
    session: Uuid,
    branch: &str,
    base: &str,
    files: &[String],
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into board_posts (id, owner, repo, kind, session_id, branch, base, files, ended_at) \
         values ($1, $2, lower($3), 'branch', $4, $5, $6, $7, case when cardinality($7) = 0 then now() end) \
         on conflict (repo, branch) where kind = 'branch' \
         do update set session_id = excluded.session_id, base = excluded.base, files = excluded.files, updated_at = now(), \
           ended_at = case when cardinality(excluded.files) = 0 then coalesce(board_posts.ended_at, now()) end",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(repo)
    .bind(session)
    .bind(branch)
    .bind(base)
    .bind(files)
    .execute(db)
    .await
    .map(|_| ())
}

/// Ends `branch`'s post, e.g. once the branch is deleted.
pub async fn end_branch_post(db: &PgPool, repo: &str, branch: &str) -> sqlx::Result<()> {
    sqlx::query(
        "update board_posts set ended_at = now(), updated_at = now() \
         where kind = 'branch' and repo = lower($1) and branch = $2 and ended_at is null",
    )
    .bind(repo)
    .bind(branch)
    .execute(db)
    .await
    .map(|_| ())
}

/// A pull request the runtime watches, as the watcher saw it.
pub struct PullSeen<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub session: Uuid,
    pub number: i64,
    pub branch: &'a str,
    pub base: &'a str,
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: &'a str,
}

/// Posts a pull request, and answers its post as it was before, if it had one. One that merged or closed ends, and
/// so do its head branch's post and the plans posted for that branch.
pub async fn post_pull(db: &PgPool, pull: &PullSeen<'_>) -> sqlx::Result<Option<BoardPost>> {
    let mut tx = db.begin().await?;
    let before: Option<BoardPost> = sqlx::query_as(AssertSqlSafe(format!(
        "select {BOARD_COLUMNS} from board_posts p where p.kind = 'pull_request' and p.repo = lower($1) \
         and p.pull_number = $2"
    )))
    .bind(pull.repo)
    .bind(pull.number)
    .fetch_optional(&mut *tx)
    .await?;
    let open = pull.state == "OPEN";
    sqlx::query(
        "insert into board_posts (id, owner, repo, kind, session_id, branch, base, pull_number, pull_state, ended_at) \
         values ($1, $2, lower($3), 'pull_request', $4, $5, $6, $7, $8, case when $9 then null else now() end) \
         on conflict (repo, pull_number) where kind = 'pull_request' \
         do update set branch = excluded.branch, base = excluded.base, pull_state = excluded.pull_state, \
           updated_at = now(), ended_at = case when $9 then null else coalesce(board_posts.ended_at, now()) end",
    )
    .bind(Uuid::now_v7())
    .bind(pull.owner)
    .bind(pull.repo)
    .bind(pull.session)
    .bind(pull.branch)
    .bind(pull.base)
    .bind(pull.number)
    .bind(pull.state)
    .bind(open)
    .execute(&mut *tx)
    .await?;
    if !open {
        sqlx::query(
            "update board_posts set ended_at = now(), updated_at = now() \
             where kind in ('branch', 'plan') and repo = lower($1) and branch = $2 and ended_at is null",
        )
        .bind(pull.repo)
        .bind(pull.branch)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(before)
}

/// The base of the open pull request whose head is `branch`, if there is one on the board.
pub async fn board_pull_base(
    db: &PgPool,
    repo: &str,
    branch: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "select p.base from board_posts p where p.kind = 'pull_request' and p.repo = lower($1) and p.branch = $2 \
         and {BOARD_LIVE} order by p.pull_number desc limit 1"
    )))
    .bind(repo)
    .bind(branch)
    .fetch_optional(db)
    .await
    .map(Option::flatten)
}

/// The posts on the owner's board of `repo` that are still on it, oldest first.
pub async fn board_posts(db: &PgPool, owner: &str, repo: &str) -> sqlx::Result<Vec<BoardPost>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {BOARD_COLUMNS} from board_posts p where p.owner = $1 and p.repo = lower($2) and {BOARD_LIVE} \
         order by p.created_at, p.id"
    )))
    .bind(owner)
    .bind(repo)
    .fetch_all(db)
    .await
}

/// A post on a board by its id, while it's still on it.
pub async fn board_post(db: &PgPool, id: Uuid) -> sqlx::Result<Option<BoardPost>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select {BOARD_COLUMNS} from board_posts p where p.id = $1 and {BOARD_LIVE}"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

/// The repositories with posts on the owner's boards, each with how many sessions post there, by name.
pub async fn board_repos(db: &PgPool, owner: &str) -> sqlx::Result<Vec<(String, i64)>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "select p.repo, count(distinct p.session_id) from board_posts p where p.owner = $1 and {BOARD_LIVE} \
         group by p.repo order by p.repo"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

/// Another session's branch that changes files a session's does (ADR 33).
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct BoardOverlap {
    pub session_id: Uuid,
    pub branch: String,
    /// Its open pull request, if it has one.
    pub pull_number: Option<i64>,
    /// The files both change, by name.
    pub files: Vec<String>,
    /// The work item on the other session's post.
    pub item_id: Option<Uuid>,
}

/// The branches on the owner's board of `repo` that change any of `files`, of sessions outside `session`'s tree.
pub async fn board_overlaps(
    db: &PgPool,
    owner: &str,
    repo: &str,
    session: Uuid,
    files: &[String],
) -> sqlx::Result<Vec<BoardOverlap>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "{} select p.session_id, p.branch, \
           (select pr.pull_number from board_posts pr where pr.kind = 'pull_request' and pr.repo = p.repo \
              and pr.branch = p.branch and pr.ended_at is null order by pr.pull_number desc limit 1) as pull_number, \
           array(select unnest(p.files) intersect select unnest($4::text[]) order by 1) as files, \
           (select l.item_id from work_links l where l.kind = 'session' and l.status = 'open' \
              and l.target = p.session_id::text order by l.created_at desc limit 1) as item_id \
         from board_posts p where p.kind = 'branch' and p.owner = $2 and p.repo = lower($3) and p.files && $4::text[] \
           and {BOARD_LIVE} and p.session_id not in (select id from tree) \
         order by p.session_id, p.branch",
        session_tree("$1")
    )))
    .bind(session)
    .bind(owner)
    .bind(repo)
    .bind(files)
    .fetch_all(db)
    .await
}

/// An active item next to a session's in the graph, with a session on it that posts to the same board (ADR 33).
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct BoardNeighbour {
    pub item_id: Uuid,
    pub title: String,
    pub graph_id: Uuid,
    pub session_id: Uuid,
    /// Whether it blocks the session's item; otherwise they share a parent.
    pub blocks: bool,
}

/// The active items next to `item` (the same parent, or blocking it) that a session outside `session`'s tree is
/// linked to and posts on the owner's board of `repo`.
pub async fn board_neighbours(
    db: &PgPool,
    owner: &str,
    repo: &str,
    session: Uuid,
    item: Uuid,
) -> sqlx::Result<Vec<BoardNeighbour>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "{} select distinct i.id as item_id, i.title, i.graph_id, p.session_id, \
           exists (select 1 from work_edges e where e.blocker_id = i.id and e.blocked_id = me.id) as blocks \
         from work_items me \
         join work_graphs g on g.id = me.graph_id and g.owner = $2 \
         join work_items i on i.graph_id = me.graph_id and i.id <> me.id and i.state = 'active' \
           and (i.parent_id = me.parent_id \
             or exists (select 1 from work_edges e where e.blocker_id = i.id and e.blocked_id = me.id)) \
         join work_links l on l.item_id = i.id and l.kind = 'session' and l.status = 'open' \
         join board_posts p on p.kind = 'session' and p.owner = $2 and p.repo = lower($3) \
           and p.session_id::text = l.target \
         where me.id = $4 and {BOARD_LIVE} and p.session_id not in (select id from tree) \
         order by i.id, p.session_id",
        session_tree("$1")
    )))
    .bind(session)
    .bind(owner)
    .bind(repo)
    .bind(item)
    .fetch_all(db)
    .await
}

/// Records that `session` was told of its overlap with `other`: sharing `files`, and whether their items are
/// neighbours. Says whether that's news to it: another session, more files, or neighbouring items it wasn't told of.
pub async fn board_note_told(
    db: &PgPool,
    session: Uuid,
    other: Uuid,
    files: &[String],
    item: bool,
) -> sqlx::Result<bool> {
    let new: Option<bool> = sqlx::query_scalar(
        "insert into board_notices (session_id, other_id, files, item) values ($1, $2, $3, $4) \
         on conflict (session_id, other_id) do update set \
           files = array(select unnest(board_notices.files) union select unnest(excluded.files) order by 1), \
           item = board_notices.item or excluded.item, updated_at = now() \
         where not (excluded.files <@ board_notices.files) or (excluded.item and not board_notices.item) \
         returning true",
    )
    .bind(session)
    .bind(other)
    .bind(files)
    .bind(item)
    .fetch_optional(db)
    .await?;
    Ok(new.is_some())
}

/// The titles and graphs of the owner's work items among `ids`, for the board to name them.
pub async fn board_items(
    db: &PgPool,
    owner: &str,
    ids: &[Uuid],
) -> sqlx::Result<Vec<(Uuid, String, Uuid)>> {
    sqlx::query_as(
        "select i.id, i.title, i.graph_id from work_items i join work_graphs g on g.id = i.graph_id \
         where i.id = any($1) and g.owner = $2",
    )
    .bind(ids)
    .bind(owner)
    .fetch_all(db)
    .await
}

/// The base `branch` was last read against, whether or not its post is still on the board: none when it never was.
pub async fn branch_post_base(
    db: &PgPool,
    repo: &str,
    branch: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "select base from board_posts where kind = 'branch' and repo = lower($1) and branch = $2",
    )
    .bind(repo)
    .bind(branch)
    .fetch_optional(db)
    .await
    .map(Option::flatten)
}

/// The files `branch`'s post last said it changes, also once the post has ended (e.g. its pull request merged).
pub async fn branch_post_files(
    db: &PgPool,
    repo: &str,
    branch: &str,
) -> sqlx::Result<Option<Vec<String>>> {
    sqlx::query_scalar(
        "select files from board_posts where kind = 'branch' and repo = lower($1) and branch = $2",
    )
    .bind(repo)
    .bind(branch)
    .fetch_optional(db)
    .await
}

/// Posts a plan of `session`'s to the owner's board of `repo`: what it means to do and the files or directories it
/// touches, tied to `branch`, whose pull request ends it.
pub async fn post_plan(
    db: &PgPool,
    owner: &str,
    repo: &str,
    session: Uuid,
    branch: &str,
    text: &str,
    files: &[String],
) -> sqlx::Result<BoardPost> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with p as (insert into board_posts (id, owner, repo, kind, session_id, branch, text, files) \
           values ($1, $2, lower($3), 'plan', $4, $5, $6, $7) returning *) select {BOARD_COLUMNS} from p"
    )))
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(repo)
    .bind(session)
    .bind(branch)
    .bind(text)
    .bind(files)
    .fetch_one(db)
    .await
}

/// Changes a plan `session` posted that's still on the board: what it says, the files it touches, or both. `None`
/// when it has none such.
pub async fn edit_plan(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
    text: Option<&str>,
    files: Option<&[String]>,
) -> sqlx::Result<Option<BoardPost>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with p as (update board_posts p set text = coalesce($3, p.text), files = coalesce($4, p.files), \
           updated_at = now() where p.id = $1 and p.session_id = $2 and p.kind = 'plan' and {BOARD_LIVE} \
           returning *) select {BOARD_COLUMNS} from p"
    )))
    .bind(id)
    .bind(session)
    .bind(text)
    .bind(files)
    .fetch_optional(db)
    .await
}

/// Takes a plan `session` posted off the board; answers it as it was, or `None` when it has none such on it.
pub async fn withdraw_plan(
    db: &PgPool,
    session: Uuid,
    id: Uuid,
) -> sqlx::Result<Option<BoardPost>> {
    sqlx::query_as(AssertSqlSafe(format!(
        "with p as (update board_posts p set ended_at = now(), updated_at = now() \
           where p.id = $1 and p.session_id = $2 and p.kind = 'plan' and {BOARD_LIVE} returning *) \
         select {BOARD_COLUMNS} from p"
    )))
    .bind(id)
    .bind(session)
    .fetch_optional(db)
    .await
}

/// A plan on the board that reaches a session (ADR 33): it touches files the session's branches change, or it comes
/// from a session on an item next to the session's.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct PlanReach {
    pub post_id: Uuid,
    pub session_id: Uuid,
    /// The files the session's branches change that the plan touches, by name.
    pub files: Vec<String>,
    /// The session's item, when the plan's session is on one next to it: its id and graph.
    pub item_id: Option<Uuid>,
    pub graph_id: Option<Uuid>,
    /// The plan's session's item then, and its title.
    pub their_item_id: Option<Uuid>,
    pub their_item_title: Option<String>,
}

/// The sessions plans on the board reach that weren't told of them as they are now: those of one plan (`plan`) or
/// those reaching one session (`session`). `anchor` is the plan's session or that session: sessions in one tree (ADR
/// 27) don't reach each other. A plan touches a file when it names it or a directory it's under.
pub async fn plan_reach(
    db: &PgPool,
    anchor: Uuid,
    plan: Option<Uuid>,
    session: Option<Uuid>,
) -> sqlx::Result<Vec<PlanReach>> {
    let link = |alias: &str, session: &str| {
        format!(
            "{alias}.kind = 'session' and {alias}.status = 'open' and {alias}.target = {session}::text"
        )
    };
    let live = |alias: &str| BOARD_LIVE.replace("p.", &format!("{alias}."));
    sqlx::query_as(AssertSqlSafe(format!(
        "{tree} select * from (select p.id as post_id, t.session_id, \
           array(select distinct f from board_posts b, unnest(b.files) f where b.kind = 'branch' \
             and b.session_id = t.session_id and b.repo = p.repo and {live_b} \
             and exists (select 1 from unnest(p.files) d where f = d or starts_with(f, rtrim(d, '/') || '/')) \
             order by 1) as files, \
           n.item_id, n.graph_id, n.their_item_id, n.their_item_title \
         from board_posts p \
         join (select distinct q.owner, q.repo, q.session_id from board_posts q where {live_q}) t \
           on t.owner = p.owner and t.repo = p.repo and t.session_id <> p.session_id \
         left join lateral (select mine.id as item_id, mine.graph_id, theirs.id as their_item_id, \
             theirs.title as their_item_title \
           from work_links lt join work_items mine on mine.id = lt.item_id \
           join work_links lp on {link_p} join work_items theirs on theirs.id = lp.item_id \
           where {link_t} and theirs.graph_id = mine.graph_id and theirs.id <> mine.id \
             and (theirs.parent_id = mine.parent_id \
               or exists (select 1 from work_edges e where (e.blocker_id = theirs.id and e.blocked_id = mine.id) \
                 or (e.blocker_id = mine.id and e.blocked_id = theirs.id))) \
           order by lt.created_at desc, lp.created_at desc limit 1) n on true \
         left join board_deliveries d on d.post_id = p.id and d.session_id = t.session_id \
         where p.kind = 'plan' and {BOARD_LIVE} and ($2::uuid is null or p.id = $2) \
           and ($3::uuid is null or t.session_id = $3) \
           and not (p.session_id in (select id from tree) and t.session_id in (select id from tree)) \
           and (d.version is null or d.version < p.updated_at)) r \
         where cardinality(r.files) > 0 or r.item_id is not null \
         order by r.post_id, r.session_id",
        tree = session_tree("$1"),
        live_b = live("b"),
        live_q = live("q"),
        link_p = link("lp", "p.session_id"),
        link_t = link("lt", "t.session_id"),
    )))
    .bind(anchor)
    .bind(plan)
    .bind(session)
    .fetch_all(db)
    .await
}

/// Records that `session` was told of plan `post` as it was at `version`.
pub async fn plan_delivered(
    db: &PgPool,
    post: Uuid,
    session: Uuid,
    version: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "insert into board_deliveries (post_id, session_id, version) values ($1, $2, $3) \
         on conflict (post_id, session_id) do update set version = greatest(board_deliveries.version, excluded.version)",
    )
    .bind(post)
    .bind(session)
    .bind(version)
    .execute(db)
    .await
    .map(|_| ())
}

/// Forgets that `session` was told of plan `post` if it wasn't told of it as of `version`, once a change took the
/// plan off its work: it hears of the plan again if its work comes to overlap it. Says whether it forgot, which a
/// delivery of that version, by whatever path, rules out.
pub async fn plan_undelivered(
    db: &PgPool,
    post: Uuid,
    session: Uuid,
    version: DateTime<Utc>,
) -> sqlx::Result<bool> {
    sqlx::query(
        "delete from board_deliveries where post_id = $1 and session_id = $2 and version < $3",
    )
    .bind(post)
    .bind(session)
    .bind(version)
    .execute(db)
    .await
    .map(|r| r.rows_affected() > 0)
}

/// The sessions told of plan `post` that are still running or parked, to hear that it was withdrawn.
pub async fn plan_told(db: &PgPool, post: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select d.session_id from board_deliveries d join sessions s on s.id = d.session_id \
         where d.post_id = $1 and s.phase <> 'stopped' and s.deleted_at is null and s.settled_at is null \
           and s.archived_at is null order by d.session_id",
    )
    .bind(post)
    .fetch_all(db)
    .await
}

/// A session's pod came up from a start or a wake (`why`): its active stretch begins, unless one is going already, e.g.
/// when the runtime places it again after a restart.
pub async fn begin_stretch(db: &PgPool, id: Uuid, why: &str) -> sqlx::Result<()> {
    sqlx::query(
        "update sessions set stretch_started_at = now(), stretch_why = $2 where id = $1 and stretch_started_at is null",
    )
    .bind(id)
    .bind(why)
    .execute(db)
    .await
    .map(|_| ())
}

/// A session parked or stopped: its active stretch ends. Gives when it began and why, if one was going.
pub async fn end_stretch(db: &PgPool, id: Uuid) -> sqlx::Result<Option<(DateTime<Utc>, String)>> {
    sqlx::query_as(
        "with old as (select id, stretch_started_at, stretch_why from sessions \
           where id = $1 and stretch_started_at is not null for update) \
         update sessions s set stretch_started_at = null, stretch_why = null from old where s.id = old.id \
         returning old.stretch_started_at, coalesce(old.stretch_why, '')",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// The MCP servers a session's agent was restarted for and hasn't had yet (`Hub::restart_agent_for`).
pub async fn tools_due(db: &PgPool, id: Uuid) -> sqlx::Result<Vec<String>> {
    let due: Option<Vec<String>> =
        sqlx::query_scalar("select tools_due from sessions where id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(due.unwrap_or_default())
}

pub async fn set_tools_due(db: &PgPool, id: Uuid, due: &[String]) -> sqlx::Result<()> {
    sqlx::query("update sessions set tools_due = $2 where id = $1")
        .bind(id)
        .bind(due)
        .execute(db)
        .await?;
    Ok(())
}
