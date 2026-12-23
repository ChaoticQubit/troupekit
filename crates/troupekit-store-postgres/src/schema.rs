use crate::{PgStore, TEXT, pg};
use tokio_postgres::{IsolationLevel, Transaction};
use troupekit_core::error::CoreError;

/// The migration steps, in order. Step `i` moves a schema from version `i`
/// to `i + 1`. `{s}` stands for the quoted schema name. A released step is
/// never edited: a change is a new step at the end.
pub(crate) const STEPS: &[&str] = &[STEP_1, STEP_2, STEP_3, STEP_4, STEP_5, STEP_6];

const STEP_1: &str = "
CREATE TABLE {s}.checkpoint (
    run_id text NOT NULL,
    step bigint NOT NULL CHECK (step >= 0),
    state bytea NOT NULL,
    PRIMARY KEY (run_id, step)
);
CREATE TABLE {s}.run_head (
    run_id text PRIMARY KEY,
    next_step bigint NOT NULL CHECK (next_step >= 0)
);
CREATE TABLE {s}.branch_write (
    run_id text NOT NULL,
    step bigint NOT NULL CHECK (step >= 0),
    branch integer NOT NULL CHECK (branch >= 0),
    node text NOT NULL,
    write bytea NOT NULL,
    PRIMARY KEY (run_id, step, branch)
);
CREATE TABLE {s}.run_fork (
    child text PRIMARY KEY,
    parent text NOT NULL,
    parent_step bigint NOT NULL CHECK (parent_step >= 0)
);
CREATE INDEX run_fork_parent ON {s}.run_fork (parent, child COLLATE \"C\");
CREATE TABLE {s}.memory_head (
    log text PRIMARY KEY,
    len bigint NOT NULL CHECK (len >= 0)
);
CREATE TABLE {s}.memory_entry (
    log text NOT NULL,
    idx bigint NOT NULL CHECK (idx >= 0),
    message bytea NOT NULL,
    PRIMARY KEY (log, idx)
);
CREATE TABLE {s}.blob_entry (
    path text PRIMARY KEY,
    bytes bytea NOT NULL
);
";

const STEP_2: &str = "
CREATE TABLE {s}.job (
    run_id text PRIMARY KEY,
    state text NOT NULL CHECK (state IN ('pending', 'leased', 'done', 'failed')),
    claim_at_ms bigint,
    token bigint CHECK (token > 0),
    next_due_ms bigint,
    error text,
    attempts bigint NOT NULL CHECK (attempts >= 0)
);
CREATE INDEX job_claim ON {s}.job (claim_at_ms, run_id COLLATE \"C\") WHERE claim_at_ms IS NOT NULL;
CREATE SEQUENCE {s}.lease_token AS bigint MINVALUE 1;
CREATE TABLE {s}.usage_total (
    ledger_key text PRIMARY KEY,
    input_tokens bigint NOT NULL CHECK (input_tokens >= 0),
    output_tokens bigint NOT NULL CHECK (output_tokens >= 0),
    cost_usd_micros bigint NOT NULL CHECK (cost_usd_micros >= 0)
);
CREATE TABLE {s}.usage_hold (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    amount bigint NOT NULL CHECK (amount > 0),
    expires_at_ms bigint NOT NULL
);
CREATE INDEX usage_hold_expiry ON {s}.usage_hold (expires_at_ms);
CREATE TABLE {s}.usage_hold_key (
    hold bigint NOT NULL REFERENCES {s}.usage_hold (id) ON DELETE CASCADE,
    ledger_key text NOT NULL,
    PRIMARY KEY (hold, ledger_key)
);
CREATE INDEX usage_hold_key_key ON {s}.usage_hold_key (ledger_key);
";

const STEP_3: &str = "
CREATE TABLE {s}.vector_index (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 64),
    dims integer NOT NULL CHECK (dims BETWEEN 1 AND 65536),
    mode text NOT NULL CHECK (mode IN ('portable', 'pgvector')),
    embedder text,
    docs bigint NOT NULL DEFAULT 0 CHECK (docs >= 0),
    tokens bigint NOT NULL DEFAULT 0 CHECK (tokens >= 0)
);
CREATE TABLE {s}.chunk (
    key bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    index_id bigint NOT NULL REFERENCES {s}.vector_index (id),
    id text NOT NULL CHECK (length(id) BETWEEN 1 AND 256),
    text text NOT NULL,
    meta jsonb NOT NULL,
    vector bytea NOT NULL,
    tokens integer NOT NULL CHECK (tokens >= 0),
    UNIQUE (index_id, id)
);
CREATE INDEX chunk_meta ON {s}.chunk USING gin (meta jsonb_path_ops);
CREATE TABLE {s}.chunk_term (
    key bigint NOT NULL REFERENCES {s}.chunk (key) ON DELETE CASCADE,
    term text NOT NULL,
    tf integer NOT NULL CHECK (tf > 0),
    PRIMARY KEY (key, term)
);
CREATE INDEX chunk_term_term ON {s}.chunk_term (term, key);
";

const STEP_4: &str = "
CREATE TABLE {s}.usage_op (
    op text NOT NULL CHECK (length(op) BETWEEN 1 AND 512),
    ledger_key text NOT NULL,
    at_ms bigint NOT NULL,
    PRIMARY KEY (op, ledger_key)
);
CREATE INDEX usage_op_at ON {s}.usage_op (at_ms);
";

const STEP_5: &str = "
ALTER TABLE {s}.job ADD COLUMN private boolean NOT NULL DEFAULT false
    CHECK (NOT private OR state = 'failed' OR (state = 'leased' AND next_due_ms IS NULL));
ALTER TABLE {s}.job ADD COLUMN held_error text
    CHECK (held_error IS NULL OR (private AND state = 'leased'));
ALTER TABLE {s}.job ADD COLUMN held_done boolean NOT NULL DEFAULT false
    CHECK (NOT held_done OR (private AND state = 'leased' AND held_error IS NULL));
";

const STEP_6: &str = "
ALTER TABLE {s}.branch_write
    ALTER COLUMN branch TYPE bigint,
    DROP CONSTRAINT branch_write_branch_check,
    ADD CONSTRAINT branch_write_branch_check CHECK (branch BETWEEN 0 AND 4294967295);
";

const APPLICATION: &str = "troupekit";

/// Takes the migration lock for `schema` for the rest of `tx`. Two hosts
/// opening one database at once run each step once. Input: the open
/// transaction and the bare schema name.
async fn lock(tx: &Transaction<'_>, schema: &str) -> Result<(), CoreError> {
    let key = format!("troupekit-migrate:{schema}");
    tx.query_typed(
        "SELECT pg_advisory_xact_lock(hashtext($1))",
        &[(&key, TEXT)],
    )
    .await
    .map_err(pg)?;
    Ok(())
}

/// Reads the schema version, creating the schema and its meta table the
/// first time. Refuses a schema that holds other tables but no meta
/// table, a meta table of another application, and a version above
/// `STEPS.len()`. Input: the locked transaction and the store.
/// Output: the version.
async fn version(tx: &Transaction<'_>, store: &PgStore) -> Result<u32, CoreError> {
    let s = store.schema();
    let name = store.schema_name();
    let exists = tx
        .query_typed_one(
            "SELECT count(*) FROM pg_namespace WHERE nspname = $1",
            &[(&name, TEXT)],
        )
        .await
        .map_err(pg)?
        .try_get::<_, i64>(0)
        .map_err(pg)?;
    if exists == 0 {
        tx.batch_execute(&format!("CREATE SCHEMA {s}"))
            .await
            .map_err(pg)?;
    }
    let meta = tx
        .query_typed_one(
            "SELECT count(*) FROM pg_tables WHERE schemaname = $1 AND tablename = 'troupekit_meta'",
            &[(&name, TEXT)],
        )
        .await
        .map_err(pg)?
        .try_get::<_, i64>(0)
        .map_err(pg)?;
    if meta == 0 {
        let others = tx
            .query_typed_one(
                "SELECT count(*) FROM pg_tables WHERE schemaname = $1",
                &[(&name, TEXT)],
            )
            .await
            .map_err(pg)?
            .try_get::<_, i64>(0)
            .map_err(pg)?;
        if others > 0 {
            return Err(CoreError::Store(format!(
                "schema {name} holds tables that are not troupekit's; pick another schema"
            )));
        }
        tx.batch_execute(&format!(
            "CREATE TABLE {s}.troupekit_meta (key text PRIMARY KEY, value text NOT NULL);
             INSERT INTO {s}.troupekit_meta (key, value) VALUES
                 ('application', '{APPLICATION}'), ('schema_version', '0');"
        ))
        .await
        .map_err(pg)?;
    }
    let rows = tx
        .query_typed(
            &format!("SELECT key, value FROM {s}.troupekit_meta WHERE key IN ('application', 'schema_version')"),
            &[],
        )
        .await
        .map_err(pg)?;
    let mut application = None;
    let mut version = None;
    for row in rows {
        let key: String = row.try_get(0).map_err(pg)?;
        let value: String = row.try_get(1).map_err(pg)?;
        match key.as_str() {
            "application" => application = Some(value),
            _ => version = Some(value),
        }
    }
    if application.as_deref() != Some(APPLICATION) {
        return Err(CoreError::Store(format!(
            "schema {name} belongs to another application"
        )));
    }
    let version: u32 = version.and_then(|v| v.parse().ok()).ok_or_else(|| {
        CoreError::Store(format!(
            "corrupt store: schema {name} has no valid schema_version"
        ))
    })?;
    let newest = STEPS.len() as u32;
    if version > newest {
        return Err(CoreError::Store(format!(
            "schema {name} is at version {version}, newer than this troupekit's {newest}; upgrade troupekit"
        )));
    }
    Ok(version)
}

/// Brings the store's schema to `STEPS.len()`, one transaction per step,
/// each under the migration lock, so a crash leaves a whole version and
/// a second host waits instead of running a step twice. Every pass either
/// returns or raises the version by one, so `STEPS.len() + 1` passes
/// always suffice. Input: the store. Output: the final version.
pub(crate) async fn migrate(store: &PgStore) -> Result<u32, CoreError> {
    let newest = STEPS.len() as u32;
    let mut client = store.client().await?;
    for _ in 0..=newest {
        let tx = store
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        lock(&tx, store.schema_name()).await?;
        let at = version(&tx, store).await?;
        if at == newest {
            tx.commit().await.map_err(pg)?;
            return Ok(at);
        }
        let step = STEPS[at as usize].replace("{s}", store.schema());
        tx.batch_execute(&step).await.map_err(pg)?;
        let next = (at + 1).to_string();
        let updated = tx
            .execute_typed(
                &format!(
                    "UPDATE {}.troupekit_meta SET value = $1 WHERE key = 'schema_version'",
                    store.schema()
                ),
                &[(&next, TEXT)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(updated, 1);
        tx.commit().await.map_err(pg)?;
    }
    unreachable!("each pass raises the version, so the loop returns by pass STEPS.len() + 1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio_postgres::{Client, NoTls};
    use troupekit_core::ids::RunId;
    use troupekit_core::secret::Secret;
    use troupekit_core::store::{BranchWrite, CheckpointStore};

    const STEPS_BEFORE_BIGINT_BRANCH: usize = 5;

    async fn schema_before(client: &Client, schema: &str, run: RunId) {
        let steps = STEPS[..STEPS_BEFORE_BIGINT_BRANCH]
            .concat()
            .replace("{s}", schema);
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; \
                 CREATE TABLE {schema}.troupekit_meta (key text PRIMARY KEY, value text NOT NULL); \
                 INSERT INTO {schema}.troupekit_meta VALUES \
                     ('application', '{APPLICATION}'), \
                     ('schema_version', '{STEPS_BEFORE_BIGINT_BRANCH}'); \
                 {steps} \
                 INSERT INTO {schema}.run_head (run_id, next_step) VALUES ('{run}', 0); \
                 INSERT INTO {schema}.branch_write (run_id, step, branch, node, write) VALUES \
                     ('{run}', 1, 2147483647, 'b', '2'), ('{run}', 1, 0, 'a', '1');"
            ))
            .await
            .unwrap();
    }

    async fn branch_checks(client: &Client, schema: &str) -> Vec<String> {
        client
            .query(
                &format!(
                    "SELECT conname::text FROM pg_constraint \
                     WHERE contype = 'c' AND conrelid = '{schema}.branch_write'::regclass \
                     AND pg_get_constraintdef(oid) LIKE '%branch%' ORDER BY conname"
                ),
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn assert_branch_is_held_to_u32(client: &Client, schema: &str) {
        for outside in [-1_i64, i64::from(u32::MAX) + 1] {
            let refused = client
                .execute(
                    &format!(
                        "UPDATE {schema}.branch_write SET branch = {outside} WHERE branch = 0"
                    ),
                    &[],
                )
                .await
                .expect_err(&format!("branch {outside} was accepted"));
            assert_eq!(
                refused.code(),
                Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION)
            );
        }
        assert_eq!(
            branch_checks(client, schema).await,
            ["branch_write_branch_check"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_schema_with_integer_branches_keeps_its_rows_and_takes_every_u32() {
        let case = "a_schema_with_integer_branches_keeps_its_rows_and_takes_every_u32";
        let Ok(url) = std::env::var("TROUPEKIT_PG_URL") else {
            assert!(
                std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
                "{case}: TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
            );
            std::io::stderr()
                .write_all(format!("SKIP {case}: TROUPEKIT_PG_URL is not set\n").as_bytes())
                .unwrap();
            return;
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!("t_upgrade_{}_{nanos}", std::process::id());
        let run = RunId::new();
        let (client, conn) = tokio_postgres::connect(&url, NoTls)
            .await
            .unwrap_or_else(|_| panic!("{case}: cannot connect to TROUPEKIT_PG_URL"));
        let task = tokio::spawn(conn);
        schema_before(&client, &schema, run).await;
        assert_eq!(
            branch_checks(&client, &schema).await,
            ["branch_write_branch_check"]
        );

        let store = PgStore::builder()
            .url(Secret::new(url).unwrap())
            .schema(&schema)
            .open()
            .await
            .unwrap();

        let mut want = vec![
            BranchWrite::new(0, "a", 1.into()),
            BranchWrite::new(i32::MAX.unsigned_abs(), "b", 2.into()),
        ];
        assert_eq!(store.branch_writes(run, 1).await.unwrap(), want);
        want.push(BranchWrite::new(u32::MAX, "c", 3.into()));
        assert!(store.save_branch(run, 1, want[2].clone()).await.unwrap());
        assert_eq!(store.branch_writes(run, 1).await.unwrap(), want);
        assert_branch_is_held_to_u32(&client, &schema).await;
        assert_eq!(store.branch_writes(run, 1).await.unwrap(), want);
        drop(client);
        task.await.unwrap().unwrap();
    }
}
