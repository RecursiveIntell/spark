//! SQLite store: schema, migrations, FTS5 search, typed CRUD.
//! Single local file. WAL mode with synchronous=FULL, so a commit is synced
//! to the WAL before it returns. SQLite documents that as durable across an
//! application crash, an OS crash, and power loss. The UI is a rebuildable
//! projection of the DB.
use crate::models::*;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone)]
pub struct Db(pub std::sync::Arc<Mutex<Connection>>);

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Produce a valid RFC3339 timestamp strictly newer than the version being
/// replaced, even when the clock repeats or moves backwards. A malformed
/// legacy timestamp is replaced with a valid wall-clock timestamp.
fn next_idea_stamp(previous: &str, wall_clock: time::OffsetDateTime) -> rusqlite::Result<String> {
    use time::format_description::well_known::Rfc3339;
    let next = match time::OffsetDateTime::parse(previous, &Rfc3339) {
        Ok(old) if old >= wall_clock => old
            .checked_add(time::Duration::nanoseconds(1))
            .ok_or_else(|| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(
                    "idea timestamp overflow",
                )))
            })?,
        _ => wall_clock,
    };
    next.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))
}

fn tags_to_json(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".into())
}
fn tags_from_json(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

/// Why an idea update did not land. Callers must not treat these as success.
#[derive(Debug)]
pub enum IdeaWriteError {
    /// No row with this id.
    Missing,
    /// The row exists, but `updated_at` is no longer the version the caller edited.
    Conflict,
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for IdeaWriteError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

/// Outcome of appending a follow-up turn.
#[derive(Debug)]
pub enum FollowUpWrite {
    Stored(Box<FollowUp>),
    /// Another turn was saved after this question was asked.
    Moved,
    /// The idea was deleted.
    Missing,
}

pub struct IdeaUpdate<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub tags: &'a [String],
    pub cluster_id: Option<&'a str>,
    pub pinned: bool,
    pub expected_updated_at: &'a str,
}

pub fn open(path: &Path) -> rusqlite::Result<Db> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)?;
    init(&conn)?;
    // Idea text and provider credentials are private local data. Keep the app's
    // data directory owner-only and the SQLite file unreadable by other users.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    }
    Ok(Db(std::sync::Arc::new(Mutex::new(conn))))
}

#[cfg(test)]
pub fn open_memory() -> rusqlite::Result<Db> {
    let conn = Connection::open_in_memory()?;
    init(&conn)?;
    Ok(Db(std::sync::Arc::new(Mutex::new(conn))))
}

fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // NORMAL syncs the WAL at checkpoint time. A power loss can then drop
    // commits that already returned success. FULL syncs the WAL on each commit.
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(
        r"
        CREATE TABLE IF NOT EXISTS cluster (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            color TEXT NOT NULL DEFAULT '#798186',
            description TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            archived INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS idea (
            id TEXT PRIMARY KEY,
            cluster_id TEXT REFERENCES cluster(id) ON DELETE SET NULL,
            title TEXT NOT NULL DEFAULT '',
            body TEXT NOT NULL DEFAULT '',
            tags TEXT NOT NULL DEFAULT '[]',
            pinned INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT 'app'
        );
        CREATE INDEX IF NOT EXISTS idx_idea_cluster ON idea(cluster_id);
        CREATE INDEX IF NOT EXISTS idx_idea_updated ON idea(updated_at DESC);

        CREATE TABLE IF NOT EXISTS summary (
            id TEXT PRIMARY KEY,
            idea_id TEXT NOT NULL REFERENCES idea(id) ON DELETE CASCADE,
            mode TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            prompt_hash TEXT NOT NULL,
            content TEXT NOT NULL,
            tokens_in INTEGER,
            tokens_out INTEGER,
            latency_ms INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'ok'
        );
        CREATE INDEX IF NOT EXISTS idx_summary_idea ON summary(idea_id, created_at DESC);

        CREATE TABLE IF NOT EXISTS realization (
            id TEXT PRIMARY KEY,
            content TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            prompt_hash TEXT NOT NULL,
            scope TEXT NOT NULL DEFAULT '{}',
            idea_count INTEGER NOT NULL DEFAULT 0,
            chars INTEGER NOT NULL DEFAULT 0,
            summaries INTEGER NOT NULL DEFAULT 0,
            truncated_input INTEGER NOT NULL DEFAULT 0,
            tokens_in INTEGER,
            tokens_out INTEGER,
            latency_ms INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'ok'
        );
        CREATE INDEX IF NOT EXISTS idx_realization_created ON realization(created_at DESC);

        CREATE TABLE IF NOT EXISTS provider (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            base_url TEXT NOT NULL,
            api_key TEXT,
            default_model TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS settings (
            k TEXT PRIMARY KEY,
            v TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS idea_fts USING fts5(
            title, body, tags, content='idea', content_rowid='rowid'
        );
        CREATE TRIGGER IF NOT EXISTS idea_ai AFTER INSERT ON idea BEGIN
            INSERT INTO idea_fts(rowid, title, body, tags)
            VALUES (new.rowid, new.title, new.body, new.tags);
        END;
        CREATE TRIGGER IF NOT EXISTS idea_ad AFTER DELETE ON idea BEGIN
            INSERT INTO idea_fts(idea_fts, rowid, title, body, tags)
            VALUES ('delete', old.rowid, old.title, old.body, old.tags);
        END;
        CREATE TRIGGER IF NOT EXISTS idea_au AFTER UPDATE ON idea BEGIN
            INSERT INTO idea_fts(idea_fts, rowid, title, body, tags)
            VALUES ('delete', old.rowid, old.title, old.body, old.tags);
            INSERT INTO idea_fts(rowid, title, body, tags)
            VALUES (new.rowid, new.title, new.body, new.tags);
        END;
        ",
    )?;
    seed_defaults(conn)?;
    // "Hey Spark" (wake word) was removed; drop its settings from older databases.
    conn.execute("DELETE FROM settings WHERE k LIKE 'wake_word%'", [])?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 1 {
        // Schema v1 is the CREATE TABLE IF NOT EXISTS baseline. Later migrations
        // bump this and run their ALTERs before any new column is read.
        conn.pragma_update(None, "user_version", 1)?;
    }
    if version < 2 {
        // Nullable by design: do not fabricate provenance for legacy rows.
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             ALTER TABLE summary ADD COLUMN input_sha256 TEXT;
             ALTER TABLE summary ADD COLUMN source_revision TEXT;
             ALTER TABLE realization ADD COLUMN input_sha256 TEXT;
             ALTER TABLE realization ADD COLUMN source_manifest TEXT;
             PRAGMA user_version=2;
             COMMIT;"
        )?;
    }
    if version < 3 {
        // Follow-up questions about one idea. A turn is written once, whole,
        // after the model finishes: there are no partial rows to clean up.
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS followup (
                 id TEXT PRIMARY KEY,
                 idea_id TEXT NOT NULL REFERENCES idea(id) ON DELETE CASCADE,
                 seq INTEGER NOT NULL,
                 question TEXT NOT NULL,
                 answer TEXT NOT NULL,
                 status TEXT NOT NULL DEFAULT 'ok',
                 source_revision TEXT,
                 input_sha256 TEXT,
                 provider TEXT NOT NULL,
                 model TEXT NOT NULL,
                 prompt_hash TEXT NOT NULL,
                 tokens_in INTEGER,
                 tokens_out INTEGER,
                 latency_ms INTEGER NOT NULL DEFAULT 0,
                 created_at TEXT NOT NULL,
                 UNIQUE(idea_id, seq)
             );
             PRAGMA user_version=3;
             COMMIT;"
        )?;
    }
    Ok(())
}

fn seed_defaults(conn: &Connection) -> rusqlite::Result<()> {
    // Default inbox cluster.
    let has_inbox: bool = conn
        .query_row("SELECT COUNT(*) FROM cluster WHERE id='inbox'", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|c| c > 0)?;
    if !has_inbox {
        conn.execute(
            "INSERT INTO cluster (id,name,color,description,created_at,archived) VALUES ('inbox','Inbox','#798186','Unsorted captures',?1,0)",
            params![now()],
        )?;
    }
    // Default Ollama provider (zero-config, offline).
    let has_ollama: bool = conn
        .query_row("SELECT COUNT(*) FROM provider WHERE id='ollama'", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|c| c > 0)?;
    if !has_ollama {
        conn.execute(
            "INSERT INTO provider (id,kind,name,base_url,api_key,default_model,enabled) VALUES ('ollama','ollama','Ollama (local)','http://127.0.0.1:11434',NULL,'',1)",
            [],
        )?;
    }
    // NVIDIA NIM preset — Josh's preferred hosted provider (Nemotron 3.5 Lightning).
    // OpenAI-compatible; needs an API key from build.nvidia.com.
    // Seeded once. Deleting the preset in Settings must stick, so a missing
    // row on a database that was already set up means "removed", not "new".
    let has_nim: bool = conn
        .query_row("SELECT COUNT(*) FROM provider WHERE id='nim'", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|c| c > 0)?;
    let nim_seeded: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM settings WHERE k IN ('nim_preset_seeded','active_provider_id')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|c| c > 0)?;
    conn.execute(
        "INSERT OR IGNORE INTO settings (k,v) VALUES ('nim_preset_seeded','1')",
        [],
    )?;
    if !has_nim && !nim_seeded {
        conn.execute(
            "INSERT INTO provider (id,kind,name,base_url,api_key,default_model,enabled) VALUES ('nim','openai_compat','NVIDIA NIM','https://integrate.api.nvidia.com/v1',NULL,'nvidia/nemotron-3.5-lightning-30b-a3b',1)",
            [],
        )?;
    }
    // Settings defaults.
    let defaults = [
        ("active_provider_id", "ollama"),
        ("active_model", ""),
        ("summarize_mode_default", "distill"),
        ("follow_omarchy_theme", "1"),
        ("triage_enabled", "0"),
        // Tailscale web bridge. Off by default: nothing listens on the network
        // until the operator turns it on in Settings.
        ("bridge_enabled", "0"),
    ];
    for (k, v) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO settings (k,v) VALUES (?1,?2)",
            params![k, v],
        )?;
    }
    Ok(())
}

impl Db {
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read one raw setting value, or None if it is absent. Used for bridge
    /// configuration, which is parsed by its owner rather than here.
    pub fn raw_setting(&self, key: &str) -> Option<String> {
        self.conn()
            .query_row("SELECT v FROM settings WHERE k=?1", params![key], |r| {
                r.get::<_, String>(0)
            })
            .ok()
    }

    // ---- clusters ----
    pub fn list_clusters(&self) -> rusqlite::Result<Vec<Cluster>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT c.id,c.name,c.color,c.description,c.created_at,c.archived,
                    (SELECT COUNT(*) FROM idea i WHERE i.cluster_id=c.id) AS cnt
             FROM cluster c WHERE c.archived=0 ORDER BY c.created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Cluster {
                id: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                description: r.get(3)?,
                created_at: r.get(4)?,
                archived: r.get::<_, i64>(5)? != 0,
                idea_count: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn create_cluster(
        &self,
        name: &str,
        color: &str,
        description: &str,
    ) -> rusqlite::Result<Cluster> {
        let id = uuid::Uuid::new_v4().to_string();
        let created = now();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO cluster (id,name,color,description,created_at,archived) VALUES (?1,?2,?3,?4,?5,0)",
            params![id, name, color, description, created],
        )?;
        Ok(Cluster {
            id,
            name: name.into(),
            color: color.into(),
            description: description.into(),
            created_at: created,
            archived: false,
            idea_count: 0,
        })
    }

    pub fn rename_cluster(&self, id: &str, name: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("UPDATE cluster SET name=?1 WHERE id=?2", params![name, id])?;
        Ok(())
    }

    pub fn archive_cluster(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE cluster SET archived=1 WHERE id=?1 AND id<>'inbox'",
            params![id],
        )?;
        Ok(())
    }

    // ---- ideas ----
    pub fn create_idea(
        &self,
        cluster_id: Option<&str>,
        title: &str,
        body: &str,
        tags: &[String],
        source: &str,
    ) -> rusqlite::Result<Idea> {
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO idea (id,cluster_id,title,body,tags,pinned,created_at,updated_at,source) VALUES (?1,?2,?3,?4,?5,0,?6,?6,?7)",
            params![id, cluster_id, title, body, tags_to_json(tags), t, source],
        )?;
        Ok(Idea {
            id,
            cluster_id: cluster_id.map(|s| s.into()),
            title: title.into(),
            body: body.into(),
            tags: tags.to_vec(),
            pinned: false,
            created_at: t.clone(),
            updated_at: t,
            source: source.into(),
        })
    }

    pub fn get_idea(&self, id: &str) -> rusqlite::Result<Option<Idea>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id,cluster_id,title,body,tags,pinned,created_at,updated_at,source FROM idea WHERE id=?1",
            params![id],
            |r| Ok(Idea { id: r.get(0)?, cluster_id: r.get(1)?, title: r.get(2)?, body: r.get(3)?, tags: tags_from_json(&r.get::<_, String>(4)?), pinned: r.get::<_, i64>(5)? != 0, created_at: r.get(6)?, updated_at: r.get(7)?, source: r.get(8)? }),
        ).optional()
    }

    /// Compare-and-swap on `updated_at`. Returns the new timestamp.
    /// A caller holding a stale timestamp cannot overwrite a newer write.
    pub fn update_idea(&self, update: IdeaUpdate<'_>) -> Result<String, IdeaWriteError> {
        let conn = self.conn();
        let stamp = next_idea_stamp(update.expected_updated_at, time::OffsetDateTime::now_utc())?;
        let changed = conn.execute(
            "UPDATE idea SET title=?1, body=?2, tags=?3, cluster_id=?4, pinned=?5, updated_at=?6 WHERE id=?7 AND updated_at=?8",
            params![update.title, update.body, tags_to_json(update.tags), update.cluster_id, update.pinned as i64, stamp, update.id, update.expected_updated_at],
        )?;
        if changed == 1 {
            return Ok(stamp);
        }
        let exists: bool = conn
            .query_row("SELECT 1 FROM idea WHERE id=?1", params![update.id], |_| {
                Ok(true)
            })
            .optional()?
            .unwrap_or(false);
        if exists {
            Err(IdeaWriteError::Conflict)
        } else {
            Err(IdeaWriteError::Missing)
        }
    }

    pub fn delete_idea(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM idea WHERE id=?1", params![id])?;
        Ok(())
    }

    pub fn list_ideas(
        &self,
        cluster_id: Option<&str>,
        limit: i64,
    ) -> rusqlite::Result<Vec<IdeaListItem>> {
        let conn = self.conn();
        let base = "SELECT i.id,i.cluster_id,i.title,i.body,i.tags,i.pinned,i.updated_at,
                        (SELECT COUNT(*) FROM summary s WHERE s.idea_id=i.id) AS sc
                 FROM idea i ";
        let sql = match cluster_id {
            Some(_) => format!(
                "{base} WHERE i.cluster_id=?1 ORDER BY i.pinned DESC, i.updated_at DESC LIMIT ?2"
            ),
            None => format!("{base} ORDER BY i.pinned DESC, i.updated_at DESC LIMIT ?1"),
        };
        let mut stmt = conn.prepare(&sql)?;
        let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<IdeaListItem> {
            let body: String = r.get(3)?;
            Ok(IdeaListItem {
                id: r.get(0)?,
                cluster_id: r.get(1)?,
                title: r.get(2)?,
                preview: preview(&body),
                tags: tags_from_json(&r.get::<_, String>(4)?),
                pinned: r.get::<_, i64>(5)? != 0,
                updated_at: r.get(6)?,
                summary_count: r.get(7)?,
            })
        };
        let rows = match cluster_id {
            Some(c) => stmt.query_map(params![c, limit], map)?,
            None => stmt.query_map(params![limit], map)?,
        };
        rows.collect()
    }

    pub fn count_ideas(&self) -> rusqlite::Result<i64> {
        let conn = self.conn();
        conn.query_row("SELECT COUNT(*) FROM idea", [], |r| r.get(0))
    }

    pub fn search(&self, query: &str, limit: i64) -> rusqlite::Result<Vec<SearchResult>> {
        let conn = self.conn();
        // Sanitize into an FTS5 prefix query; quote each token to avoid syntax errors.
        let fts_q: String = query
            .split_whitespace()
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");
        if fts_q.is_empty() {
            return Ok(vec![]);
        }
        let mut stmt = conn.prepare(
            "SELECT i.id,i.cluster_id,i.title,i.body,i.tags,i.pinned,i.updated_at,
                    (SELECT COUNT(*) FROM summary s WHERE s.idea_id=i.id) AS sc,
                    snippet(idea_fts, 1, '⸢', '⸥', '…', 12) AS snip
             FROM idea_fts JOIN idea i ON i.rowid=idea_fts.rowid
             WHERE idea_fts MATCH ?1
             ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts_q, limit], |r| {
            let body: String = r.get(3)?;
            Ok(SearchResult {
                idea: IdeaListItem {
                    id: r.get(0)?,
                    cluster_id: r.get(1)?,
                    title: r.get(2)?,
                    preview: preview(&body),
                    tags: tags_from_json(&r.get::<_, String>(4)?),
                    pinned: r.get::<_, i64>(5)? != 0,
                    updated_at: r.get(6)?,
                    summary_count: r.get(7)?,
                },
                snippet: r.get::<_, String>(8).unwrap_or_default(),
            })
        })?;
        rows.collect()
    }

    // ---- summaries ----
    pub fn insert_summary(&self, s: &Summary) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO summary (id,idea_id,mode,provider,model,prompt_hash,content,tokens_in,tokens_out,latency_ms,created_at,status,input_sha256,source_revision)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![s.id, s.idea_id, s.mode, s.provider, s.model, s.prompt_hash, s.content, s.tokens_in, s.tokens_out, s.latency_ms, s.created_at, s.status, s.input_sha256, s.source_revision],
        )?;
        Ok(())
    }

    pub fn list_summaries(&self, idea_id: &str) -> rusqlite::Result<Vec<Summary>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id,idea_id,mode,provider,model,prompt_hash,content,tokens_in,tokens_out,latency_ms,created_at,status,input_sha256,source_revision
             FROM summary WHERE idea_id=?1 ORDER BY created_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map(params![idea_id], |r| {
            Ok(Summary {
                id: r.get(0)?,
                idea_id: r.get(1)?,
                mode: r.get(2)?,
                provider: r.get(3)?,
                model: r.get(4)?,
                prompt_hash: r.get(5)?,
                content: r.get(6)?,
                tokens_in: r.get(7)?,
                tokens_out: r.get(8)?,
                latency_ms: r.get(9)?,
                created_at: r.get(10)?,
                status: r.get(11)?,
                input_sha256: r.get(12)?,
                source_revision: r.get(13)?,
            })
        })?;
        rows.collect()
    }

    // ---- follow-up questions ----
    pub fn list_followups(&self, idea_id: &str) -> rusqlite::Result<Vec<FollowUp>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id,idea_id,seq,question,answer,status,source_revision,input_sha256,provider,model,prompt_hash,tokens_in,tokens_out,latency_ms,created_at
             FROM followup WHERE idea_id=?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![idea_id], |r| {
            Ok(FollowUp {
                id: r.get(0)?,
                idea_id: r.get(1)?,
                seq: r.get(2)?,
                question: r.get(3)?,
                answer: r.get(4)?,
                status: r.get(5)?,
                source_revision: r.get(6)?,
                input_sha256: r.get(7)?,
                provider: r.get(8)?,
                model: r.get(9)?,
                prompt_hash: r.get(10)?,
                tokens_in: r.get(11)?,
                tokens_out: r.get(12)?,
                latency_ms: r.get(13)?,
                created_at: r.get(14)?,
            })
        })?;
        rows.collect()
    }

    /// Append a turn only if the conversation still ends at `after_seq`, the
    /// last turn the model was shown. Returns the stored turn (with its seq),
    /// or `FollowUpWrite::Moved` when another turn landed first, or
    /// `Missing` when the idea is gone. Nothing is written in either case.
    pub fn append_followup(&self, turn: &FollowUp, after_seq: i64) -> rusqlite::Result<FollowUpWrite> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: bool = tx
            .query_row("SELECT COUNT(*) FROM idea WHERE id=?1", params![turn.idea_id], |r| r.get::<_, i64>(0))
            .map(|c| c > 0)?;
        if !exists {
            return Ok(FollowUpWrite::Missing);
        }
        let head: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM followup WHERE idea_id=?1",
            params![turn.idea_id],
            |r| r.get(0),
        )?;
        if head != after_seq {
            return Ok(FollowUpWrite::Moved);
        }
        let mut stored = turn.clone();
        stored.seq = head + 1;
        tx.execute(
            "INSERT INTO followup (id,idea_id,seq,question,answer,status,source_revision,input_sha256,provider,model,prompt_hash,tokens_in,tokens_out,latency_ms,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![stored.id, stored.idea_id, stored.seq, stored.question, stored.answer, stored.status, stored.source_revision, stored.input_sha256, stored.provider, stored.model, stored.prompt_hash, stored.tokens_in, stored.tokens_out, stored.latency_ms, stored.created_at],
        )?;
        tx.commit()?;
        Ok(FollowUpWrite::Stored(Box::new(stored)))
    }

    /// Remove an idea's whole conversation. Returns the number of turns removed.
    pub fn clear_followups(&self, idea_id: &str) -> rusqlite::Result<usize> {
        let conn = self.conn();
        conn.execute("DELETE FROM followup WHERE idea_id=?1", params![idea_id])
    }

    pub fn delete_summary(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM summary WHERE id=?1", params![id])?;
        Ok(())
    }

    // ---- realizations ----
    pub fn insert_realization(&self, r: &Realization) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO realization (id,content,provider,model,prompt_hash,scope,idea_count,chars,summaries,truncated_input,tokens_in,tokens_out,latency_ms,created_at,status,input_sha256,source_manifest)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                r.id, r.content, r.provider, r.model, r.prompt_hash, r.scope,
                r.idea_count, r.chars, r.summaries, r.truncated_input as i64,
                r.tokens_in, r.tokens_out, r.latency_ms, r.created_at, r.status, r.input_sha256, r.source_manifest
            ],
        )?;
        Ok(())
    }
    pub fn list_realizations(&self) -> rusqlite::Result<Vec<Realization>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id,content,provider,model,prompt_hash,scope,idea_count,chars,summaries,truncated_input,tokens_in,tokens_out,latency_ms,created_at,status,input_sha256,source_manifest
             FROM realization ORDER BY created_at DESC, rowid DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Realization {
                id: r.get(0)?,
                content: r.get(1)?,
                provider: r.get(2)?,
                model: r.get(3)?,
                prompt_hash: r.get(4)?,
                scope: r.get(5)?,
                idea_count: r.get(6)?,
                chars: r.get(7)?,
                summaries: r.get(8)?,
                truncated_input: r.get::<_, i64>(9)? != 0,
                tokens_in: r.get(10)?,
                tokens_out: r.get(11)?,
                latency_ms: r.get(12)?,
                created_at: r.get(13)?,
                status: r.get(14)?,
                input_sha256: r.get(15)?,
                source_manifest: r.get(16)?,
            })
        })?;
        rows.collect()
    }
    pub fn delete_realization(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM realization WHERE id=?1", params![id])?;
        Ok(())
    }

    // ---- providers ----
    pub fn list_providers(&self) -> rusqlite::Result<Vec<Provider>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id,kind,name,base_url,api_key,default_model,enabled FROM provider ORDER BY rowid ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok(Provider {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                base_url: r.get(3)?,
                api_key: r.get(4)?,
                default_model: r.get(5)?,
                enabled: r.get::<_, i64>(6)? != 0,
            })
        })?;
        rows.collect()
    }

    pub fn get_provider(&self, id: &str) -> rusqlite::Result<Option<Provider>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id,kind,name,base_url,api_key,default_model,enabled FROM provider WHERE id=?1",
            params![id],
            |r| {
                Ok(Provider {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    name: r.get(2)?,
                    base_url: r.get(3)?,
                    api_key: r.get(4)?,
                    default_model: r.get(5)?,
                    enabled: r.get::<_, i64>(6)? != 0,
                })
            },
        )
        .optional()
    }

    pub fn upsert_provider(&self, p: &Provider) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO provider (id,kind,name,base_url,api_key,default_model,enabled) VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,name=excluded.name,base_url=excluded.base_url,
               api_key=CASE WHEN excluded.base_url=provider.base_url AND excluded.kind=provider.kind
                    THEN COALESCE(excluded.api_key, provider.api_key) ELSE excluded.api_key END,
                default_model=excluded.default_model, enabled=excluded.enabled",
            params![p.id, p.kind, p.name, p.base_url, p.api_key, p.default_model, p.enabled as i64],
        )?;
        Ok(())
    }

    pub fn delete_provider(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        if id != "ollama" {
            tx.execute("DELETE FROM provider WHERE id=?1", params![id])?;
            let active: Option<String> = tx
                .query_row(
                    "SELECT v FROM settings WHERE k='active_provider_id'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if active.as_deref() == Some(id) {
                tx.execute(
                    "INSERT INTO settings (k,v) VALUES ('active_provider_id','ollama') \
                     ON CONFLICT(k) DO UPDATE SET v='ollama'",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO settings (k,v) VALUES ('active_model','') \
                     ON CONFLICT(k) DO UPDATE SET v=''",
                    [],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ---- settings ----
    pub fn get_settings(&self) -> rusqlite::Result<Settings> {
        let conn = self.conn();
        let get = |k: &str, d: &str| -> rusqlite::Result<String> {
            conn.query_row("SELECT v FROM settings WHERE k=?1", params![k], |r| {
                r.get(0)
            })
            .optional()
            .map(|o| o.unwrap_or_else(|| d.into()))
        };
        Ok(Settings {
            active_provider_id: get("active_provider_id", "ollama")?,
            active_model: get("active_model", "")?,
            active_cluster_id: get("active_cluster_id", "").ok().filter(|s| !s.is_empty()),
            summarize_mode_default: get("summarize_mode_default", "distill")?,
            follow_omarchy_theme: get("follow_omarchy_theme", "1")? == "1",
            triage_enabled: get("triage_enabled", "0")? == "1",
        })
    }

    pub fn set_setting(&self, k: &str, v: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if k == "active_provider_id" {
            tx.execute("UPDATE settings SET v='' WHERE k='active_model' AND NOT EXISTS (SELECT 1 FROM settings WHERE k='active_provider_id' AND v=?1)", [v])?;
        }
        tx.execute(
            "INSERT INTO settings (k,v) VALUES (?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            params![k, v],
        )?;
        tx.commit()
    }
}

fn preview(body: &str) -> String {
    let flat: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 120 {
        let s: String = flat.chars().take(120).collect();
        format!("{s}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_and_idea_crud() {
        let db = open_memory().unwrap();
        let c = db
            .create_cluster("edge-ai", "#de6145", "ESP32 + tinyML")
            .unwrap();
        let idea = db
            .create_idea(
                Some(&c.id),
                "LSTM on S3",
                "Run int4 LSTM at 32 tok/s",
                &["esp32".into(), "lstm".into()],
                "app",
            )
            .unwrap();
        let got = db.get_idea(&idea.id).unwrap().unwrap();
        assert_eq!(got.title, "LSTM on S3");
        assert_eq!(got.tags.len(), 2);
        db.update_idea(IdeaUpdate {
            id: &idea.id,
            title: "LSTM on S3 v2",
            body: "updated body",
            tags: &["esp32".into()],
            cluster_id: Some(&c.id),
            pinned: true,
            expected_updated_at: &idea.updated_at,
        })
        .unwrap();
        let got2 = db.get_idea(&idea.id).unwrap().unwrap();
        assert!(got2.pinned);
        assert_eq!(got2.title, "LSTM on S3 v2");
        let list = db.list_ideas(Some(&c.id), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].summary_count, 0);
        db.delete_idea(&idea.id).unwrap();
        assert!(db.get_idea(&idea.id).unwrap().is_none());
    }

    #[test]
    fn fts_search_finds_body_and_tags() {
        let db = open_memory().unwrap();
        db.create_idea(
            Some("inbox"),
            "Quantum KV",
            "lossless compression of the KV cache using poly codecs",
            &["kv".into()],
            "app",
        )
        .unwrap();
        db.create_idea(Some("inbox"), "Groceries", "buy milk and eggs", &[], "app")
            .unwrap();
        let hits = db.search("compression", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].idea.title, "Quantum KV");
        let hits2 = db.search("kv", 10).unwrap();
        assert_eq!(hits2.len(), 1);
        let none = db.search("nonexistentterm", 10).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn search_handles_special_chars() {
        let db = open_memory().unwrap();
        db.create_idea(Some("inbox"), "t", "hello world", &[], "app")
            .unwrap();
        // Must not panic / error on FTS-syntax characters.
        let _ = db.search("hello AND OR \" ( )", 10).unwrap();
        let hits = db.search("hello", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn search_snippet_preserves_literal_brackets_and_marks_matches() {
        let db = open_memory().unwrap();
        db.create_idea(
            Some("inbox"),
            "t",
            "literal [brackets] plus needle",
            &[],
            "app",
        )
        .unwrap();
        let hits = db.search("needle", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("[brackets]"),
            "literal brackets should remain text: {}",
            hits[0].snippet
        );
        assert!(
            hits[0].snippet.contains("⸢needle⸥"),
            "match markers should surround hit: {}",
            hits[0].snippet
        );
    }

    #[test]
    fn summary_history_and_cascade() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "b", &[], "app").unwrap();
        let s = Summary {
            id: uuid::Uuid::new_v4().to_string(),
            idea_id: idea.id.clone(),
            input_sha256: Some(crate::prompts::input_hash("b")),
            source_revision: Some(idea.updated_at.clone()),
            mode: "distill".into(),
            provider: "ollama".into(),
            model: "qwen3.5:0.8b".into(),
            prompt_hash: "abc".into(),
            content: "summary text".into(),
            tokens_in: Some(10),
            tokens_out: Some(20),
            latency_ms: 1234,
            created_at: now(),
            status: "ok".into(),
        };
        db.insert_summary(&s).unwrap();
        let list = db.list_summaries(&idea.id).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].content, "summary text");
        assert_eq!(list[0].input_sha256, s.input_sha256);
        assert_eq!(list[0].source_revision, s.source_revision);
        db.delete_idea(&idea.id).unwrap();
        assert!(db.list_summaries(&idea.id).unwrap().is_empty());
    }

    #[test]
    fn provider_key_preserved_on_partial_upsert() {
        let db = open_memory().unwrap();
        let p = Provider {
            id: "groq".into(),
            kind: "openai_compat".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            api_key: Some("secret".into()),
            default_model: "llama".into(),
            enabled: true,
        };
        db.upsert_provider(&p).unwrap();
        // Upsert without a key must NOT wipe the stored key.
        let p2 = Provider {
            api_key: None,
            ..p.clone()
        };
        db.upsert_provider(&p2).unwrap();
        let got = db.get_provider("groq").unwrap().unwrap();
        assert_eq!(got.api_key.as_deref(), Some("secret"));
        let view: ProviderView = got.into();
        assert!(view.has_key);
        let moved = Provider {
            base_url: "https://different.example/v1".into(),
            ..p2
        };
        db.upsert_provider(&moved).unwrap();
        assert!(db.get_provider("groq").unwrap().unwrap().api_key.is_none());
    }

    #[test]
    fn provider_change_invalidates_only_a_different_providers_model() {
        let db = open_memory().unwrap();
        db.set_setting("active_model", "my-model").unwrap();
        db.set_setting("active_provider_id", "ollama").unwrap();
        assert_eq!(db.get_settings().unwrap().active_model, "my-model");
        db.set_setting("active_provider_id", "nim").unwrap();
        assert!(db.get_settings().unwrap().active_model.is_empty());
    }

    #[test]
    fn deleting_active_provider_atomically_resets_settings() {
        let db = open_memory().unwrap();
        let p = Provider {
            id: "nim-test".into(),
            kind: "openai_compat".into(),
            name: "NIM test".into(),
            base_url: "https://example.test/v1".into(),
            api_key: None,
            default_model: "model-x".into(),
            enabled: true,
        };
        db.upsert_provider(&p).unwrap();
        db.set_setting("active_provider_id", "nim-test").unwrap();
        db.set_setting("active_model", "model-x").unwrap();
        db.delete_provider("nim-test").unwrap();
        let settings = db.get_settings().unwrap();
        assert_eq!(settings.active_provider_id, "ollama");
        assert_eq!(settings.active_model, "");
        assert!(db.get_provider("nim-test").unwrap().is_none());
    }

    #[test]
    fn v1_upgrade_keeps_legacy_summary_without_invented_provenance() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(None, "legacy", "body", &[], "app").unwrap();
        {
            let conn = db.conn();
            conn.execute_batch(
                "ALTER TABLE summary DROP COLUMN input_sha256;
                 ALTER TABLE summary DROP COLUMN source_revision;
                 ALTER TABLE realization DROP COLUMN input_sha256;
                 ALTER TABLE realization DROP COLUMN source_manifest;
                 PRAGMA user_version=1;"
            ).unwrap();
            conn.execute(
                "INSERT INTO summary (id,idea_id,mode,provider,model,prompt_hash,content,created_at)
                 VALUES ('legacy',?1,'distill','p','m','h','original','2026-01-01T00:00:00Z')",
                params![idea.id],
            ).unwrap();
            init(&conn).unwrap();
            init(&conn).unwrap();
        }
        let rows = db.list_summaries(&idea.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].content, "original");
        assert!(rows[0].input_sha256.is_none());
        assert!(rows[0].source_revision.is_none());
    }

    #[test]
    fn schema_user_version_is_set() {
        let db = open_memory().unwrap();
        let version: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
    }

    #[test]
    fn v2_database_gains_an_empty_followup_table_and_keeps_its_rows() {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        conn.execute_batch("DROP TABLE followup; PRAGMA user_version=2;").unwrap();
        conn.execute(
            "INSERT INTO idea (id,cluster_id,title,body,tags,pinned,created_at,updated_at,source) VALUES ('i','inbox','t','b','[]',0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','app')",
            [],
        ).unwrap();
        init(&conn).unwrap();
        let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, 3);
        let ideas: i64 = conn.query_row("SELECT COUNT(*) FROM idea", [], |r| r.get(0)).unwrap();
        let turns: i64 = conn.query_row("SELECT COUNT(*) FROM followup", [], |r| r.get(0)).unwrap();
        assert_eq!((ideas, turns), (1, 0));
    }

    #[test]
    fn triage_requires_explicit_opt_in() {
        let db = open_memory().unwrap();
        assert!(!db.get_settings().unwrap().triage_enabled);
        for (value, expected) in [("1", true), ("0", false), ("yes", false)] {
            db.set_setting("triage_enabled", value).unwrap();
            assert_eq!(db.get_settings().unwrap().triage_enabled, expected);
        }
    }

    #[test]
    fn settings_defaults_and_update() {
        let db = open_memory().unwrap();
        let s = db.get_settings().unwrap();
        assert_eq!(s.active_provider_id, "ollama");
        assert_eq!(s.summarize_mode_default, "distill");
        db.set_setting("active_model", "qwen3.5:0.8b").unwrap();
        assert_eq!(db.get_settings().unwrap().active_model, "qwen3.5:0.8b");
    }

    #[cfg(unix)]
    #[test]
    fn on_disk_store_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("private").join("spark.db");
        let _db = open(&db_path).unwrap();
        let dir_mode = std::fs::metadata(db_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[test]
    fn committed_idea_survives_reopen_under_full_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("durable.db");
        let id = {
            let db = open(&path).unwrap();
            let sync: i64 = db
                .conn()
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap();
            // SQLite: 2 is FULL. 1 is NORMAL, which can lose the last commits
            // on power loss even after the write has returned.
            assert_eq!(sync, 2, "idea commits must use synchronous=FULL");
            let mode: String = db
                .conn()
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
            db.create_idea(Some("inbox"), "keep", "after the process exits", &[], "app")
                .unwrap()
                .id
        };
        let db = open(&path).unwrap();
        let got = db
            .get_idea(&id)
            .unwrap()
            .expect("committed idea must survive close and reopen");
        assert_eq!(got.body, "after the process exits");
    }

    #[test]
    fn update_missing_idea_errors_not_silent() {
        // F-01: updating a deleted row must surface an error, not report success.
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "b", &[], "app").unwrap();
        db.delete_idea(&idea.id).unwrap();
        let res = db.update_idea(IdeaUpdate {
            id: &idea.id,
            title: "t2",
            body: "b2",
            tags: &[],
            cluster_id: Some("inbox"),
            pinned: false,
            expected_updated_at: &idea.updated_at,
        });
        assert!(matches!(res, Err(IdeaWriteError::Missing)));
    }

    #[test]
    fn idea_stamp_never_reuses_a_version_under_repeated_or_reversed_clock() {
        use time::format_description::well_known::Rfc3339;
        let clock = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(5);
        let initial = clock.format(&Rfc3339).unwrap();
        let first = next_idea_stamp(&initial, clock).unwrap();
        let second = next_idea_stamp(&first, clock).unwrap();
        let third = next_idea_stamp(&second, clock - time::Duration::seconds(1)).unwrap();
        let times = [initial, first, second, third]
            .map(|stamp| time::OffsetDateTime::parse(&stamp, &Rfc3339).unwrap());
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            next_idea_stamp("legacy-invalid", clock).unwrap(),
            clock.format(&Rfc3339).unwrap()
        );
    }

    #[test]
    fn stale_update_does_not_overwrite_a_newer_write() {
        let db = open_memory().unwrap();
        let idea = db
            .create_idea(Some("inbox"), "t", "original", &[], "cli")
            .unwrap();
        let seen = idea.updated_at.clone();
        let stamp = db
            .update_idea(IdeaUpdate {
                id: &idea.id,
                title: "t",
                body: "from the capture window",
                tags: &[],
                cluster_id: Some("inbox"),
                pinned: false,
                expected_updated_at: &seen,
            })
            .unwrap();
        let stale = db.update_idea(IdeaUpdate {
            id: &idea.id,
            title: "t",
            body: "stale main editor",
            tags: &[],
            cluster_id: Some("inbox"),
            pinned: false,
            expected_updated_at: &seen,
        });
        assert!(matches!(stale, Err(IdeaWriteError::Conflict)));
        let got = db.get_idea(&idea.id).unwrap().unwrap();
        assert_eq!(got.body, "from the capture window");
        assert_eq!(got.updated_at, stamp);
        let again = db
            .update_idea(IdeaUpdate {
                id: &idea.id,
                title: "t",
                body: "capture, revised",
                tags: &[],
                cluster_id: Some("inbox"),
                pinned: false,
                expected_updated_at: &stamp,
            })
            .unwrap();
        assert_ne!(again, stamp);
        assert_eq!(
            db.get_idea(&idea.id).unwrap().unwrap().body,
            "capture, revised"
        );
    }

    #[test]
    fn a_deleted_nim_preset_stays_deleted_after_restart() {
        let dir = std::env::temp_dir().join(format!("spark-nim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spark.db");
        {
            let db = open(&path).unwrap();
            assert!(
                db.get_provider("nim").unwrap().is_some(),
                "a fresh database gets the preset"
            );
            db.delete_provider("nim").unwrap();
        }
        let db = open(&path).unwrap();
        assert!(db.get_provider("nim").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_provider_protects_ollama() {
        let db = open_memory().unwrap();
        db.delete_provider("ollama").unwrap();
        assert!(db.get_provider("ollama").unwrap().is_some());
    }

    #[test]
    fn inbox_cannot_be_archived() {
        let db = open_memory().unwrap();
        db.archive_cluster("inbox").unwrap();
        let clusters = db.list_clusters().unwrap();
        assert!(clusters.iter().any(|c| c.id == "inbox"));
    }

    #[test]
    fn realizations_round_trip_and_delete() {
        let db = open_memory().unwrap();
        let mk = |id: &str, created: &str| Realization {
            id: id.into(),
            content: format!("content {id}"),
            provider: "ollama".into(),
            model: "m".into(),
            prompt_hash: "h".into(),
            scope: r#"{"cluster_id":null,"since_days":null,"include_summaries":false,"max_ideas":60}"#.into(),
            input_sha256: Some(crate::prompts::input_hash("example")),
            source_manifest: Some("[]".into()),
            idea_count: 3,
            chars: 100,
            summaries: 0,
            truncated_input: false,
            tokens_in: Some(10),
            tokens_out: Some(20),
            latency_ms: 5,
            created_at: created.into(),
            status: "ok".into(),
        };
        db.insert_realization(&mk("a", "2026-01-01T00:00:00Z")).unwrap();
        db.insert_realization(&mk("b", "2026-01-02T00:00:00Z")).unwrap();
        let list = db.list_realizations().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "b", "newest first");
        assert_eq!(list[1].content, "content a");
        assert_eq!(list[1].input_sha256, mk("a", "").input_sha256);
        assert_eq!(list[1].source_manifest.as_deref(), Some("[]"));
        db.delete_realization("a").unwrap();
        assert_eq!(db.list_realizations().unwrap().len(), 1);
    }

    #[test]
    fn removed_wake_word_settings_are_cleaned_from_an_older_database() {
        let db = open_memory().unwrap();
        db.set_setting("wake_word_enabled", "1").unwrap();
        // Re-running migrations (as on next launch) drops the removed keys.
        {
            let conn = db.conn();
            init(&conn).unwrap();
        }
        assert!(db.raw_setting("wake_word_enabled").is_none());
        assert!(db.raw_setting("active_provider_id").is_some());
    }
}
