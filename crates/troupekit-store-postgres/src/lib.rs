//! Postgres storage for Troupekit. One `PgStore` over one Postgres database
//! (Postgres, Supabase, Neon, RDS or self-hosted) implements
//! `CheckpointStore`, `MemoryLog`, `BlobStore`, `JobQueue` and
//! `UsageLedger`, with spend holds, so runs on several hosts share one
//! durable state and one set of spend caps. Tables live in their own schema, `troupekit` by
//! default. Credentials are `Secret`s and never reach errors or traces.
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

mod ledger;
mod queue;
mod schema;
mod stores;
mod tls;
mod vectors;

use deadpool_postgres::{
    Manager, ManagerConfig, Object, Pool, PoolError, RecyclingMethod, Runtime,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Config, IsolationLevel, NoTls, Row, Transaction};
use troupekit_core::clock::Clock;
use troupekit_core::error::CoreError;
use troupekit_core::secret::Secret;
use troupekit_core::store::next_ledger_id;

pub use tls::Tls;
pub use vectors::{PgVectorSettings, PgVectors, VectorMode};

/// The schema version this troupekit writes and reads up to. It equals the
/// number of migration steps. A database at a higher version is refused, a
/// database at a lower one is migrated on open.
pub const SCHEMA_VERSION: u32 = schema::STEPS.len() as u32;
const _: () = assert!(SCHEMA_VERSION > 0);

const BYTES_LIMIT_POSTGRES: u64 = 1_000_000_000;
const STATE_BYTES_MAX_DEFAULT: u64 = 64 * 1024 * 1024;
const BLOB_BYTES_MAX_DEFAULT: u64 = 64 * 1024 * 1024;
const HISTORY_STEPS_MAX_DEFAULT: u64 = 100_000;
const HISTORY_BYTES_MAX_DEFAULT: u64 = 1024 * 1024 * 1024;
const HOLD_MS_DEFAULT: u64 = 3_600_000;
const POOL_SIZE_DEFAULT: usize = 8;
const POOL_SIZE_MAX: usize = 1024;
const STATEMENT_TIMEOUT_MS_DEFAULT: u32 = 30_000;
const CONNECT_TIMEOUT_MS_DEFAULT: u32 = 10_000;
const KEEPALIVE_IDLE_S: u64 = 30;
const KEEPALIVE_INTERVAL_S: u64 = 3;
const KEEPALIVE_RETRIES: u32 = 10;
const TCP_USER_TIMEOUT_S: u64 = 60;
const _: () = assert!(
    KEEPALIVE_IDLE_S + KEEPALIVE_INTERVAL_S * KEEPALIVE_RETRIES as u64 == TCP_USER_TIMEOUT_S
);
const SCHEMA_DEFAULT: &str = "troupekit";
const SCHEMA_NAME_MAX: usize = 63;
const APPLICATION_NAME: &str = "troupekit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) state_bytes_max: u64,
    pub(crate) blob_bytes_max: u64,
    pub(crate) history_steps_max: u64,
    pub(crate) history_bytes_max: u64,
    pub(crate) branch_write_bytes_max: Option<u64>,
}

impl Limits {
    /// Returns the largest branch write `save_branch` accepts, in bytes:
    /// the explicit setting, else `state_bytes_max`, so a branch write is
    /// never larger than the checkpoint it becomes part of.
    pub(crate) fn branch_write_bytes(&self) -> u64 {
        self.branch_write_bytes_max.unwrap_or(self.state_bytes_max)
    }
}

/// Settings for `PgStore`, each with a safe default: TLS with the
/// certificate chain and host name checked for every host that is not
/// local, schema `troupekit`, 8 pooled connections, a 30 s statement
/// timeout, a 10 s connect timeout, the database clock, and the same size
/// caps as the SQLite store. `open` validates them, connects and migrates.
#[derive(Clone)]
pub struct PgStoreBuilder {
    url: Option<Secret>,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    user: Option<String>,
    password: Option<Secret>,
    schema: String,
    tls: Option<Tls>,
    tls_roots: Vec<Vec<u8>>,
    pool_size: usize,
    statement_timeout_ms: u32,
    connect_timeout_ms: u32,
    clock: Option<Arc<dyn Clock>>,
    limits: Limits,
    hold_ms: u64,
}

impl std::fmt::Debug for PgStoreBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStoreBuilder")
            .field("backend", &"postgres")
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

impl PgStoreBuilder {
    /// Takes every connection setting from a `postgres://` URL, kept as a
    /// secret because it can hold the password. `database`, `user` and
    /// `password` override the URL's values; `host` and `port` with a URL
    /// are refused at `open`, because the driver would add them as further
    /// hosts. `sslmode=disable` is refused for a host that is not local.
    /// Returns the builder.
    pub fn url(mut self, url: Secret) -> Self {
        self.url = Some(url);
        self
    }

    /// Sets the server host name, IP address or Unix socket folder.
    /// Defaults to the URL's host. Returns the builder.
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    /// Sets the server port. Defaults to the URL's port, else 5432.
    /// Returns the builder.
    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Sets the database name. Defaults to the URL's database, else the
    /// user name. Returns the builder.
    pub fn database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    /// Sets the login role. Defaults to the URL's user. Returns the builder.
    pub fn user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    /// Sets the login password. It is sent only to the server, through
    /// SCRAM, and never appears in an error, a trace or `Debug`.
    /// Returns the builder.
    pub fn password(mut self, password: Secret) -> Self {
        self.password = Some(password);
        self
    }

    /// Sets the schema that holds troupekit's tables. Defaults to
    /// `troupekit`, never `public`. Lowercase ASCII letters, digits and
    /// `_`, starting with a letter or `_`, at most 63 bytes; `open` refuses
    /// anything else. Returns the builder.
    pub fn schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = schema.into();
        self
    }

    /// Sets the TLS mode. Defaults to `Tls::Require` for every host that is
    /// not local and `Tls::Disable` for localhost, loopback addresses and
    /// Unix sockets. `Tls::Disable` for any other host is refused at `open`.
    /// Returns the builder.
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Trusts the PEM certificates in `pem` as the only roots, in place of
    /// the platform's, for a server signed by a private CA (Supabase, RDS).
    /// May be called more than once. Returns the builder.
    pub fn tls_root_pem(mut self, pem: impl Into<Vec<u8>>) -> Self {
        self.tls_roots.push(pem.into());
        self
    }

    /// Sets how many connections the pool keeps open at most. Defaults to
    /// 8; `open` refuses 0 and anything above 1024. Returns the builder.
    pub fn pool_size(mut self, size: usize) -> Self {
        self.pool_size = size;
        self
    }

    /// Sets the longest one statement may run, in ms. Defaults to 30 000;
    /// `open` refuses 0 and anything above `i32::MAX`. Returns the builder.
    pub fn statement_timeout_ms(mut self, ms: u32) -> Self {
        self.statement_timeout_ms = ms;
        self
    }

    /// Sets the longest a connect or a wait for a free pooled connection
    /// may take, in ms. Defaults to 10 000; `open` refuses 0.
    /// Returns the builder.
    pub fn connect_timeout_ms(mut self, ms: u32) -> Self {
        self.connect_timeout_ms = ms;
        self
    }

    /// Replaces the database clock with `clock`, for tests only: every
    /// process sharing the database must then share one clock, or leases
    /// and holds expire at different times. Returns the builder.
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Sets how long a spend hold lasts, in ms. A hold counts against its
    /// caps from `hold` until `release` or `settle`, or until it expires
    /// by the database clock, so a host that dies mid-call frees the room
    /// after this long. Defaults to one hour; `open` refuses 0 and
    /// anything above `i64::MAX`. Returns the builder.
    pub fn hold_ms(mut self, ms: u64) -> Self {
        self.hold_ms = ms;
        self
    }

    /// Sets the largest checkpoint state, in bytes. Defaults to 64 MiB;
    /// `open` refuses 0 and anything above 1 GB. Returns the builder.
    pub fn max_state_bytes(mut self, bytes: u64) -> Self {
        self.limits.state_bytes_max = bytes;
        self
    }

    /// Sets the largest blob, in bytes. Defaults to 64 MiB; `open` refuses
    /// 0 and anything above 1 GB. Returns the builder.
    pub fn max_blob_bytes(mut self, bytes: u64) -> Self {
        self.limits.blob_bytes_max = bytes;
        self
    }

    /// Sets how many steps `history`, `branch_writes` and `forks` return
    /// at most. Defaults to 100 000; `open` refuses 0. Returns the builder.
    pub fn max_history_steps(mut self, steps: u64) -> Self {
        self.limits.history_steps_max = steps;
        self
    }

    /// Sets how many state bytes `history` returns at most. Defaults to
    /// 1 GiB; `open` refuses 0. Returns the builder.
    pub fn max_history_bytes(mut self, bytes: u64) -> Self {
        self.limits.history_bytes_max = bytes;
        self
    }

    /// Sets the largest branch write, node name included, in bytes.
    /// Defaults to `max_state_bytes`; `open` refuses 0 and anything above
    /// 1 GB. Returns the builder.
    pub fn max_branch_write_bytes(mut self, bytes: u64) -> Self {
        self.limits.branch_write_bytes_max = Some(bytes);
        self
    }

    /// Validates the settings, connects with the TLS mode they ask for,
    /// creates the schema when missing, refuses a foreign or newer schema
    /// and migrates an older one. Needs a tokio runtime. Output: the store,
    /// or `CoreError::Store` whose text holds no credential or host.
    ///
    /// What is bounded: a wait for a free pooled connection and the opening
    /// of one, each by `connect_timeout_ms`; a statement the server runs, by
    /// `statement_timeout_ms`; and a TCP server or network that has gone
    /// away, by these socket settings:
    ///
    /// - `keepalives_idle` 30 s, `keepalives_interval` 3 s and
    ///   `keepalives_retries` 10, so a silent connection with nothing left
    ///   to send is dropped after about 60 s. Windows does not get the
    ///   retry count from the driver and uses its own.
    /// - `tcp_user_timeout` 60 s, on Linux only, so data the peer never
    ///   acknowledges drops the connection after about 60 s. On macOS and
    ///   Windows no bound is promised for that case.
    ///
    /// A value in the URL wins. The URL gives each in seconds, so
    /// `tcp_user_timeout` is not in the milliseconds libpq uses. The driver
    /// cannot tell `keepalives_idle=7200`, its own default, from no value,
    /// and ignores 0 for the idle time, the interval and `tcp_user_timeout`.
    /// `keepalives=0` turns the probes off. Unix sockets get none of these.
    ///
    /// Not bounded: a proxy or pooler that keeps the connection alive and
    /// never answers.
    pub async fn open(self) -> Result<PgStore, CoreError> {
        validate(&self)?;
        let mut config = self.config()?;
        let tls = tls::mode(&mut config, self.tls)?;
        let manager_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match tls {
            Tls::Disable => Manager::from_config(config, NoTls, manager_config),
            Tls::Require => {
                Manager::from_config(config, tls::connector(&self.tls_roots)?, manager_config)
            }
        };
        let wait = Duration::from_millis(u64::from(self.connect_timeout_ms));
        let pool = Pool::builder(manager)
            .max_size(self.pool_size)
            .wait_timeout(Some(wait))
            .create_timeout(Some(wait))
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|_| CoreError::Store("postgres: cannot build the connection pool".into()))?;
        let store = PgStore {
            ledger_id: next_ledger_id(),
            inner: Arc::new(Inner {
                pool,
                schema: format!("\"{}\"", self.schema),
                schema_name: self.schema,
                database: self.database,
                statement_timeout_ms: self.statement_timeout_ms,
                clock: self.clock,
                limits: self.limits,
                hold_ms: i64::try_from(self.hold_ms).expect("validate bounds hold_ms"),
            }),
        };
        let version = schema::migrate(&store).await?;
        assert_eq!(version, SCHEMA_VERSION);
        Ok(store)
    }

    /// Builds the driver config: the URL first, the setters over it, then
    /// the fixed settings. Output: the config, or `CoreError::Store` that
    /// never echoes the URL.
    fn config(&self) -> Result<Config, CoreError> {
        if self.url.is_some() && (self.host.is_some() || self.port.is_some()) {
            return Err(CoreError::Store(
                "postgres: set host and port in the url or with the setters, not both".into(),
            ));
        }
        let mut config = match &self.url {
            Some(url) => Config::from_str(url.expose()).map_err(|_| {
                CoreError::Store("postgres: the connection url is not valid".into())
            })?,
            None => Config::new(),
        };
        if let Some(host) = &self.host {
            config.host(host);
        }
        if let Some(port) = self.port {
            config.port(port);
        }
        if let Some(database) = &self.database {
            config.dbname(database);
        }
        if let Some(user) = &self.user {
            config.user(user);
        }
        if let Some(password) = &self.password {
            config.password(password.expose());
        }
        if config.get_hosts().is_empty() {
            return Err(CoreError::Store("postgres: no host is set".into()));
        }
        if config.get_user().is_none() {
            return Err(CoreError::Store("postgres: no user is set".into()));
        }
        config.application_name(APPLICATION_NAME);
        config.connect_timeout(Duration::from_millis(u64::from(self.connect_timeout_ms)));
        bound_dead_peer(&mut config);
        Ok(config)
    }
}

/// Sets each socket setting that notices a dead peer, unless the URL set it.
/// The idle time has no unset state, so the driver's default counts as unset.
fn bound_dead_peer(config: &mut Config) {
    if config.get_keepalives_idle() == Config::new().get_keepalives_idle() {
        config.keepalives_idle(Duration::from_secs(KEEPALIVE_IDLE_S));
    }
    if config.get_keepalives_interval().is_none() {
        config.keepalives_interval(Duration::from_secs(KEEPALIVE_INTERVAL_S));
    }
    if config.get_keepalives_retries().is_none() {
        config.keepalives_retries(KEEPALIVE_RETRIES);
    }
    if config.get_tcp_user_timeout().is_none() {
        config.tcp_user_timeout(Duration::from_secs(TCP_USER_TIMEOUT_S));
    }
}

/// Refuses settings `open` cannot honour. Input: the builder. Output:
/// `Ok`, or `CoreError::Store` naming the setting and its range.
fn validate(b: &PgStoreBuilder) -> Result<(), CoreError> {
    if b.schema == "public" {
        return Err(CoreError::Store(
            "schema must not be public: Supabase exposes it through its REST API".into(),
        ));
    }
    if !valid_schema(&b.schema) {
        return Err(CoreError::Store(format!(
            "schema must be 1 to {SCHEMA_NAME_MAX} lowercase ASCII letters, digits or _, not starting with a digit"
        )));
    }
    if b.pool_size == 0 || b.pool_size > POOL_SIZE_MAX {
        return Err(CoreError::Store(format!(
            "pool_size must be 1 to {POOL_SIZE_MAX}, got {}",
            b.pool_size
        )));
    }
    if b.statement_timeout_ms == 0 || i32::try_from(b.statement_timeout_ms).is_err() {
        return Err(CoreError::Store(format!(
            "statement_timeout_ms must be 1 to {}, got {}",
            i32::MAX,
            b.statement_timeout_ms
        )));
    }
    if b.hold_ms == 0 || i64::try_from(b.hold_ms).is_err() {
        return Err(CoreError::Store(format!(
            "hold_ms must be 1 to {}, got {}",
            i64::MAX,
            b.hold_ms
        )));
    }
    if b.connect_timeout_ms == 0 {
        return Err(CoreError::Store(
            "connect_timeout_ms must be at least 1".into(),
        ));
    }
    for (name, value) in [
        ("max_state_bytes", b.limits.state_bytes_max),
        ("max_blob_bytes", b.limits.blob_bytes_max),
        ("max_branch_write_bytes", b.limits.branch_write_bytes()),
    ] {
        if value == 0 || value > BYTES_LIMIT_POSTGRES {
            return Err(CoreError::Store(format!(
                "{name} must be 1 to {BYTES_LIMIT_POSTGRES}, got {value}"
            )));
        }
    }
    if b.limits.history_steps_max == 0 {
        return Err(CoreError::Store(
            "max_history_steps must be at least 1".into(),
        ));
    }
    if b.limits.history_bytes_max == 0 {
        return Err(CoreError::Store(
            "max_history_bytes must be at least 1".into(),
        ));
    }
    Ok(())
}

/// Tells whether `name` is a schema name the store quotes safely: 1 to 63
/// bytes of `[a-z0-9_]`, not starting with a digit, and not `public`,
/// which Supabase exposes through its REST API.
fn valid_schema(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= SCHEMA_NAME_MAX
        && name != "public"
        && (first.is_ascii_lowercase() || first == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

struct Inner {
    pool: Pool,
    schema: String,
    schema_name: String,
    database: Option<String>,
    statement_timeout_ms: u32,
    clock: Option<Arc<dyn Clock>>,
    limits: Limits,
    hold_ms: i64,
}

/// A troupekit store in one Postgres database. Cheap to clone: clones share
/// one connection pool, so open one store per database. Each clone, and each
/// store opened on the same database, is a ledger of its own in this
/// process: routes that must share unwritten spend take one `Arc` of it.
pub struct PgStore {
    inner: Arc<Inner>,
    ledger_id: u64,
}

impl Clone for PgStore {
    /// Shares everything but the ledger id, so callers of two clones share
    /// no admission turn and no route pool in this process.
    fn clone(&self) -> PgStore {
        PgStore {
            inner: Arc::clone(&self.inner),
            ledger_id: next_ledger_id(),
        }
    }
}

impl std::fmt::Debug for PgStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStore")
            .field("backend", &"postgres")
            .field("database", &self.inner.database)
            .finish_non_exhaustive()
    }
}

impl PgStore {
    /// Starts a builder with every setting at its default and no
    /// connection settings. Nothing connects until `open`.
    /// Output: the builder.
    pub fn builder() -> PgStoreBuilder {
        PgStoreBuilder {
            url: None,
            host: None,
            port: None,
            database: None,
            user: None,
            password: None,
            schema: SCHEMA_DEFAULT.into(),
            tls: None,
            tls_roots: Vec::new(),
            pool_size: POOL_SIZE_DEFAULT,
            statement_timeout_ms: STATEMENT_TIMEOUT_MS_DEFAULT,
            connect_timeout_ms: CONNECT_TIMEOUT_MS_DEFAULT,
            clock: None,
            limits: Limits {
                state_bytes_max: STATE_BYTES_MAX_DEFAULT,
                blob_bytes_max: BLOB_BYTES_MAX_DEFAULT,
                history_steps_max: HISTORY_STEPS_MAX_DEFAULT,
                history_bytes_max: HISTORY_BYTES_MAX_DEFAULT,
                branch_write_bytes_max: None,
            },
            hold_ms: HOLD_MS_DEFAULT,
        }
    }

    /// Opens the database at `url` with every other setting at its default.
    /// Same as `PgStore::builder().url(url).open()`.
    /// Output: the store, or `CoreError::Store`.
    pub async fn open(url: Secret) -> Result<PgStore, CoreError> {
        Self::builder().url(url).open().await
    }

    /// Returns the time leases and holds use, in ms since the Unix epoch:
    /// the database's `clock_timestamp()`, or the clock set with
    /// `PgStoreBuilder::clock`. One time for every host, so a host's own
    /// clock skew never moves an expiry. Output: the time or a store error.
    pub async fn now_ms(&self) -> Result<i64, CoreError> {
        if let Some(clock) = &self.inner.clock {
            return Ok(clock.now_ms());
        }
        let rows = self
            .one(
                "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
                &[],
                true,
            )
            .await?;
        assert_eq!(rows.len(), 1);
        rows[0].try_get::<_, i64>(0).map_err(pg)
    }

    pub(crate) fn limits(&self) -> Limits {
        self.inner.limits
    }

    pub(crate) fn hold_ms(&self) -> i64 {
        self.inner.hold_ms
    }

    /// Reads the time leases and holds use inside `tx`, by the same rule as
    /// `now_ms`. Input: the open transaction. Output: ms since the epoch.
    pub(crate) async fn now_in(&self, tx: &Transaction<'_>) -> Result<i64, CoreError> {
        if let Some(clock) = &self.inner.clock {
            return Ok(clock.now_ms());
        }
        tx.query_typed_one(
            "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
            &[],
        )
        .await
        .map_err(pg)?
        .try_get::<_, i64>(0)
        .map_err(pg)
    }

    /// Returns the quoted schema name, ready to prefix a table name.
    pub(crate) fn schema(&self) -> &str {
        &self.inner.schema
    }

    pub(crate) fn schema_name(&self) -> &str {
        &self.inner.schema_name
    }

    /// Takes a pooled connection. Output: the connection, or
    /// `CoreError::Store` naming the pool failure without its cause text.
    pub(crate) async fn client(&self) -> Result<Object, CoreError> {
        self.inner.pool.get().await.map_err(pool_error)
    }

    /// Starts a transaction on `client` with this store's statement
    /// timeout, set with `SET LOCAL` so it ends with the transaction and
    /// no session state outlives it. Input: the connection, the isolation
    /// level and whether it only reads. Output: the transaction.
    pub(crate) async fn begin<'a>(
        &self,
        client: &'a mut Client,
        isolation: IsolationLevel,
        read_only: bool,
    ) -> Result<Transaction<'a>, CoreError> {
        let tx = client
            .build_transaction()
            .isolation_level(isolation)
            .read_only(read_only)
            .start()
            .await
            .map_err(pg)?;
        let timeout = self.inner.statement_timeout_ms;
        assert!(timeout > 0 && i32::try_from(timeout).is_ok());
        tx.batch_execute(&format!("SET LOCAL statement_timeout = {timeout}"))
            .await
            .map_err(pg)?;
        Ok(tx)
    }

    /// Runs one statement in its own transaction, so the statement timeout
    /// applies to it too. Input: the SQL, its typed binds and whether it
    /// only reads. Output: the rows it returns, empty for a plain write.
    pub(crate) async fn one(
        &self,
        sql: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
        read_only: bool,
    ) -> Result<Vec<Row>, CoreError> {
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, read_only)
            .await?;
        let rows = tx.query_typed(sql, params).await.map_err(pg)?;
        tx.commit().await.map_err(pg)?;
        Ok(rows)
    }
}

/// Maps a driver error to `CoreError::Store`. A server error gives only its
/// SQLSTATE code, because its message and detail can quote stored values;
/// any other error gives the driver's own fixed text, never its cause.
/// Input: the error. Output: the store error.
pub(crate) fn pg(e: tokio_postgres::Error) -> CoreError {
    match e.code() {
        Some(code) => match code.code() {
            "28P01" | "28000" => CoreError::Store(format!(
                "postgres: login refused (SQLSTATE {})",
                code.code()
            )),
            "57014" => CoreError::Store("postgres: statement timeout (SQLSTATE 57014)".into()),
            "22003" => CoreError::Store("postgres: a total would overflow (SQLSTATE 22003)".into()),
            "40P01" => {
                CoreError::Store("postgres: deadlock, nothing was written (SQLSTATE 40P01)".into())
            }
            other => CoreError::Store(format!("postgres: SQLSTATE {other}")),
        },
        None => CoreError::Store(format!("postgres: {e}")),
    }
}

/// Maps a pool error to `CoreError::Store` with the same rule as `pg`.
/// Input: the error. Output: the store error.
fn pool_error(e: PoolError) -> CoreError {
    match e {
        PoolError::Backend(e) => pg(e),
        PoolError::Timeout(_) => {
            CoreError::Store("postgres: timed out waiting for a connection".into())
        }
        PoolError::Closed => CoreError::Store("postgres: the connection pool is closed".into()),
        _ => CoreError::Store("postgres: cannot get a connection".into()),
    }
}

/// The parameter type of a `text` bind, for `query_typed`.
pub(crate) const TEXT: Type = Type::TEXT;
/// The parameter type of a `bigint` bind, for `query_typed`.
pub(crate) const INT8: Type = Type::INT8;
/// The parameter type of a `text[]` bind, for `query_typed`.
pub(crate) const TEXT_ARRAY: Type = Type::TEXT_ARRAY;
/// The parameter type of an `integer[]` bind, for `query_typed`.
pub(crate) const INT4_ARRAY: Type = Type::INT4_ARRAY;
/// The parameter type of a `bigint[]` bind, for `query_typed`.
pub(crate) const INT8_ARRAY: Type = Type::INT8_ARRAY;
/// The parameter type of a `bytea` bind, for `query_typed`.
pub(crate) const BYTEA: Type = Type::BYTEA;
/// The parameter type of a `boolean` bind, for `query_typed`.
pub(crate) const BOOL: Type = Type::BOOL;

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "canary-pw-6f1d";

    fn err(r: Result<PgStore, CoreError>) -> String {
        r.map(|_| ()).unwrap_err().to_string()
    }

    #[tokio::test]
    async fn plaintext_to_a_remote_host_is_refused_without_echoing_it() {
        let url = format!("postgres://app:{CANARY}@db.example.com/app?sslmode=disable");
        let msg = err(PgStore::open(Secret::new(url).unwrap()).await);
        assert!(msg.contains("TLS"), "{msg}");
        assert!(!msg.contains(CANARY) && !msg.contains("example"), "{msg}");
        let msg = err(PgStore::builder()
            .host("10.0.0.7")
            .user("app")
            .password(Secret::new(CANARY.into()).unwrap())
            .tls(Tls::Disable)
            .open()
            .await);
        assert!(
            msg.contains("TLS") && !msg.contains(CANARY) && !msg.contains("10.0"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn a_bad_url_is_refused_without_echoing_it() {
        let msg = err(PgStore::open(
            Secret::new(format!("postgres://a:{CANARY}@h:notaport/db")).unwrap(),
        )
        .await);
        assert_eq!(
            msg,
            "store error: postgres: the connection url is not valid"
        );
    }

    #[tokio::test]
    async fn a_url_with_host_or_port_setters_is_refused() {
        let url = || Secret::new("postgres://u@db.example.com/app".into()).unwrap();
        for b in [
            PgStore::builder().url(url()).host("other"),
            PgStore::builder().url(url()).port(6543),
        ] {
            assert!(err(b.open().await).contains("not both"));
        }
    }

    #[test]
    fn debug_shows_the_backend_and_database_only() {
        let b = PgStore::builder()
            .url(Secret::new(format!("postgres://u:{CANARY}@db.example.com/app")).unwrap())
            .host("db.example.com")
            .user("troupe")
            .database("app")
            .password(Secret::new(CANARY.into()).unwrap());
        let text = format!("{b:?}");
        assert_eq!(
            text,
            "PgStoreBuilder { backend: \"postgres\", database: Some(\"app\"), .. }"
        );
    }

    #[tokio::test]
    async fn settings_out_of_range_are_refused_before_connecting() {
        let base = || PgStore::builder().host("localhost").user("u");
        for (b, needle) in [
            (base().schema("public"), "schema"),
            (base().schema("Bad\"name"), "schema"),
            (base().schema("9x"), "schema"),
            (base().schema("a".repeat(64)), "schema"),
            (base().pool_size(0), "pool_size"),
            (base().statement_timeout_ms(0), "statement_timeout_ms"),
            (
                base().statement_timeout_ms(u32::MAX),
                "statement_timeout_ms",
            ),
            (base().connect_timeout_ms(0), "connect_timeout_ms"),
            (base().max_state_bytes(0), "max_state_bytes"),
            (
                base().max_blob_bytes(BYTES_LIMIT_POSTGRES + 1),
                "max_blob_bytes",
            ),
            (base().max_history_steps(0), "max_history_steps"),
            (base().hold_ms(0), "hold_ms"),
            (base().hold_ms(u64::MAX), "hold_ms"),
        ] {
            let msg = err(b.open().await);
            assert!(msg.contains(needle), "{needle}: {msg}");
        }
        assert!(valid_schema("troupekit") && valid_schema("_t1") && valid_schema(&"a".repeat(63)));
    }

    fn built(url: &str) -> Config {
        PgStore::builder()
            .url(Secret::new(url.into()).unwrap())
            .config()
            .unwrap()
    }

    #[test]
    fn the_config_notices_a_dead_peer_within_a_minute() {
        let url = built("postgres://u@db.example.com/app");
        let setters = PgStore::builder()
            .host("db.example.com")
            .user("u")
            .config()
            .unwrap();
        for c in [url, setters] {
            assert!(c.get_keepalives());
            assert_eq!(c.get_keepalives_idle(), Duration::from_secs(30));
            assert_eq!(c.get_keepalives_interval(), Some(Duration::from_secs(3)));
            assert_eq!(c.get_keepalives_retries(), Some(10));
            assert_eq!(c.get_tcp_user_timeout(), Some(&Duration::from_secs(60)));
        }
    }

    #[test]
    fn socket_settings_from_the_url_are_kept() {
        let c = built(
            "postgres://u@db.example.com/app?keepalives_idle=600&keepalives_interval=7\
             &keepalives_retries=2&tcp_user_timeout=90",
        );
        assert_eq!(c.get_keepalives_idle(), Duration::from_secs(600));
        assert_eq!(c.get_keepalives_interval(), Some(Duration::from_secs(7)));
        assert_eq!(c.get_keepalives_retries(), Some(2));
        assert_eq!(c.get_tcp_user_timeout(), Some(&Duration::from_secs(90)));
        assert!(!built("postgres://u@db.example.com/app?keepalives=0").get_keepalives());
    }

    #[tokio::test]
    async fn a_missing_host_or_user_is_named() {
        assert!(err(PgStore::builder().user("u").open().await).contains("no host"));
        assert!(err(PgStore::builder().host("localhost").open().await).contains("no user"));
    }
}
