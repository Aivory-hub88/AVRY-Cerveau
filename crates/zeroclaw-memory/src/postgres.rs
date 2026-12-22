//! PostgreSQL-backed memory implementation.

use zeroclaw_api::embedding::EmbeddingProvider;
use super::traits::{Memory, MemoryCategory, MemoryEntry, normalize_recent_recall_query};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use postgres::{Client, NoTls, Row};
use r2d2_postgres::PostgresConnectionManager;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroclaw_api::session_keys::sanitize_session_key;

/// Maximum allowed connect timeout (seconds) to avoid unreasonable waits.
const POSTGRES_CONNECT_TIMEOUT_CAP_SECS: u64 = 300;

/// Bounded pool size: each tenant sharing this backend (see the process-wide
/// handle cache in `zeroclaw-memory/src/lib.rs`) can now run a query
/// concurrently instead of queuing behind one physical connection — bounded
/// so a burst of tenant traffic can't open unbounded connections against
/// Postgres. Not exposed as config (yet): no deployment has needed to tune
/// it, and adding the knob can wait until one does.
const POSTGRES_POOL_MAX_SIZE: u32 = 8;

/// Session-level advisory lock key held while a store runs its schema setup.
/// Several agents constructing their store at once (parallel room turns) each
/// ran the same `ALTER TABLE` / `CREATE INDEX` batch; those take
/// `AccessExclusiveLock` in different orders and Postgres aborted one of them
/// with "deadlock detected", failing that agent's turn. Serialising the setup
/// removes the cycle; later callers find everything already in place.
const POSTGRES_SCHEMA_INIT_LOCK_KEY: i64 = 0x5a43_4d45_4d49_4e54; // "ZCMEMINT"

struct DropOnThread<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> DropOnThread<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }
    fn get(&self) -> &T {
        self.0.as_ref().expect("DropOnThread value already taken")
    }
}

impl<T: Send + 'static> Drop for DropOnThread<T> {
    fn drop(&mut self) {
        let Some(value) = self.0.take() else { return };
        // Wrap in ManuallyDrop so the value is NOT dropped on the current
        // thread if spawn fails — ManuallyDrop's own Drop is a no-op.
        let slot = std::mem::ManuallyDrop::new(value);
        if std::thread::Builder::new()
            .name("postgres-client-drop".to_string())
            .spawn(move || drop(std::mem::ManuallyDrop::into_inner(slot)))
            .is_err()
        {
            // The OS refused to spawn a thread. Intentionally leak the value
            // rather than drop it here: postgres::Client::drop calls
            // Runtime::block_on, which panics on a Tokio runtime thread.
            // A controlled leak is preferable to an unrecoverable panic.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "postgres-client-drop thread spawn failed; leaking client to avoid nested-runtime panic"
            );
            // `slot` is ManuallyDrop — T is intentionally not dropped.
        }
    }
}

/// PostgreSQL-backed persistent memory.
///
/// Reliable CRUD and keyword recall via SQL. Hybrid keyword + vector recall
/// is available when pgvector is installed, `vector_enabled = true`, AND a
/// real (non-Noop) embedder is configured; otherwise the backend falls back
/// to keyword-only recall and logs a warning at construction.
pub struct PostgresMemory {
    alias: String,
    client: DropOnThread<r2d2::Pool<PostgresConnectionManager<NoTls>>>,
    qualified_table: String,
    qualified_agents: String,
    /// `true` only when `try_enable_pgvector` actually succeeded at
    /// construction — i.e. the `embedding vector(N)` column genuinely
    /// exists on this table. Every SQL statement that references
    /// `m.embedding` or binds a vector parameter must be gated on this:
    /// referencing a column that doesn't exist would break every store/
    /// recall call outright on a deployment that never enabled pgvector,
    /// not just degrade gracefully.
    pgvector_ready: bool,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    vector_weight: f32,
    keyword_weight: f32,
}

impl PostgresMemory {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        alias: &str,
        db_url: &str,
        schema: &str,
        table: &str,
        connect_timeout_secs: Option<u64>,
        pgvector_enabled: Option<bool>,
        pgvector_dimensions: Option<usize>,
        embedder: Option<Arc<dyn EmbeddingProvider>>,
        vector_weight: f32,
        keyword_weight: f32,
    ) -> Result<Self> {
        validate_identifier(schema, "storage schema")?;
        validate_identifier(table, "storage table")?;

        let schema_ident = quote_identifier(schema);
        let table_ident = quote_identifier(table);
        let qualified_table = format!("{schema_ident}.{table_ident}");
        let qualified_agents = format!("{schema_ident}.agents");

        let pgvector = if pgvector_enabled.unwrap_or(false) {
            Some(pgvector_dimensions.unwrap_or(1536))
        } else {
            None
        };

        let (client, pgvector_ok) = Self::initialize_client(
            db_url.to_string(),
            connect_timeout_secs,
            schema_ident.clone(),
            qualified_table.clone(),
            schema.to_string(),
            table.to_string(),
            pgvector,
        )?;

        if pgvector.is_some() && !pgvector_ok {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "pgvector extension not available; falling back to keyword-only recall"
            );
        }

        Ok(Self {
            alias: alias.to_string(),
            client: DropOnThread::new(client),
            qualified_table,
            qualified_agents,
            pgvector_ready: pgvector_ok,
            embedder,
            vector_weight,
            keyword_weight,
        })
    }

    /// Whether this store can produce/consume real vectors right now: the
    /// `embedding` column genuinely exists (pgvector extension confirmed at
    /// construction) AND a real, non-Noop embedder is configured. Gates
    /// every SQL statement that references `m.embedding` or binds a vector
    /// parameter — see the field doc on [`PostgresMemory::pgvector_ready`].
    fn vector_ready(&self) -> bool {
        self.pgvector_ready && self.embedder.as_ref().is_some_and(|e| e.dimensions() > 0)
    }

    /// Embed `text`, degrading to `None` (keyword-only for this call) on any
    /// failure — mirrors `SqliteMemory::store_row_with_metadata`'s own "log
    /// a warning, continue without a vector" posture. An embedder outage
    /// must never block a memory store or recall.
    async fn try_embed(&self, text: &str, op: &str) -> Option<Vec<f32>> {
        if !self.vector_ready() {
            return None;
        }
        let embedder = self.embedder.as_ref()?;
        match embedder.embed_one(text).await {
            Ok(v) => Some(v),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "alias": self.alias,
                            "op": op,
                            "error": format!("{e}"),
                        })),
                    "postgres memory: embedding failed; continuing keyword-only for this call"
                );
                None
            }
        }
    }

    /// Connects, migrates, and (if requested) enables pgvector — all on one
    /// dedicated OS thread.
    ///
    /// `try_enable_pgvector` drives the sync `postgres::Client`'s own
    /// internal Tokio runtime via `block_on`. Previously it ran back on
    /// whatever thread called `new()`; when that thread was itself a worker
    /// of the daemon's async runtime, entering the client's runtime from
    /// inside another one panicked ("Cannot start a runtime from within a
    /// runtime"), crash-looping the daemon. Folding it into the same
    /// spawned init thread as the schema/migration calls (which already had
    /// to isolate themselves this way) keeps every blocking Postgres call
    /// off the async runtime's threads.
    fn initialize_client(
        db_url: String,
        connect_timeout_secs: Option<u64>,
        schema_ident: String,
        qualified_table: String,
        schema: String,
        table: String,
        pgvector: Option<usize>,
    ) -> Result<(r2d2::Pool<PostgresConnectionManager<NoTls>>, bool)> {
        let init_handle = std::thread::Builder::new()
            .name("postgres-memory-init".to_string())
            .spawn(
                move || -> Result<(r2d2::Pool<PostgresConnectionManager<NoTls>>, bool)> {
                    let mut config: postgres::Config = db_url
                        .parse()
                        .context("invalid PostgreSQL connection URL")?;

                    if let Some(timeout_secs) = connect_timeout_secs {
                        let bounded = timeout_secs.min(POSTGRES_CONNECT_TIMEOUT_CAP_SECS);
                        config.connect_timeout(Duration::from_secs(bounded));
                    }

                    let manager = PostgresConnectionManager::new(config, NoTls);
                    // `.build()` eagerly opens (and validates) the pool's
                    // first connection, so a bad db_url/unreachable server
                    // fails right here — same fail-fast behavior the
                    // previous single `config.connect(NoTls)` call gave.
                    let pool = r2d2::Pool::builder()
                        .max_size(POSTGRES_POOL_MAX_SIZE)
                        .build(manager)
                        .context("failed to build PostgreSQL connection pool")?;

                    let mut client = pool
                        .get()
                        .context("failed to check out PostgreSQL connection for schema init")?;

                    client
                        .execute(
                            "SELECT pg_advisory_lock($1)",
                            &[&POSTGRES_SCHEMA_INIT_LOCK_KEY],
                        )
                        .context("failed to take schema init advisory lock")?;
                    let setup = (|| -> Result<bool> {
                        Self::init_schema(&mut client, &schema_ident, &qualified_table)?;
                        zeroclaw_config::schema::v2::migrate_postgres_memory_to_v3(
                            &mut client,
                            &schema_ident,
                            &qualified_table,
                            &schema,
                            &table,
                        )?;
                        // The synchronous postgres client uses block_on internally,
                        // so pgvector setup must also stay on this plain OS thread —
                        // calling it from a Tokio runtime thread panics.
                        // (Cerveau: schema/table/dimensions threading is the
                        // race-hardening from the pgvector-enable fix — the
                        // information_schema verification inside needs them.)
                        let pgvector_ok = match pgvector {
                            Some(dimensions) => Self::try_enable_pgvector(
                                &mut client,
                                &qualified_table,
                                &schema,
                                &table,
                                dimensions,
                            )
                            .is_ok(),
                            // Not requested => no `embedding` column. `pgvector_ready` means
                            // the column exists (store/recall pick their SQL from it), so this
                            // must be false; upstream's `true` broke every store on a
                            // deployment that never enabled pgvector.
                            None => false,
                        };
                        Ok(pgvector_ok)
                    })();
                    // Always release, even when setup failed; the lock is
                    // session-scoped so a dropped connection frees it as well.
                    let _ = client.execute(
                        "SELECT pg_advisory_unlock($1)",
                        &[&POSTGRES_SCHEMA_INIT_LOCK_KEY],
                    );
                    let pgvector_ok = setup?;

                    // Return the connection to the pool instead of holding
                    // it — the caller gets the pool, not this connection.
                    drop(client);
                    Ok((pool, pgvector_ok))
                },
            )
            .context("failed to spawn PostgreSQL initializer thread")?;

        init_handle.join().map_err(|_| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                "PostgreSQL initializer thread panicked"
            );
            anyhow::Error::msg("PostgreSQL initializer thread panicked")
        })?
    }

    fn init_schema(client: &mut Client, schema_ident: &str, qualified_table: &str) -> Result<()> {
        client.batch_execute(&format!(
            "
            CREATE SCHEMA IF NOT EXISTS {schema_ident};

            CREATE TABLE IF NOT EXISTS {qualified_table} (
                id TEXT PRIMARY KEY,
                key TEXT NOT NULL,
                content TEXT NOT NULL,
                category TEXT NOT NULL,
                created_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                session_id TEXT
            );
            -- Composite (agent_id, key) uniqueness lands in the V3 migration
            -- once the `agent_id` column is added and backfilled.

            CREATE INDEX IF NOT EXISTS idx_memories_category ON {qualified_table}(category);
            CREATE INDEX IF NOT EXISTS idx_memories_session_id ON {qualified_table}(session_id);
            CREATE INDEX IF NOT EXISTS idx_memories_updated_at ON {qualified_table}(updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_memories_content_fts ON {qualified_table} USING gin(to_tsvector('simple', content));
            CREATE INDEX IF NOT EXISTS idx_memories_key_fts ON {qualified_table} USING gin(to_tsvector('simple', key));
            -- Partial index scoped to raw conversation turns, for
            -- `recall_conversation`'s verbatim-transcript search -- keeps
            -- that query fast without widening the general-purpose indexes
            -- above to carry rows `recall()`'s normal callers rarely want.
            CREATE INDEX IF NOT EXISTS idx_memories_conversation_fts ON {qualified_table} USING gin(to_tsvector('simple', content)) WHERE category = 'conversation';

            -- ADR-016 P1. All four are additive and nullable/defaulted, so the previous
            -- binary ignores them and a rollback is safe. `importance` used to be added
            -- only by the pgvector migration and was never written or read.
            ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS importance REAL;
            ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS superseded_by TEXT;
            ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS access_count INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS last_accessed_at TIMESTAMPTZ;
            "
        ))?;

        Self::migrate_session_ids_to_sanitized(client, qualified_table)?;

        Ok(())
    }

    fn migrate_session_ids_to_sanitized(client: &mut Client, qualified_table: &str) -> Result<()> {
        let select = format!(
            "SELECT DISTINCT session_id FROM {qualified_table} WHERE session_id IS NOT NULL"
        );
        let rows = client.query(&select, &[])?;
        let distinct: Vec<String> = rows.iter().map(|r| r.get(0)).collect();

        let rewrites = Self::compute_session_id_rewrites(&distinct);
        if rewrites.is_empty() {
            return Ok(());
        }

        let update = format!("UPDATE {qualified_table} SET session_id = $1 WHERE session_id = $2");
        let stmt = client.prepare(&update)?;
        for (old, new) in &rewrites {
            client.execute(&stmt, &[new, old])?;
        }

        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"rewritten": rewrites.len()})),
            "Normalized session_id values in memories table to sanitized form"
        );

        Ok(())
    }

    /// Pure plan of `(old, new)` `session_id` rewrites for the rows whose
    /// stored value differs from its sanitized form. Extracted from
    /// `migrate_session_ids_to_sanitized` so the rewrite logic is
    /// unit-testable without a live PostgreSQL instance.
    fn compute_session_id_rewrites(distinct: &[String]) -> Vec<(String, String)> {
        distinct
            .iter()
            .filter_map(|old| {
                let new = sanitize_session_key(old);
                if new == *old {
                    None
                } else {
                    Some((old.clone(), new))
                }
            })
            .collect()
    }

    fn category_to_str(category: &MemoryCategory) -> String {
        match category {
            MemoryCategory::Core => "core".to_string(),
            MemoryCategory::Daily => "daily".to_string(),
            MemoryCategory::Conversation => "conversation".to_string(),
            MemoryCategory::Custom(name) => name.clone(),
        }
    }

    fn parse_category(value: &str) -> MemoryCategory {
        match value {
            "core" => MemoryCategory::Core,
            "daily" => MemoryCategory::Daily,
            "conversation" => MemoryCategory::Conversation,
            other => MemoryCategory::Custom(other.to_string()),
        }
    }

    fn try_enable_pgvector(
        client: &mut Client,
        qualified_table: &str,
        schema: &str,
        table: &str,
        dimensions: usize,
    ) -> Result<()> {
        // `CREATE EXTENSION IF NOT EXISTS vector` is not safe against a
        // genuine first-time-creation race: two `PostgresMemory::new()`
        // calls hitting an empty pg_extension catalog at once (e.g. CI
        // running this crate's Postgres test files in parallel, each
        // constructing its own instance with pgvector_enabled=true) can
        // make the loser's attempt fail outright. A few short retries
        // absorbs that instead of failing the whole enable step on a
        // transient catalog conflict.
        let mut last_err = None;
        for attempt in 0..3u32 {
            match client.batch_execute("CREATE EXTENSION IF NOT EXISTS vector") {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(100 * u64::from(attempt + 1)));
                    }
                }
            }
        }
        if let Some(e) = last_err {
            return Err(e).context("CREATE EXTENSION IF NOT EXISTS vector failed after retries");
        }

        client.batch_execute(&format!(
            r#"
            DO $$ BEGIN
                ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS namespace TEXT DEFAULT 'default';
                ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS importance REAL;
                ALTER TABLE {qualified_table} ADD COLUMN IF NOT EXISTS embedding vector({dimensions});
            EXCEPTION WHEN OTHERS THEN
                RAISE NOTICE 'pgvector columns could not be added: %', SQLERRM;
            END $$;
            CREATE INDEX IF NOT EXISTS idx_memories_namespace ON {qualified_table}(namespace);
            "#
        ))?;

        // The DO block above deliberately swallows its own errors (RAISE
        // NOTICE, not re-thrown) so one failed ALTER never blocks the rest
        // of table setup — but that means the batch_execute above succeeding
        // does NOT guarantee the `embedding` column actually exists. Verify
        // directly: `pgvector_ready` is the one signal store/recall trust to
        // decide whether referencing `m.embedding` is safe, so it must be
        // an honest reflection of catalog state, not just "the DDL request
        // didn't throw."
        let embedding_col_exists: bool = client
            .query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM information_schema.columns
                    WHERE table_schema = $1 AND table_name = $2 AND column_name = 'embedding'
                )",
                &[&schema, &table],
            )?
            .get(0);

        if !embedding_col_exists {
            anyhow::bail!(
                "pgvector embedding column was not created on {qualified_table} \
                 (DO block swallowed the real ALTER TABLE error — check server logs)"
            );
        }

        Ok(())
    }

    /// ADR-016 P1: count a recall hit against every returned row. Best effort by design: the
    /// counters feed a future salience score, so losing an increment is harmless, while failing
    /// or slowing a recall because of a bookkeeping write would not be.
    fn touch_accessed(client: &mut Client, qualified_table: &str, entries: &[MemoryEntry]) {
        if entries.is_empty() {
            return;
        }
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let stmt = format!(
            "UPDATE {qualified_table}
                SET access_count = access_count + 1, last_accessed_at = now()
              WHERE id = ANY($1)"
        );
        // Deliberately ignored, see above.
        drop(client.execute(&stmt, &[&ids]));
    }

    /// Mark memories as superseded by another one (ADR-016 P1). Superseded rows are skipped by
    /// recall and are the first to go when a tenant's budget is enforced, but they are **kept**
    /// so a wrong call is reversible with [`Self::clear_superseded`]. Returns the number of rows
    /// changed. Nothing calls this automatically yet; automatic contradiction detection is P4.
    pub async fn mark_superseded(&self, ids: &[&str], superseded_by: &str) -> Result<u64> {
        let ids: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
        let by = superseded_by.to_string();
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        run_on_os_thread(move || -> Result<u64> {
            let mut client = client.get()?;
            let stmt = format!(
                "UPDATE {qualified_table} SET superseded_by = $2 WHERE id = ANY($1) AND id <> $2"
            );
            Ok(client.execute(&stmt, &[&ids, &by])?)
        })
        .await
    }

    /// Undo [`Self::mark_superseded`] for the given ids.
    pub async fn clear_superseded(&self, ids: &[&str]) -> Result<u64> {
        let ids: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        run_on_os_thread(move || -> Result<u64> {
            let mut client = client.get()?;
            let stmt =
                format!("UPDATE {qualified_table} SET superseded_by = NULL WHERE id = ANY($1)");
            Ok(client.execute(&stmt, &[&ids])?)
        })
        .await
    }

    fn row_to_entry(row: &Row) -> Result<MemoryEntry> {
        // Named access is used throughout so row_to_entry is immune to SELECT
        // column reordering and does not depend on matching the DDL ordering.
        let timestamp: DateTime<Utc> = row.get("created_at");

        Ok(MemoryEntry {
            principal_id: None,
            id: row.get("id"),
            key: row.get("key"),
            content: row.get("content"),
            category: Self::parse_category(&row.get::<_, String>("category")),
            timestamp: timestamp.to_rfc3339(),
            session_id: row.get("session_id"),
            score: row.try_get("score").ok(),
            namespace: row
                .try_get::<_, String>("namespace")
                .unwrap_or_else(|_| "default".into()),
            // REAL column, so read it as f32; asking for f64 is a type error that
            // `.ok()` silently turned into None.
            importance: row
                .try_get::<_, Option<f32>>("importance")
                .ok()
                .flatten()
                .map(f64::from),
            superseded_by: row
                .try_get::<_, Option<String>>("superseded_by")
                .ok()
                .flatten(),
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: row.try_get("agent_alias").ok(),
            agent_id: row.try_get("agent_id").ok(),
        })
    }
}

async fn run_on_os_thread<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();

    std::thread::Builder::new()
        .name("postgres-memory-op".to_string())
        .spawn(move || {
            let result = f();
            let _ = tx.send(result);
        })
        .context("failed to spawn PostgreSQL operation thread")?;

    rx.await.map_err(|_| {
        ::zeroclaw_log::record!(
            ERROR,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure),
            "PostgreSQL operation thread terminated unexpectedly"
        );
        anyhow::Error::msg("PostgreSQL operation thread terminated unexpectedly")
    })?
}

pub(super) fn validate_identifier(value: &str, field_name: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{field_name} must not be empty");
    }

    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        anyhow::bail!("{field_name} must not be empty");
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        anyhow::bail!("{field_name} must start with an ASCII letter or underscore; got '{value}'");
    }

    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        anyhow::bail!(
            "{field_name} can only contain ASCII letters, numbers, and underscores; got '{value}'"
        );
    }

    Ok(())
}

pub(super) fn quote_identifier(value: &str) -> String {
    format!("\"{value}\"")
}

fn recall_time_filter(since: bool, until: bool, first_placeholder: usize) -> String {
    // Bind the string bounds as text and let PostgreSQL parse the timestamps.
    match (since, until) {
        (true, true) => format!(
            " AND m.created_at >= ${first_placeholder}::TEXT::TIMESTAMPTZ AND m.created_at <= ${}::TEXT::TIMESTAMPTZ",
            first_placeholder + 1
        ),
        (true, false) => {
            format!(" AND m.created_at >= ${first_placeholder}::TEXT::TIMESTAMPTZ")
        }
        (false, true) => {
            format!(" AND m.created_at <= ${first_placeholder}::TEXT::TIMESTAMPTZ")
        }
        (false, false) => String::new(),
    }
}

/// Session-scoped recall also sees durable global knowledge: a `core`/`daily`
/// row with no session binding. Same rule as SQLite's
/// `DURABLE_GLOBAL_CATEGORIES`; without it, a recall scoped to a chat session
/// never returns long-term memories, which are stored session-less.
///
/// `document` is included for the same reason: operator-uploaded knowledge
/// (`cerveau_memory.ingest_document` in avry-backend) is written session-less,
/// so without it a document uploaded in the dashboard is invisible to any turn
/// carrying a session id, i.e. every Telegram/console turn. `conversation`
/// stays out on purpose: those are per-chat transcripts and must not cross
/// channels.
const DURABLE_GLOBAL_SESSION_ROWS: &str =
    "(m.session_id IS NULL AND m.category IN ('core', 'daily', 'document'))";

#[async_trait]
impl Memory for PostgresMemory {
    fn name(&self) -> &str {
        "postgres"
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.store_with_agent(key, content, category, session_id, None, None, None)
            .await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let query = normalize_recent_recall_query(query).trim().to_string();
        // Computed before the blocking closure — see `store_with_agent`'s
        // same comment on why embedding can't happen inside
        // `run_on_os_thread`.
        let query_vector = self
            .try_embed(&query, "recall")
            .await
            .map(pgvector::Vector::from);
        let pgvector_ready = self.pgvector_ready;
        let vector_weight = self.vector_weight;
        let keyword_weight = self.keyword_weight;

        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let sid = session_id.map(str::to_string);
        let since_owned = since.map(str::to_string);
        let until_owned = until.map(str::to_string);

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;

            // Cerveau: recall is a ranked top-k search, so keyword matching
            // uses OR semantics (match ANY query term, rank by ts_rank_cd)
            // instead of plainto_tsquery's implicit AND — with AND, one
            // query word absent from the row ("preferensi" vs a row that
            // says "lebih suka") hides an obviously relevant memory. The
            // OR tsquery is composed once from the query's own lexemes.
            //
            // Two statement variants (not one with an always-bound vector
            // parameter): on a deployment that never enabled pgvector, the
            // `embedding` column doesn't exist, and referencing it would
            // break every recall outright — see `pgvector_ready`'s field
            // doc. When it IS ready, the WHERE clause's keyword gate is
            // deliberately widened with `OR (embedding similarity)` — a row
            // with zero keyword overlap but a genuinely close embedding
            // must not be filtered out before scoring ever sees it, or
            // "hybrid" search silently degrades to keyword-only for the
            // exact case (paraphrased, no shared words) it exists to catch.
            #[allow(clippy::cast_possible_wrap)]
            let limit_i64 = limit as i64;

            let rows = if pgvector_ready {
                let stmt = format!(
                    "
                    SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by,
                           (
                             (
                               CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.key) @@ q.tsq
                                 THEN ts_rank_cd(to_tsvector('simple', m.key), q.tsq) * 2.0
                                 ELSE 0.0 END +
                               CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq
                                 THEN ts_rank_cd(to_tsvector('simple', m.content), q.tsq)
                                 ELSE 0.0 END
                             ) * {keyword_weight} +
                             CASE WHEN $6::vector IS NOT NULL AND m.embedding IS NOT NULL
                               THEN (1.0 - (m.embedding <=> $6::vector)) * {vector_weight}
                               ELSE 0.0 END
                           ) AS score
                    FROM {qualified_table} m
                    LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                    CROSS JOIN (
                      SELECT CASE WHEN length(trim($1)) = 0 THEN NULL
                        ELSE to_tsquery('simple',
                          (SELECT string_agg(lex, ' | ')
                             FROM unnest(tsvector_to_array(to_tsvector('simple', $1))) AS lex))
                      END AS tsq
                    ) q
                    WHERE ($2::TEXT IS NULL OR m.session_id = $2 OR {DURABLE_GLOBAL_SESSION_ROWS})
                      AND m.superseded_by IS NULL
                      AND ($1 = '' OR
                           (q.tsq IS NOT NULL AND to_tsvector('simple', m.key || ' ' || m.content) @@ q.tsq) OR
                           ($6::vector IS NOT NULL AND m.embedding IS NOT NULL))
                      AND ($4::TEXT::TIMESTAMPTZ IS NULL OR m.created_at >= $4::TEXT::TIMESTAMPTZ)
                      AND ($5::TEXT::TIMESTAMPTZ IS NULL OR m.created_at <= $5::TEXT::TIMESTAMPTZ)
                    ORDER BY score DESC, m.updated_at DESC
                    LIMIT $3
                    ",
                );
                client.query(
                    &stmt,
                    &[&query, &sid, &limit_i64, &since_owned, &until_owned, &query_vector],
                )?
            } else {
                let stmt = format!(
                    "
                    SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by,
                           (
                             CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.key) @@ q.tsq
                               THEN ts_rank_cd(to_tsvector('simple', m.key), q.tsq) * 2.0
                               ELSE 0.0 END +
                             CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq
                               THEN ts_rank_cd(to_tsvector('simple', m.content), q.tsq)
                               ELSE 0.0 END
                           ) AS score
                    FROM {qualified_table} m
                    LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                    CROSS JOIN (
                      SELECT CASE WHEN length(trim($1)) = 0 THEN NULL
                        ELSE to_tsquery('simple',
                          (SELECT string_agg(lex, ' | ')
                             FROM unnest(tsvector_to_array(to_tsvector('simple', $1))) AS lex))
                      END AS tsq
                    ) q
                    WHERE ($2::TEXT IS NULL OR m.session_id = $2 OR {DURABLE_GLOBAL_SESSION_ROWS})
                      AND m.superseded_by IS NULL
                      AND ($1 = '' OR (q.tsq IS NOT NULL
                           AND to_tsvector('simple', m.key || ' ' || m.content) @@ q.tsq))
                      AND ($4::TEXT::TIMESTAMPTZ IS NULL OR m.created_at >= $4::TEXT::TIMESTAMPTZ)
                      AND ($5::TEXT::TIMESTAMPTZ IS NULL OR m.created_at <= $5::TEXT::TIMESTAMPTZ)
                    ORDER BY score DESC, m.updated_at DESC
                    LIMIT $3
                    ",
                );
                client.query(&stmt, &[&query, &sid, &limit_i64, &since_owned, &until_owned])?
            };
            let entries = rows
                .iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()?;
            Self::touch_accessed(&mut client, &qualified_table, &entries);
            Ok(entries)
        })
        .await
    }

    // Cerveau: native, indexed override of `recall_conversation` -- keyword
    // search restricted to `category = 'conversation'` (raw autosaved user/
    // assistant turns), using the partial GIN index added alongside the
    // other FTS indexes in `init_schema`. Keyword-only (no embedding
    // blending): this path exists for verbatim phrase/figure lookup, not
    // semantic recall, so pgvector similarity would work against the intent.
    async fn recall_conversation(
        &self,
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let query = normalize_recent_recall_query(query).trim().to_string();
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let sid = session_id.map(str::to_string);
        let since_owned = since.map(str::to_string);
        let until_owned = until.map(str::to_string);

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;

            let limit_i64 = limit as i64;

            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by,
                       CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq
                         THEN ts_rank_cd(to_tsvector('simple', m.content), q.tsq)
                         ELSE 0.0 END AS score
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                CROSS JOIN (
                  SELECT CASE WHEN length(trim($1)) = 0 THEN NULL
                    ELSE to_tsquery('simple',
                      (SELECT string_agg(lex, ' | ')
                         FROM unnest(tsvector_to_array(to_tsvector('simple', $1))) AS lex))
                  END AS tsq
                ) q
                WHERE m.category = 'conversation'
                  AND ($2::TEXT IS NULL OR m.session_id = $2)
                  AND ($1 = '' OR (q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq))
                  AND ($4::TEXT::TIMESTAMPTZ IS NULL OR m.created_at >= $4::TEXT::TIMESTAMPTZ)
                  AND ($5::TEXT::TIMESTAMPTZ IS NULL OR m.created_at <= $5::TEXT::TIMESTAMPTZ)
                ORDER BY score DESC, m.updated_at DESC
                LIMIT $3
                ",
            );
            let rows = client.query(
                &stmt,
                &[&query, &sid, &limit_i64, &since_owned, &until_owned],
            )?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    async fn get(&self, key: &str) -> Result<Option<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();

        run_on_os_thread(move || -> Result<Option<MemoryEntry>> {
            let mut client = client.get()?;
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.key = $1
                LIMIT 1
                "
            );

            let row = client.query_opt(&stmt, &[&key])?;
            row.as_ref().map(Self::row_to_entry).transpose()
        })
        .await
    }

    async fn get_for_agent(&self, key: &str, agent_id: &str) -> Result<Option<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<Option<MemoryEntry>> {
            let mut client = client.get()?;
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.key = $1 AND m.agent_id = $2
                LIMIT 1
                "
            );

            let row = client.query_opt(&stmt, &[&key, &agent_id])?;
            row.as_ref().map(Self::row_to_entry).transpose()
        })
        .await
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let category = category.map(Self::category_to_str);
        let sid = session_id.map(str::to_string);

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE ($1::TEXT IS NULL OR m.category = $1)
                  AND ($2::TEXT IS NULL OR m.session_id = $2)
                ORDER BY m.updated_at DESC
                "
            );

            let category_ref = category.as_deref();
            let session_ref = sid.as_deref();
            let rows = client.query(&stmt, &[&category_ref, &session_ref])?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    /// Pushdown override of the trait default, which would otherwise pull
    /// every tenant's rows across the wire and drop them in Rust — the whole
    /// table per call on a busy multi-tenant install. The predicate is a
    /// bound `= ANY($3)` parameter, never string-interpolated, so an agent
    /// id can't reshape the query.
    async fn list_for_agents(
        &self,
        agent_ids: &[String],
        category: Option<&MemoryCategory>,
        session_id: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let category = category.map(Self::category_to_str);
        let sid = session_id.map(str::to_string);
        let agents = agent_ids.to_vec();

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE ($1::TEXT IS NULL OR m.category = $1)
                  AND ($2::TEXT IS NULL OR m.session_id = $2)
                  AND m.agent_id = ANY($3)
                ORDER BY m.updated_at DESC
                "
            );

            let category_ref = category.as_deref();
            let session_ref = sid.as_deref();
            let rows = client.query(&stmt, &[&category_ref, &session_ref, &agents])?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();

        run_on_os_thread(move || -> Result<bool> {
            let mut client = client.get()?;
            let stmt = format!("DELETE FROM {qualified_table} WHERE key = $1");
            let deleted = client.execute(&stmt, &[&key])?;
            Ok(deleted > 0)
        })
        .await
    }

    async fn forget_for_agent(&self, key: &str, agent_id: &str) -> Result<bool> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let key = key.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<bool> {
            let mut client = client.get()?;
            let stmt = format!("DELETE FROM {qualified_table} WHERE key = $1 AND agent_id = $2");
            let deleted = client.execute(&stmt, &[&key, &agent_id])?;
            Ok(deleted > 0)
        })
        .await
    }

    async fn purge_session_for_agent(&self, session_id: &str, agent_id: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let session_id = session_id.to_string();
        let agent_id = agent_id.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.get()?;
            let stmt =
                format!("DELETE FROM {qualified_table} WHERE session_id = $1 AND agent_id = $2");
            let deleted = client.execute(&stmt, &[&session_id, &agent_id])?;
            usize::try_from(deleted).context("PostgreSQL returned an oversized delete count")
        })
        .await
    }

    async fn purge_agent(&self, agent_alias: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.get()?;
            let stmt = format!(
                "DELETE FROM {qualified_table} WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)"
            );
            let deleted = client.execute(&stmt, &[&alias])?;
            usize::try_from(deleted).context("PostgreSQL returned an oversized delete count")
        })
        .await
    }

    async fn export_agent(&self, agent_alias: &str) -> Result<Vec<MemoryEntry>> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;
            let stmt = format!(
                "
                SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by
                FROM {qualified_table} m
                LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                WHERE m.agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)
                ORDER BY m.created_at ASC
                "
            );
            let rows = client.query(&stmt, &[&alias])?;
            rows.iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()
        })
        .await
    }

    async fn rename_agent(&self, from: &str, to: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let qualified_table = self.qualified_table.clone();
        let from = from.to_string();
        let to = to.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.get()?;
            let mut tx = client.transaction()?;
            let to_rows: i64 = tx
                .query_one(
                    &format!(
                        "SELECT COUNT(*) FROM {qualified_table} WHERE agent_id = (SELECT id FROM {qualified_agents} WHERE alias = $1)"
                    ),
                    &[&to],
                )?
                .get(0);
            if to_rows > 0 {
                anyhow::bail!(
                    "cannot rename agent memory to `{to}`: an existing memory store under that alias has {to_rows} row(s); refusing to merge"
                );
            }
            tx.execute(
                &format!("DELETE FROM {qualified_agents} WHERE alias = $1"),
                &[&to],
            )?;
            let updated = tx.execute(
                &format!("UPDATE {qualified_agents} SET alias = $2 WHERE alias = $1"),
                &[&from, &to],
            )?;
            tx.commit()?;
            usize::try_from(updated).context("PostgreSQL returned an oversized update count")
        })
        .await
    }

    async fn count_agent(&self, agent_alias: &str) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = agent_alias.to_string();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.get()?;
            // Mirror `rename_agent`: it moves the `agents` row (alias -> id), so
            // residue is the presence of that alias row (0 or 1), NOT the memory-
            // row count (which would miss an agents-row-only lag).
            let stmt = format!("SELECT COUNT(*) FROM {qualified_agents} WHERE alias = $1");
            let row = client.query_one(&stmt, &[&alias])?;
            let count: i64 = row.get(0);
            usize::try_from(count).context("PostgreSQL returned an oversized agent count")
        })
        .await
    }

    async fn count(&self) -> Result<usize> {
        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();

        run_on_os_thread(move || -> Result<usize> {
            let mut client = client.get()?;
            let stmt = format!("SELECT COUNT(*) FROM {qualified_table}");
            let count: i64 = client.query_one(&stmt, &[])?.get(0);
            let count =
                usize::try_from(count).context("PostgreSQL returned a negative memory count")?;
            Ok(count)
        })
        .await
    }

    async fn health_check(&self) -> bool {
        let client = self.client.get().clone();
        run_on_os_thread(move || Ok(client.get()?.simple_query("SELECT 1").is_ok()))
            .await
            .unwrap_or(false)
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        _namespace: Option<&str>,
        importance: Option<f64>,
        agent_id: Option<&str>,
    ) -> Result<()> {
        // Computed before the blocking closure: embedding is an async call
        // (HTTP to the embedding provider), which cannot run inside
        // `run_on_os_thread`'s plain-OS-thread sync closure.
        let embedding = self
            .try_embed(content, "store")
            .await
            .map(pgvector::Vector::from);
        let pgvector_ready = self.pgvector_ready;

        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let key = key.to_string();
        let content = content.to_string();
        // ADR-016 P1: persist importance. An explicit value (clamped) wins; otherwise the
        // heuristic scorer supplies one, so the ranking and budget code that already orders
        // by importance has something to order by.
        let importance_explicit: Option<f32> = importance
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0) as f32);
        let importance_heuristic: f32 =
            crate::importance::compute_importance(&content, &category) as f32;
        let category = Self::category_to_str(&category);
        let sid = session_id.map(str::to_string);
        let aid = agent_id.map(str::to_string);

        run_on_os_thread(move || -> Result<()> {
            let now = Utc::now();
            let mut client = client.get()?;
            // `agent_id = COALESCE($8, default-agent-uuid)` so callers
            // without an agent context still satisfy the NOT NULL FK
            // by attributing to the synthesized default agent. The
            // subquery is indexed (UNIQUE alias) so the lookup is
            // metadata-cached after the first call.
            //
            // Two statement variants, not one with an always-present
            // `embedding` column: on a deployment that never enabled
            // pgvector, the `embedding` column plain doesn't exist, and
            // referencing it would break every store call outright rather
            // than degrading gracefully — see `pgvector_ready`'s field doc.
            let id = Uuid::new_v4().to_string();
            if pgvector_ready {
                let stmt = format!(
                    "
                    INSERT INTO {qualified_table}
                        (id, key, content, category, created_at, updated_at, session_id, agent_id, embedding, importance)
                    VALUES
                        ($1, $2, $3, $4, $5, $6, $7,
                         COALESCE($8, (SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1)),
                         $9, COALESCE($10::REAL, $11::REAL))
                    ON CONFLICT (agent_id, key) DO UPDATE SET
                        content = EXCLUDED.content,
                        category = EXCLUDED.category,
                        updated_at = EXCLUDED.updated_at,
                        session_id = EXCLUDED.session_id,
                        embedding = COALESCE(EXCLUDED.embedding, {qualified_table}.embedding),
                        -- Re-storing a key never lowers an importance that was set on purpose.
                        importance = COALESCE($10::REAL, {qualified_table}.importance, $11::REAL),
                        -- A fresh write to a key revives it if it had been superseded.
                        superseded_by = NULL
                    "
                );
                client.execute(
                    &stmt,
                    &[
                        &id,
                        &key,
                        &content,
                        &category,
                        &now,
                        &now,
                        &sid,
                        &aid,
                        &embedding,
                        &importance_explicit,
                        &importance_heuristic,
                    ],
                )?;
            } else {
                let stmt = format!(
                    "
                    INSERT INTO {qualified_table}
                        (id, key, content, category, created_at, updated_at, session_id, agent_id, importance)
                    VALUES
                        ($1, $2, $3, $4, $5, $6, $7,
                         COALESCE($8, (SELECT id FROM {qualified_agents} WHERE alias = 'default' LIMIT 1)),
                         COALESCE($9::REAL, $10::REAL))
                    ON CONFLICT (agent_id, key) DO UPDATE SET
                        content = EXCLUDED.content,
                        category = EXCLUDED.category,
                        updated_at = EXCLUDED.updated_at,
                        session_id = EXCLUDED.session_id,
                        importance = COALESCE($9::REAL, {qualified_table}.importance, $10::REAL),
                        superseded_by = NULL
                    "
                );
                client.execute(
                    &stmt,
                    &[
                        &id,
                        &key,
                        &content,
                        &category,
                        &now,
                        &now,
                        &sid,
                        &aid,
                        &importance_explicit,
                        &importance_heuristic,
                    ],
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn recall_for_agents(
        &self,
        allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<MemoryEntry>> {
        // Empty allowlist means "no agent filter": fall back to plain
        // recall. The wrapper always includes the bound agent's UUID,
        // so a non-empty allowlist is the live-runtime case.
        if allowed_agent_ids.is_empty() {
            return self.recall(query, limit, session_id, since, until).await;
        }

        let q = normalize_recent_recall_query(query).trim().to_string();
        // Computed before the blocking closure — see `store_with_agent`'s
        // same comment on why embedding can't happen inside
        // `run_on_os_thread`.
        let query_vector = self
            .try_embed(&q, "recall_for_agents")
            .await
            .map(pgvector::Vector::from);
        let pgvector_ready = self.pgvector_ready;
        let vector_weight = self.vector_weight;
        let keyword_weight = self.keyword_weight;

        let client = self.client.get().clone();
        let qualified_table = self.qualified_table.clone();
        let qualified_agents = self.qualified_agents.clone();
        let sid = session_id.map(str::to_string);
        let since_owned = since.map(str::to_string);
        let until_owned = until.map(str::to_string);
        let allowed: Vec<String> = allowed_agent_ids.iter().map(|s| (*s).to_string()).collect();

        run_on_os_thread(move || -> Result<Vec<MemoryEntry>> {
            let mut client = client.get()?;

            // The agent_id filter lives in the WHERE clause so the
            // backend never returns a foreign-agent row to the caller;
            // post-fetch attribution lookups in earlier impls were the
            // privacy escape Audacity flagged. The NOT NULL FK on
            // `memories.agent_id` means there are no legacy
            // unattributed rows to special-case.
            //
            // Same two-variant / widened-WHERE-clause rationale as
            // `recall` above.
            #[allow(clippy::cast_possible_wrap)]
            let limit_i64 = limit as i64;

            let rows = if pgvector_ready {
                let stmt = format!(
                    "
                    SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by,
                           (
                             (
                               CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.key) @@ q.tsq
                                 THEN ts_rank_cd(to_tsvector('simple', m.key), q.tsq) * 2.0
                                 ELSE 0.0 END +
                               CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq
                                 THEN ts_rank_cd(to_tsvector('simple', m.content), q.tsq)
                                 ELSE 0.0 END
                             ) * {keyword_weight} +
                             CASE WHEN $7::vector IS NOT NULL AND m.embedding IS NOT NULL
                               THEN (1.0 - (m.embedding <=> $7::vector)) * {vector_weight}
                               ELSE 0.0 END
                           ) AS score
                    FROM {qualified_table} m
                    LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                    CROSS JOIN (
                      SELECT CASE WHEN length(trim($1)) = 0 THEN NULL
                        ELSE to_tsquery('simple',
                          (SELECT string_agg(lex, ' | ')
                             FROM unnest(tsvector_to_array(to_tsvector('simple', $1))) AS lex))
                      END AS tsq
                    ) q
                    WHERE ($2::TEXT IS NULL OR m.session_id = $2 OR {DURABLE_GLOBAL_SESSION_ROWS})
                      AND m.superseded_by IS NULL
                      AND ($1 = '' OR
                           (q.tsq IS NOT NULL AND to_tsvector('simple', m.key || ' ' || m.content) @@ q.tsq) OR
                           ($7::vector IS NOT NULL AND m.embedding IS NOT NULL))
                      AND m.agent_id = ANY($4)
                      AND ($5::TEXT::TIMESTAMPTZ IS NULL OR m.created_at >= $5::TEXT::TIMESTAMPTZ)
                      AND ($6::TEXT::TIMESTAMPTZ IS NULL OR m.created_at <= $6::TEXT::TIMESTAMPTZ)
                    ORDER BY score DESC, m.updated_at DESC
                    LIMIT $3
                    ",
                );
                client.query(
                    &stmt,
                    &[&q, &sid, &limit_i64, &allowed, &since_owned, &until_owned, &query_vector],
                )?
            } else {
                let stmt = format!(
                    "
                    SELECT m.id, m.key, m.content, m.category, m.created_at, m.session_id, a.alias AS agent_alias, m.agent_id, m.importance, m.superseded_by,
                           (
                             CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.key) @@ q.tsq
                               THEN ts_rank_cd(to_tsvector('simple', m.key), q.tsq) * 2.0
                               ELSE 0.0 END +
                             CASE WHEN q.tsq IS NOT NULL AND to_tsvector('simple', m.content) @@ q.tsq
                               THEN ts_rank_cd(to_tsvector('simple', m.content), q.tsq)
                               ELSE 0.0 END
                           ) AS score
                    FROM {qualified_table} m
                    LEFT JOIN {qualified_agents} a ON a.id = m.agent_id
                    CROSS JOIN (
                      SELECT CASE WHEN length(trim($1)) = 0 THEN NULL
                        ELSE to_tsquery('simple',
                          (SELECT string_agg(lex, ' | ')
                             FROM unnest(tsvector_to_array(to_tsvector('simple', $1))) AS lex))
                      END AS tsq
                    ) q
                    WHERE ($2::TEXT IS NULL OR m.session_id = $2 OR {DURABLE_GLOBAL_SESSION_ROWS})
                      AND m.superseded_by IS NULL
                      AND ($1 = '' OR (q.tsq IS NOT NULL
                           AND to_tsvector('simple', m.key || ' ' || m.content) @@ q.tsq))
                      AND m.agent_id = ANY($4)
                      AND ($5::TEXT::TIMESTAMPTZ IS NULL OR m.created_at >= $5::TEXT::TIMESTAMPTZ)
                      AND ($6::TEXT::TIMESTAMPTZ IS NULL OR m.created_at <= $6::TEXT::TIMESTAMPTZ)
                    ORDER BY score DESC, m.updated_at DESC
                    LIMIT $3
                    ",
                );
                client.query(
                    &stmt,
                    &[&q, &sid, &limit_i64, &allowed, &since_owned, &until_owned],
                )?
            };
            let entries = rows
                .iter()
                .map(Self::row_to_entry)
                .collect::<Result<Vec<MemoryEntry>>>()?;
            Self::touch_accessed(&mut client, &qualified_table, &entries);
            Ok(entries)
        })
        .await
    }

    async fn ensure_agent_uuid(&self, alias: &str) -> Result<String> {
        let client = self.client.get().clone();
        let qualified_agents = self.qualified_agents.clone();
        let alias = alias.to_string();
        run_on_os_thread(move || -> Result<String> {
            let mut client = client.get()?;
            let candidate = Uuid::new_v4().to_string();
            client.execute(
                &format!(
                    "INSERT INTO {qualified_agents} (id, alias, created_at)
                     VALUES ($1, $2, NOW())
                     ON CONFLICT (alias) DO NOTHING"
                ),
                &[&candidate, &alias],
            )?;
            let row: String = client
                .query_one(
                    &format!("SELECT id FROM {qualified_agents} WHERE alias = $1 LIMIT 1"),
                    &[&alias],
                )?
                .get(0);
            Ok(row)
        })
        .await
    }
}

impl ::zeroclaw_api::attribution::Attributable for PostgresMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Postgres)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn postgres_test_url() -> String {
        std::env::var("ZEROCLAW_TEST_POSTGRES_URL")
            .expect("set ZEROCLAW_TEST_POSTGRES_URL to run ignored PostgreSQL tests")
    }

    #[test]
    fn recall_time_filter_qualifies_alias_and_preserves_placeholder_order() {
        let cases = [
            (false, false, 4, ""),
            (true, false, 4, " AND m.created_at >= $4::TEXT::TIMESTAMPTZ"),
            (false, true, 4, " AND m.created_at <= $4::TEXT::TIMESTAMPTZ"),
            (
                true,
                true,
                4,
                " AND m.created_at >= $4::TEXT::TIMESTAMPTZ AND m.created_at <= $5::TEXT::TIMESTAMPTZ",
            ),
            (false, false, 5, ""),
            (true, false, 5, " AND m.created_at >= $5::TEXT::TIMESTAMPTZ"),
            (false, true, 5, " AND m.created_at <= $5::TEXT::TIMESTAMPTZ"),
            (
                true,
                true,
                5,
                " AND m.created_at >= $5::TEXT::TIMESTAMPTZ AND m.created_at <= $6::TEXT::TIMESTAMPTZ",
            ),
        ];

        for (since, until, first_placeholder, expected) in cases {
            assert_eq!(
                recall_time_filter(since, until, first_placeholder),
                expected
            );
        }
    }

    #[test]
    fn valid_identifiers_pass_validation() {
        assert!(validate_identifier("public", "schema").is_ok());
        assert!(validate_identifier("_memories_01", "table").is_ok());
    }

    #[test]
    fn invalid_identifiers_are_rejected() {
        assert!(validate_identifier("", "schema").is_err());
        assert!(validate_identifier("1bad", "schema").is_err());
        assert!(validate_identifier("bad-name", "table").is_err());
    }

    #[test]
    fn parse_category_maps_known_and_custom_values() {
        assert_eq!(PostgresMemory::parse_category("core"), MemoryCategory::Core);
        assert_eq!(
            PostgresMemory::parse_category("daily"),
            MemoryCategory::Daily
        );
        assert_eq!(
            PostgresMemory::parse_category("conversation"),
            MemoryCategory::Conversation
        );
        assert_eq!(
            PostgresMemory::parse_category("custom_notes"),
            MemoryCategory::Custom("custom_notes".into())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drop_on_thread_drops_value_on_plain_os_thread() {
        let (tx, rx) = oneshot::channel::<bool>();

        struct DropGuard(Option<oneshot::Sender<bool>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                // true  → dropped on a plain OS thread (no active Tokio runtime) ✓
                // false → dropped on a Tokio runtime thread ✗
                let on_plain_thread = tokio::runtime::Handle::try_current().is_err();
                let _ = self.0.take().unwrap().send(on_plain_thread);
            }
        }

        // Drop DropOnThread from inside the Tokio runtime — this is the
        // scenario that caused the nested-runtime panic in production.
        drop(DropOnThread::new(DropGuard(Some(tx))));

        let on_plain_thread = rx.await.expect("DropGuard did not fire");
        assert!(
            on_plain_thread,
            "DropOnThread must run Drop on a plain OS thread, not a Tokio runtime thread"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_does_not_panic_inside_tokio_runtime() {
        let outcome = std::panic::catch_unwind(|| {
            PostgresMemory::new(
                "test",
                "postgres://zeroclaw:password@127.0.0.1:1/zeroclaw",
                "public",
                "memories",
                Some(1),
                None,
                None,
                None,
                0.7,
                0.3,
            )
        });

        assert!(outcome.is_ok(), "PostgresMemory::new should not panic");
        assert!(
            outcome.unwrap().is_err(),
            "PostgresMemory::new should return a connect error for an unreachable endpoint"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn new_with_pgvector_enabled_does_not_panic_inside_tokio_runtime() {
        let outcome = std::panic::catch_unwind(|| {
            PostgresMemory::new(
                "test",
                "postgres://zeroclaw:password@127.0.0.1:1/zeroclaw",
                "public",
                "memories",
                Some(1),
                Some(true),
                Some(4),
                None,
                0.7,
                0.3,
            )
        });

        assert!(
            outcome.is_ok(),
            "PostgresMemory::new should not panic with pgvector enabled"
        );
        assert!(
            outcome.unwrap().is_err(),
            "PostgresMemory::new should return a connect error for an unreachable endpoint"
        );
    }

    struct TestSchema {
        admin: Client,
        name: String,
    }

    impl TestSchema {
        fn create(database_url: &str, purpose: &str) -> Self {
            let name = format!("zc_mem_{purpose}_{}", std::process::id());
            let mut admin = Client::connect(database_url, NoTls).unwrap();
            admin
                .batch_execute(&format!(
                    "DROP SCHEMA IF EXISTS {0} CASCADE; CREATE SCHEMA {0}",
                    quote_identifier(&name)
                ))
                .unwrap();
            Self { admin, name }
        }
    }

    impl Drop for TestSchema {
        fn drop(&mut self) {
            let _ = self.admin.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                quote_identifier(&self.name)
            ));
        }
    }

    /// Live regression for the nested-runtime panic in the pgvector-enabled
    /// construction path: `try_enable_pgvector` must run inside the
    /// `postgres-memory-init` OS thread, because the synchronous postgres
    /// client calls `block_on` internally and panics on a Tokio runtime
    /// thread. The pgvector extension does not need to be installed in the
    /// target database — an unavailable extension takes the graceful
    /// keyword-only fallback, while the pre-fix code panics before that
    /// fallback is reached.
    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_new_with_pgvector_enabled_from_tokio_runtime_does_not_panic() {
        let database_url = std::env::var("ZEROCLAW_TEST_POSTGRES_URL")
            .expect("set ZEROCLAW_TEST_POSTGRES_URL to run ignored PostgreSQL tests");
        let schema = TestSchema::create(&database_url, "vec");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let memory = runtime.block_on(async {
            PostgresMemory::new(
                "test",
                &database_url,
                &schema.name,
                "memories",
                Some(5),
                Some(true),
                Some(4),
                None,
                0.7,
                0.3,
            )
        });

        let memory =
            memory.expect("pgvector-enabled construction from a Tokio runtime should succeed");
        drop(memory);
        drop(runtime);
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_backend_round_trip_uses_isolated_schema() {
        let database_url = postgres_test_url();
        let schema = TestSchema::create(&database_url, "round_trip");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let reopen = || {
                PostgresMemory::new(
                    "ci",
                    &database_url,
                    &schema.name,
                    "memories",
                    Some(5),
                    Some(false),
                    None,
                    None,
                    0.7,
                    0.3,
                )
                .expect("open PostgreSQL memory backend")
            };
            let memory = reopen();

            memory
                .store(
                    "ci_key",
                    "PostgreSQL CI value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                )
                .await
                .unwrap();
            drop(memory);
            let memory = reopen();
            let stored = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(stored.content, "PostgreSQL CI value");
            assert_eq!(stored.category, MemoryCategory::Core);
            assert_eq!(stored.session_id.as_deref(), Some("ci_session"));
            assert_eq!(memory.count().await.unwrap(), 1);
            assert!(memory.health_check().await);

            memory
                .store(
                    "ci_key",
                    "PostgreSQL CI updated value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                )
                .await
                .unwrap();
            drop(memory);
            let memory = reopen();
            let stored = memory.get("ci_key").await.unwrap().unwrap();
            assert_eq!(stored.content, "PostgreSQL CI updated value");
            assert_eq!(stored.category, MemoryCategory::Core);
            assert_eq!(stored.session_id.as_deref(), Some("ci_session"));
            assert_eq!(memory.count().await.unwrap(), 1);

            let entries = memory
                .list(Some(&MemoryCategory::Core), Some("ci_session"))
                .await
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].content, "PostgreSQL CI updated value");
            assert!(
                memory
                    .list(Some(&MemoryCategory::Core), Some("ci_other_session"))
                    .await
                    .unwrap()
                    .is_empty()
            );

            let sibling_id = memory.ensure_agent_uuid("sibling").await.unwrap();
            memory
                .store_with_agent(
                    "ci_key",
                    "Sibling agent value",
                    MemoryCategory::Core,
                    Some("ci_session"),
                    None,
                    None,
                    Some(&sibling_id),
                )
                .await
                .unwrap();
            assert_eq!(memory.count().await.unwrap(), 2);
            let default_id = memory.ensure_agent_uuid("default").await.unwrap();
            assert!(
                memory
                    .forget_for_agent("ci_key", &default_id)
                    .await
                    .unwrap()
            );
            assert_eq!(memory.count().await.unwrap(), 1);
            let sibling_row = memory
                .get_for_agent("ci_key", &sibling_id)
                .await
                .unwrap()
                .expect("scoped deletion must preserve the sibling row");
            assert_eq!(sibling_row.content, "Sibling agent value");
            memory
                .store("ci_key", "Default again", MemoryCategory::Core, None)
                .await
                .unwrap();
            assert!(memory.forget("ci_key").await.unwrap());
            drop(memory);
            let memory = reopen();
            assert!(memory.get("ci_key").await.unwrap().is_none());
            assert_eq!(memory.count().await.unwrap(), 0);
            assert!(!memory.forget("ci_key").await.unwrap());
        });
    }

    #[test]
    #[ignore = "requires ZEROCLAW_TEST_POSTGRES_URL"]
    fn postgres_recall_accepts_text_date_bounds() {
        let database_url = postgres_test_url();
        let mut schema = TestSchema::create(&database_url, "recall_dates");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let memory = PostgresMemory::new(
            "ci",
            &database_url,
            &schema.name,
            "memories",
            Some(5),
            Some(false),
            None,
            None,
            0.7,
            0.3,
        )
        .unwrap();
        let default_id = runtime
            .block_on(memory.ensure_agent_uuid("default"))
            .unwrap();
        let sibling_id = runtime
            .block_on(memory.ensure_agent_uuid("sibling"))
            .unwrap();

        for (key, day, agent_id) in [
            ("before", 1, &default_id),
            ("inside", 2, &default_id),
            ("after", 3, &default_id),
            ("sibling", 2, &sibling_id),
        ] {
            let stamp = Utc.with_ymd_and_hms(2026, 1, day, 12, 0, 0).unwrap();
            schema
                .admin
                .execute(
                    &format!(
                        "INSERT INTO {} (id, key, content, category, created_at, updated_at, agent_id)
                         VALUES ($1, $1, 'fixture', 'core', $2, $2, $3)",
                        memory.qualified_table
                    ),
                    &[&key, &stamp, agent_id],
                )
                .unwrap();
        }

        let boundary = Some("2026-01-02T07:00:00-05:00");
        let keys = |entries: Vec<MemoryEntry>| {
            let mut keys: Vec<_> = entries.into_iter().map(|entry| entry.key).collect();
            keys.sort_unstable();
            keys
        };
        for (since, until, unscoped, scoped) in [
            (
                None,
                None,
                &["after", "before", "inside", "sibling"][..],
                &["after", "before", "inside"][..],
            ),
            (
                boundary,
                None,
                &["after", "inside", "sibling"][..],
                &["after", "inside"][..],
            ),
            (
                None,
                boundary,
                &["before", "inside", "sibling"][..],
                &["before", "inside"][..],
            ),
            (
                boundary,
                boundary,
                &["inside", "sibling"][..],
                &["inside"][..],
            ),
        ] {
            let entries = runtime
                .block_on(memory.recall("fixture", 10, None, since, until))
                .unwrap();
            assert_eq!(keys(entries), unscoped);
            let entries = runtime
                .block_on(memory.recall_for_agents(
                    &[&default_id],
                    "fixture",
                    10,
                    None,
                    since,
                    until,
                ))
                .unwrap();
            assert_eq!(keys(entries), scoped);
        }
    }

    #[test]
    fn rewrites_only_values_that_change_under_sanitization() {
        let distinct = vec![
            "slack_C123_1.2_user one".to_string(),
            "already_sanitized".to_string(),
            "whatsapp_123@g.us_alice".to_string(),
            "abc-DEF_123".to_string(),
        ];

        let rewrites = PostgresMemory::compute_session_id_rewrites(&distinct);
        assert_eq!(rewrites.len(), 2, "only the two raw forms need rewriting");

        let by_old: std::collections::HashMap<_, _> = rewrites.into_iter().collect();
        assert_eq!(
            by_old.get("slack_C123_1.2_user one").map(String::as_str),
            Some("slack_C123_1_2_user_one")
        );
        assert_eq!(
            by_old.get("whatsapp_123@g.us_alice").map(String::as_str),
            Some("whatsapp_123_g_us_alice")
        );
    }

    #[test]
    fn no_rewrites_when_all_values_already_sanitized() {
        let distinct = vec![
            "slack_C123_1_2_user_one".to_string(),
            "abc-DEF_123".to_string(),
            "".to_string(),
        ];
        let rewrites = PostgresMemory::compute_session_id_rewrites(&distinct);
        assert!(
            rewrites.is_empty(),
            "no UPDATE should be issued when every value is already sanitized"
        );
    }

    #[test]
    fn rewrite_plan_is_idempotent_when_reapplied() {
        let raw = "slack_C123_1.2_user one";
        let sanitized = sanitize_session_key(raw);

        let first = PostgresMemory::compute_session_id_rewrites(&[raw.to_string()]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, sanitized);

        let second = PostgresMemory::compute_session_id_rewrites(&[sanitized]);
        assert!(
            second.is_empty(),
            "re-running the plan over the rewritten value yields no further rewrite"
        );
    }
}

// ── Cerveau: tenant-scoped memory lifecycle (ADR-004) ───────────────────
//
// The upstream lifecycle (`hygiene::run_if_due` + `budget::compact_*`) is
// SQLite/filesystem-only and never touches this backend. Because every
// tenant's rows share one `memories` table keyed by `agent_id`, a single
// set-based statement enforces retention and per-tenant budget across ALL
// tenants at once — one query for 10k tenants, no per-tenant iteration.

/// Lifecycle tuning. Retention is age-based per category (`core` is durable
/// and never age-pruned); budget caps the retained rows per tenant per
/// category, overridable per tenant via the `*_tenant_quota` table.
#[derive(Debug, Clone)]
pub struct PgLifecycleConfig {
    /// Age cap for `conversation` rows; `None` disables conversation retention.
    pub conversation_retention_days: Option<i64>,
    /// Age cap for `daily` rows; `None` disables daily retention.
    pub daily_retention_days: Option<i64>,
    /// Default per-tenant row cap for `core` (durable) memories.
    pub core_max_rows_per_tenant: i64,
    /// Default per-tenant row cap for `daily` memories.
    pub daily_max_rows_per_tenant: i64,
    /// Default per-tenant row cap for `conversation` memories.
    pub conversation_max_rows_per_tenant: i64,
}

impl Default for PgLifecycleConfig {
    fn default() -> Self {
        Self {
            conversation_retention_days: Some(30),
            daily_retention_days: Some(180),
            core_max_rows_per_tenant: 2_000,
            daily_max_rows_per_tenant: 1_000,
            conversation_max_rows_per_tenant: 500,
        }
    }
}

/// Rows removed by one lifecycle pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PgLifecycleReport {
    pub retention_pruned: u64,
    pub budget_evicted: u64,
}

impl PostgresMemory {
    /// Schema-qualified name of the per-tenant quota-override table, derived
    /// from the (already schema-qualified) agents table so it lands in the
    /// same schema as `memories`.
    fn qualified_tenant_quota(&self) -> String {
        let schema = self
            .qualified_agents
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or("public");
        format!("{schema}.cerveau_tenant_quota")
    }

    /// Create the per-tenant quota-override table if absent. Idempotent.
    ///
    /// Rows are populated by the identity layer from a tenant's tier
    /// (foundation < pro < enterprise); an absent row falls back to the
    /// per-category default in [`PgLifecycleConfig`].
    pub async fn init_lifecycle_schema(&self) -> Result<()> {
        let client = self.client.get().clone();
        let quota = self.qualified_tenant_quota();
        let table = self.qualified_table.clone();
        run_on_os_thread(move || -> Result<()> {
            let mut client = client.get()?;
            client.batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS {quota} (
                     agent_id TEXT NOT NULL,
                     category TEXT NOT NULL,
                     max_rows BIGINT NOT NULL,
                     PRIMARY KEY (agent_id, category)
                 );
                 -- `importance` is only added by the pgvector migration; the
                 -- budget ranking needs it regardless of vector state, so
                 -- guarantee it here (idempotent).
                 ALTER TABLE {table} ADD COLUMN IF NOT EXISTS importance REAL;"
            ))?;
            Ok(())
        })
        .await
    }

    /// Upsert a per-tenant, per-category row cap (the tier override).
    pub async fn set_tenant_quota(
        &self,
        agent_id: &str,
        category: &str,
        max_rows: i64,
    ) -> Result<()> {
        let client = self.client.get().clone();
        let quota = self.qualified_tenant_quota();
        let agent_id = agent_id.to_string();
        let category = category.to_string();
        run_on_os_thread(move || -> Result<()> {
            let mut client = client.get()?;
            client.execute(
                &format!(
                    "INSERT INTO {quota} (agent_id, category, max_rows) VALUES ($1, $2, $3)
                     ON CONFLICT (agent_id, category) DO UPDATE SET max_rows = EXCLUDED.max_rows"
                ),
                &[&agent_id, &category, &max_rows],
            )?;
            Ok(())
        })
        .await
    }

    /// Run one lifecycle pass: age-based retention prune, then per-tenant
    /// budget eviction. Set-based; a single pass covers every tenant.
    pub async fn run_lifecycle(&self, cfg: &PgLifecycleConfig) -> Result<PgLifecycleReport> {
        let client = self.client.get().clone();
        let table = self.qualified_table.clone();
        let quota = self.qualified_tenant_quota();
        let cfg = cfg.clone();
        run_on_os_thread(move || -> Result<PgLifecycleReport> {
            let mut client = client.get()?;
            let mut report = PgLifecycleReport::default();

            // 1. Retention prune (conversation, daily). `core` is never
            //    age-pruned — it is the durable tier, bounded only by budget.
            let retention: [(&str, Option<i64>); 2] = [
                ("conversation", cfg.conversation_retention_days),
                ("daily", cfg.daily_retention_days),
            ];
            for (category, days) in retention {
                if let Some(days) = days {
                    let n = client.execute(
                        &format!(
                            "DELETE FROM {table}
                              WHERE category = $1
                                AND created_at < now() - make_interval(days => $2::int)"
                        ),
                        &[&category, &(days as i32)],
                    )?;
                    report.retention_pruned += n;
                }
            }

            // 2. Per-tenant budget eviction. Keep the top-N rows per agent
            //    per category (most important, then most recent); delete the
            //    overflow. The per-tenant cap is the tier override when
            //    present, else the category default.
            let budgets: [(&str, i64); 3] = [
                ("core", cfg.core_max_rows_per_tenant),
                ("daily", cfg.daily_max_rows_per_tenant),
                ("conversation", cfg.conversation_max_rows_per_tenant),
            ];
            for (category, default_cap) in budgets {
                let n = client.execute(
                    &format!(
                        "DELETE FROM {table} WHERE id IN (
                             SELECT r.id FROM (
                                 SELECT m.id, m.agent_id,
                                     row_number() OVER (
                                         PARTITION BY m.agent_id
                                         ORDER BY (m.superseded_by IS NULL) DESC,
                                                  m.importance DESC NULLS LAST, m.created_at DESC
                                     ) AS rn
                                 FROM {table} m WHERE m.category = $1
                             ) r
                             LEFT JOIN {quota} q
                                 ON q.agent_id = r.agent_id AND q.category = $1
                             WHERE r.rn > COALESCE(q.max_rows, $2::bigint)
                         )"
                    ),
                    &[&category, &default_cap],
                )?;
                report.budget_evicted += n;
            }

            Ok(report)
        })
        .await
    }
}
