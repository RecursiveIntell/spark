//! SQLite store: schema, migrations, FTS5 search, typed CRUD.
//! Single local file, WAL mode, crash-safe. The DB is the source of truth;
//! the UI is a rebuildable projection of it.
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

fn tags_to_json(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".into())
}
fn tags_from_json(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

pub fn open(path: &Path) -> rusqlite::Result<Db> {
    let existing = std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false);
    let io_error = |err: std::io::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(err));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::symlink_metadata(parent).map_err(io_error)?.file_type().is_symlink() {
                return Err(io_error(std::io::Error::other("database directory must not be a symlink")));
            }
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new().write(true).create(true).truncate(false)
            .mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path).map_err(io_error)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(io_error)?;
    }
    let conn = Connection::open(path)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if existing && version < 5 { backup_before_migration(&conn,path,version)?; }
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

fn backup_before_migration(conn: &Connection, path: &Path, version: i64) -> rusqlite::Result<()> {
    let io_error = |err: std::io::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(err));
    let dir = path.parent().ok_or(rusqlite::Error::InvalidQuery)?.join("backups");
    std::fs::create_dir_all(&dir).map_err(io_error)?;
    if std::fs::symlink_metadata(&dir).map_err(io_error)?.file_type().is_symlink() {
        return Err(io_error(std::io::Error::other("backup directory must not be a symlink")));
    }
    let backup = dir.join(format!("before-v{version}-{}.db",uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, OpenOptionsExt};
        std::fs::set_permissions(&dir,std::fs::Permissions::from_mode(0o700)).map_err(io_error)?;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&backup).map_err(io_error)?;
    }
    conn.execute("VACUUM INTO ?1",params![backup.to_string_lossy().as_ref()])?;
    let check = Connection::open_with_flags(&backup,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = check.pragma_query_value(None,"integrity_check",|row| row.get(0))?;
    if integrity != "ok" { return Err(rusqlite::Error::InvalidQuery); }
    drop(check);
    std::fs::File::open(&backup).and_then(|file| file.sync_all()).map_err(io_error)?;
    std::fs::File::open(&dir).and_then(|file| file.sync_all()).map_err(io_error)?;
    Ok(())
}

#[cfg(test)]
pub fn open_memory() -> rusqlite::Result<Db> {
    let conn = Connection::open_in_memory()?;
    init(&conn)?;
    Ok(Db(std::sync::Arc::new(Mutex::new(conn))))
}

fn init(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > 5 { return Err(rusqlite::Error::InvalidQuery); }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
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
    if version == 0 { migrate_v1(conn)?; }
    if version < 2 { migrate_v2(conn)?; }
    if version < 3 { migrate_v3(conn)?; }
    if version < 4 { migrate_v4(conn)?; }
    if version < 5 { migrate_v5(conn)?; }
    conn.pragma_update(None, "secure_delete", "ON")?;
    Ok(())
}

fn migrate_v1(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(r"
        CREATE TABLE idea_revision (
            idea_id TEXT NOT NULL REFERENCES idea(id) ON DELETE CASCADE,
            revision TEXT NOT NULL,
            cluster_id TEXT,
            title TEXT NOT NULL, body TEXT NOT NULL, tags TEXT NOT NULL,
            pinned INTEGER NOT NULL, source TEXT NOT NULL,
            recorded_at TEXT NOT NULL,
            PRIMARY KEY (idea_id, revision)
        );
        INSERT INTO idea_revision
            SELECT id,updated_at,cluster_id,title,body,tags,pinned,source,updated_at FROM idea;
        CREATE TRIGGER idea_revision_insert AFTER INSERT ON idea BEGIN
            INSERT INTO idea_revision VALUES(new.id,new.updated_at,new.cluster_id,new.title,new.body,new.tags,new.pinned,new.source,new.updated_at);
        END;
        CREATE TRIGGER idea_revision_update AFTER UPDATE ON idea
        WHEN new.updated_at <> old.updated_at BEGIN
            INSERT INTO idea_revision VALUES(new.id,new.updated_at,new.cluster_id,new.title,new.body,new.tags,new.pinned,new.source,new.updated_at);
        END;
        CREATE TABLE summary_receipt (
            summary_id TEXT PRIMARY KEY REFERENCES summary(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL UNIQUE,
            idea_id TEXT NOT NULL, input_revision TEXT NOT NULL,
            input_hash TEXT NOT NULL, prompt_hash_full TEXT NOT NULL,
            system_prompt TEXT NOT NULL,
            provider_id TEXT NOT NULL, provider_kind TEXT NOT NULL, base_url TEXT NOT NULL,
            temperature REAL NOT NULL,
            FOREIGN KEY (idea_id,input_revision) REFERENCES idea_revision(idea_id,revision) ON DELETE CASCADE
        );
        CREATE TABLE decision_receipt (
            id TEXT PRIMARY KEY,
            idea_id TEXT NOT NULL,
            input_revision TEXT NOT NULL,
            created_at TEXT NOT NULL,
            result_json TEXT NOT NULL,
            FOREIGN KEY (idea_id,input_revision) REFERENCES idea_revision(idea_id,revision) ON DELETE CASCADE
        );
        CREATE INDEX idx_decision_idea ON decision_receipt(idea_id,created_at);
        INSERT INTO idea_fts(idea_fts) VALUES('rebuild');
        PRAGMA user_version=1;
    ")?;
    tx.commit()
}

fn migrate_v2(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(r"
        CREATE TABLE capture_receipt (
            request_id TEXT PRIMARY KEY,
            input_hash TEXT NOT NULL,
            idea_id TEXT REFERENCES idea(id) ON DELETE SET NULL,
            committed_at TEXT NOT NULL
        );
        CREATE TABLE dictation_receipt (
            session_id TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            transcript TEXT NOT NULL,
            duration_secs REAL NOT NULL,
            created_at TEXT NOT NULL,
            idea_id TEXT,
            idea_revision TEXT,
            FOREIGN KEY (idea_id,idea_revision) REFERENCES idea_revision(idea_id,revision) ON DELETE CASCADE
        );
        PRAGMA user_version=2;
    ")?;
    tx.commit()
}

fn migrate_v3(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(r"
        ALTER TABLE idea ADD COLUMN deleted_at TEXT;
        CREATE INDEX idx_idea_trash ON idea(deleted_at);
        PRAGMA user_version=3;
    ")?;
    tx.commit()
}

fn migrate_v4(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(r"
        ALTER TABLE provider ADD COLUMN secret_slot TEXT;
        CREATE TABLE secret_cleanup (
            slot TEXT PRIMARY KEY,
            provider_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            base_url TEXT NOT NULL
        );
        PRAGMA user_version=4;
    ")?;
    tx.commit()
}

fn migrate_v5(conn: &Connection) -> rusqlite::Result<()> {
    let tx=conn.unchecked_transaction()?;
    tx.execute_batch(r"
        CREATE TABLE editor_draft (
            owner TEXT NOT NULL,
            draft_id TEXT NOT NULL,
            staged_seq INTEGER NOT NULL DEFAULT 0,
            committed_seq INTEGER NOT NULL DEFAULT 0,
            payload TEXT,
            PRIMARY KEY(owner,draft_id)
        );
        PRAGMA user_version=5;
    ")?;
    tx.commit()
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
    let has_nim: bool = conn
        .query_row("SELECT COUNT(*) FROM provider WHERE id='nim'", [], |r| {
            r.get::<_, i64>(0)
        })
        .map(|c| c > 0)?;
    if !has_nim {
        conn.execute(
            "INSERT INTO provider (id,kind,name,base_url,api_key,default_model,enabled) VALUES ('nim','openai_compat','NVIDIA NIM','https://integrate.api.nvidia.com/v1',NULL,'nvidia/nemotron-3.5-lightning-30b-a3b',1)",
            [],
        )?;
    }
    // Settings defaults.
    let defaults = [
        ("active_provider_id", "ollama"),
        ("allow_remote_inference", "0"),
        ("active_model", ""),
        ("summarize_mode_default", "distill"),
        ("follow_omarchy_theme", "1"),
        ("dictation_hotkey_mode", "hold"),
        ("wake_word_enabled", "0"),
        ("wake_word_model_path", ""),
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
        self.0.lock().expect("db mutex poisoned")
    }

    // ---- clusters ----
    pub fn list_clusters(&self) -> rusqlite::Result<Vec<Cluster>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT c.id,c.name,c.color,c.description,c.created_at,c.archived,
                    (SELECT COUNT(*) FROM idea i WHERE i.cluster_id=c.id AND i.deleted_at IS NULL) AS cnt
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

    pub fn create_cluster(&self, name: &str, color: &str, description: &str) -> rusqlite::Result<Cluster> {
        let id = uuid::Uuid::new_v4().to_string();
        let created = now();
        let conn = self.conn();
        conn.execute(
            "INSERT INTO cluster (id,name,color,description,created_at,archived) VALUES (?1,?2,?3,?4,?5,0)",
            params![id, name, color, description, created],
        )?;
        Ok(Cluster { id, name: name.into(), color: color.into(), description: description.into(), created_at: created, archived: false, idea_count: 0 })
    }

    pub fn rename_cluster(&self, id: &str, name: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("UPDATE cluster SET name=?1 WHERE id=?2", params![name, id])?;
        Ok(())
    }

    pub fn archive_cluster(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if tx.execute("UPDATE cluster SET archived=1 WHERE id=?1 AND id<>'inbox' AND archived=0",params![id])? == 0 {
            if id == "inbox" { return Ok(()); }
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute("UPDATE settings SET v='' WHERE k='active_cluster_id' AND v=?1",params![id])?;
        tx.commit()
    }

    // ---- ideas ----
    #[cfg(test)]
    pub fn create_idea(&self, cluster_id: Option<&str>, title: &str, body: &str, tags: &[String], source: &str) -> rusqlite::Result<Idea> {
        Self::write_idea(&self.conn(),cluster_id,title,body,tags,source)
    }

    fn write_idea(conn: &Connection, cluster_id: Option<&str>, title: &str, body: &str, tags: &[String], source: &str) -> rusqlite::Result<Idea> {
        let id = uuid::Uuid::new_v4().to_string();
        let t = now();
        if let Some(cluster) = cluster_id {
            let valid: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM cluster WHERE id=?1 AND archived=0)", params![cluster], |r| r.get(0))?;
            if !valid { return Err(rusqlite::Error::InvalidParameterName("missing or archived cluster".into())); }
        }
        conn.execute(
            "INSERT INTO idea (id,cluster_id,title,body,tags,pinned,created_at,updated_at,source) VALUES (?1,?2,?3,?4,?5,0,?6,?6,?7)",
            params![id,cluster_id,title,body,tags_to_json(tags),t,source],
        )?;
        Ok(Idea { id, cluster_id:cluster_id.map(str::to_owned), title:title.into(), body:body.into(), tags:tags.to_vec(), pinned:false, created_at:t.clone(), updated_at:t, source:source.into() })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_idea_with_dictation(&self, cluster_id: Option<&str>, title: &str, body: &str, tags: &[String], source: &str, owner: &str, sessions: &[String]) -> rusqlite::Result<Idea> {
        self.create_idea_with_draft(cluster_id,title,body,tags,source,owner,sessions,None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_idea_with_draft(&self, cluster_id: Option<&str>, title: &str, body: &str, tags: &[String], source: &str, owner: &str, sessions: &[String], ack: Option<&DraftAck>) -> rusqlite::Result<Idea> {
        let mut conn=self.conn();
        let tx=conn.transaction()?;
        let idea=Self::write_idea(&tx,cluster_id,title,body,tags,source)?;
        Self::consume_dictations(&tx,owner,sessions,&idea.id,&idea.updated_at)?;
        if let Some(ack)=ack { Self::ack_draft(&tx,owner,ack)?; }
        tx.commit()?;
        Ok(idea)
    }

    pub fn stage_draft(&self, owner: &str, ack:&DraftAck, payload:&DraftPayload) -> rusqlite::Result<()> {
        let json=serde_json::to_string(payload).map_err(|e|rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        self.conn().execute(
            "INSERT INTO editor_draft(owner,draft_id,staged_seq,committed_seq,payload) VALUES(?1,?2,?3,0,?4)
             ON CONFLICT(owner,draft_id) DO UPDATE SET staged_seq=excluded.staged_seq,payload=excluded.payload
             WHERE excluded.staged_seq>MAX(editor_draft.staged_seq,editor_draft.committed_seq)",
            params![owner,ack.id,ack.generation,json])?;
        Ok(())
    }

    fn ack_draft(conn:&Connection,owner:&str,ack:&DraftAck) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO editor_draft(owner,draft_id,staged_seq,committed_seq,payload) VALUES(?1,?2,0,?3,NULL)
             ON CONFLICT(owner,draft_id) DO UPDATE SET committed_seq=MAX(editor_draft.committed_seq,excluded.committed_seq),
             payload=CASE WHEN editor_draft.staged_seq<=excluded.committed_seq THEN NULL ELSE editor_draft.payload END",
            params![owner,ack.id,ack.generation])?;
        Ok(())
    }

    pub fn recover_pending_drafts(&self) -> rusqlite::Result<usize> {
        let mut conn=self.conn();
        let tx=conn.transaction()?;
        let pending:Vec<(String,String,i64,String)> = {
            let mut stmt=tx.prepare("SELECT owner,draft_id,staged_seq,payload FROM editor_draft WHERE payload IS NOT NULL AND staged_seq>committed_seq")?;
            let rows=stmt.query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut recovered=0;
        for (owner,id,generation,json) in pending {
            let Ok(payload) = serde_json::from_str::<DraftPayload>(&json) else {
                // Preserve unreadable data for recovery without blocking other drafts or startup.
                eprintln!("Spark: retained an unreadable editor draft for manual recovery");
                continue;
            };
            if !payload.title.trim().is_empty() || !payload.body.trim().is_empty() || !payload.tags.is_empty() {
                let source=format!("draft-recovery:{}",payload.idea_id.as_deref().unwrap_or("new"));
                let idea=Self::write_idea(&tx,Some("inbox"),&payload.title,&payload.body,&payload.tags,&source)?;
                for session in &payload.dictation_sessions {
                    tx.execute("UPDATE dictation_receipt SET idea_id=?1,idea_revision=?2 WHERE session_id=?3 AND owner=?4 AND idea_id IS NULL",params![idea.id,idea.updated_at,session,owner])?;
                }
                recovered+=1;
            }
            Self::ack_draft(&tx,&owner,&DraftAck{id,generation})?;
        }
        // No old frontend remains active at single-instance startup. Keep no
        // redundant cleared draft rows; pending content was committed above.
        tx.execute("DELETE FROM editor_draft WHERE payload IS NULL",[])?;
        tx.commit()?;
        Ok(recovered)
    }

    pub fn create_capture(&self, request_id: &str, input_hash: &str, body: &str) -> Result<(String,bool),String> {
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let existing: Option<(String,Option<String>)> = tx.query_row(
            "SELECT input_hash,idea_id FROM capture_receipt WHERE request_id=?1",params![request_id],|r| Ok((r.get(0)?,r.get(1)?))
        ).optional().map_err(|e| e.to_string())?;
        if let Some((hash,idea_id)) = existing {
            if hash != input_hash { return Err("capture request id reused with different content".into()); }
            let id = idea_id.ok_or("capture was previously committed but later purged")?;
            let active: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM idea WHERE id=?1 AND deleted_at IS NULL)",params![id],|r| r.get(0)).map_err(|e| e.to_string())?;
            if !active { return Err("capture was previously committed and is now in Trash".into()); }
            return Ok((id,false));
        }
        let idea = Self::write_idea(&tx,Some("inbox"),"",body,&[],"cli").map_err(|e| e.to_string())?;
        tx.execute("INSERT INTO capture_receipt VALUES(?1,?2,?3,?4)",params![request_id,input_hash,idea.id,now()]).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok((idea.id,true))
    }

    pub fn record_dictation(&self, session_id: &str, owner: &str, text: &str, duration: f64) -> rusqlite::Result<()> {
        if text.trim().is_empty() { return Ok(()); }
        self.conn().execute("INSERT INTO dictation_receipt(session_id,owner,transcript,duration_secs,created_at) VALUES(?1,?2,?3,?4,?5)",params![session_id,owner,text,duration,now()])?;
        Ok(())
    }

    fn consume_dictations(conn: &Connection, owner: &str, sessions: &[String], idea_id: &str, revision: &str) -> rusqlite::Result<()> {
        for session in sessions {
            let changed = conn.execute("UPDATE dictation_receipt SET idea_id=?1,idea_revision=?2 WHERE session_id=?3 AND owner=?4 AND idea_id IS NULL",params![idea_id,revision,session,owner])?;
            if changed != 1 { return Err(rusqlite::Error::InvalidParameterName("unknown, foreign, or already consumed dictation session".into())); }
        }
        Ok(())
    }

    pub fn recover_pending_dictations(&self) -> rusqlite::Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let pending: Vec<(String,String,String)> = {
            let mut stmt = tx.prepare("SELECT session_id,owner,transcript FROM dictation_receipt WHERE idea_id IS NULL ORDER BY created_at")?;
            let rows = stmt.query_map([],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (session,owner,text) in &pending {
            let idea = Self::write_idea(&tx,Some("inbox"),"Recovered dictation",text,&[],"dictation-recovery")?;
            Self::consume_dictations(&tx,owner,std::slice::from_ref(session),&idea.id,&idea.updated_at)?;
        }
        tx.commit()?;
        Ok(pending.len())
    }

    pub fn get_idea(&self, id: &str) -> rusqlite::Result<Option<Idea>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id,cluster_id,title,body,tags,pinned,created_at,updated_at,source FROM idea WHERE id=?1 AND deleted_at IS NULL",
            params![id],
            |r| Ok(Idea { id: r.get(0)?, cluster_id: r.get(1)?, title: r.get(2)?, body: r.get(3)?, tags: tags_from_json(&r.get::<_, String>(4)?), pinned: r.get::<_, i64>(5)? != 0, created_at: r.get(6)?, updated_at: r.get(7)?, source: r.get(8)? }),
        ).optional()
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn update_idea(&self, id: &str, title: &str, body: &str, tags: &[String], cluster_id: Option<&str>, pinned: bool, expected_updated_at: &str) -> Result<String, String> {
        self.update_idea_with_dictation(id,title,body,tags,cluster_id,pinned,expected_updated_at,"main",&[])
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn update_idea_with_dictation(&self, id: &str, title: &str, body: &str, tags: &[String], cluster_id: Option<&str>, pinned: bool, expected_updated_at: &str, owner: &str, sessions: &[String]) -> Result<String, String> {
        self.update_idea_with_draft(id,title,body,tags,cluster_id,pinned,expected_updated_at,owner,sessions,None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_idea_with_draft(&self, id: &str, title: &str, body: &str, tags: &[String], cluster_id: Option<&str>, pinned: bool, expected_updated_at: &str, owner: &str, sessions: &[String], ack: Option<&DraftAck>) -> Result<String, String> {
        let mut guard = self.conn();
        let conn = guard.transaction().map_err(|e| e.to_string())?;
        let previous: Option<(String, Option<String>)> = conn.query_row(
            "SELECT updated_at, cluster_id FROM idea WHERE id=?1 AND deleted_at IS NULL", params![id], |r| Ok((r.get(0)?, r.get(1)?))
        ).optional().map_err(|e| e.to_string())?;
        let (revision, previous_cluster) = match previous {
            Some(value) => value,
            None => {
                let deleted: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM idea WHERE id=?1 AND deleted_at IS NOT NULL)",params![id],|r| r.get(0)).map_err(|e| e.to_string())?;
                return Err(if deleted { "idea is in Trash; restore it before saving" } else { "idea not found — it may have been purged" }.into());
            }
        };
        if revision != expected_updated_at { return Err("idea revision conflict; reload or preserve your draft".into()); }
        if let Some(cluster) = cluster_id.filter(|id| Some(*id) != previous_cluster.as_deref()) {
            let valid: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM cluster WHERE id=?1 AND archived=0)", params![cluster], |r| r.get(0)).map_err(|e| e.to_string())?;
            if !valid { return Err("missing or archived cluster".into()); }
        }
        let mut revision_time = time::OffsetDateTime::now_utc();
        if let Ok(previous_time) = time::OffsetDateTime::parse(&revision, &time::format_description::well_known::Rfc3339) {
            if revision_time <= previous_time { revision_time = previous_time + time::Duration::nanoseconds(1); }
        }
        let updated = revision_time.format(&time::format_description::well_known::Rfc3339).map_err(|e| e.to_string())?;
        let changed = conn.execute(
            "UPDATE idea SET title=?1, body=?2, tags=?3, cluster_id=?4, pinned=?5, updated_at=?6 WHERE id=?7 AND updated_at=?8 AND deleted_at IS NULL",
            params![title, body, tags_to_json(tags), cluster_id, pinned as i64, updated, id, expected_updated_at],
        ).map_err(|e| e.to_string())?;
        if changed != 1 { return Err("idea revision conflict; reload or preserve your draft".into()); }
        Self::consume_dictations(&conn,owner,sessions,id,&updated).map_err(|e| e.to_string())?;
        if let Some(ack)=ack { Self::ack_draft(&conn,owner,ack).map_err(|e|e.to_string())?; }
        conn.commit().map_err(|e| e.to_string())?;
        Ok(updated)
    }

    #[cfg(test)]
    pub fn delete_idea(&self,id:&str) -> rusqlite::Result<()> {
        let revision = self.get_idea(id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?.updated_at;
        self.trash_idea(id,&revision)
    }
    pub fn trash_idea(&self, id: &str, expected_revision: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        if conn.execute("UPDATE idea SET deleted_at=?1 WHERE id=?2 AND updated_at=?3 AND deleted_at IS NULL",params![now(),id,expected_revision])? != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }
    pub fn restore_idea(&self,id:&str) -> rusqlite::Result<()> {
        if self.conn().execute("UPDATE idea SET deleted_at=NULL WHERE id=?1 AND deleted_at IS NOT NULL",params![id])? != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
        Ok(())
    }
    pub fn purge_idea(&self,id:&str) -> rusqlite::Result<()> {
        if self.conn().execute("DELETE FROM idea WHERE id=?1 AND deleted_at IS NOT NULL",params![id])? != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
        Ok(())
    }
    pub fn list_trash(&self) -> rusqlite::Result<Vec<(String,String,String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id,title,deleted_at FROM idea WHERE deleted_at IS NOT NULL ORDER BY deleted_at DESC LIMIT 500")?;
        let rows = stmt.query_map([],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        rows.collect()
    }

    pub fn list_ideas(&self, cluster_id: Option<&str>, limit: i64) -> rusqlite::Result<Vec<IdeaListItem>> {
        let limit = limit.clamp(1, 500);
        let conn = self.conn();
        let base = "SELECT i.id,i.cluster_id,i.title,i.body,i.tags,i.pinned,i.updated_at,
                        (SELECT COUNT(*) FROM summary s WHERE s.idea_id=i.id) AS sc
                 FROM idea i ";
        let sql = match cluster_id {
            Some(_) => format!("{base} WHERE i.cluster_id=?1 AND i.deleted_at IS NULL ORDER BY i.pinned DESC, i.updated_at DESC LIMIT ?2"),
            None => format!("{base} WHERE i.deleted_at IS NULL ORDER BY i.pinned DESC, i.updated_at DESC LIMIT ?1"),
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
        conn.query_row("SELECT COUNT(*) FROM idea WHERE deleted_at IS NULL", [], |r| r.get(0))
    }

    pub fn search(&self, query: &str, limit: i64) -> rusqlite::Result<Vec<SearchResult>> {
        let limit = limit.clamp(1, 100);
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
             WHERE idea_fts MATCH ?1 AND i.deleted_at IS NULL
             ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts_q, limit], |r| {
            let body: String = r.get(3)?;
            Ok(SearchResult {
                idea: IdeaListItem {
                    id: r.get(0)?, cluster_id: r.get(1)?, title: r.get(2)?,
                    preview: preview(&body), tags: tags_from_json(&r.get::<_, String>(4)?),
                    pinned: r.get::<_, i64>(5)? != 0, updated_at: r.get(6)?, summary_count: r.get(7)?,
                },
                snippet: r.get::<_, String>(8).unwrap_or_default(),
            })
        })?;
        rows.collect()
    }

    // ---- summaries ----
    #[cfg(test)]
    pub fn insert_summary(&self, s: &Summary) -> rusqlite::Result<()> {
        Self::write_summary(&self.conn(), s)
    }

    fn write_summary(conn: &Connection, s: &Summary) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO summary (id,idea_id,mode,provider,model,prompt_hash,content,tokens_in,tokens_out,latency_ms,created_at,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![s.id, s.idea_id, s.mode, s.provider, s.model, s.prompt_hash, s.content, s.tokens_in, s.tokens_out, s.latency_ms, s.created_at, s.status],
        )?;
        Ok(())
    }

    pub fn insert_summary_receipt(&self, s: &Summary, receipt: &SummaryReceipt) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let active: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM idea WHERE id=?1 AND deleted_at IS NULL)",params![s.idea_id],|r| r.get(0))?;
        if !active { return Err(rusqlite::Error::QueryReturnedNoRows); }
        Self::write_summary(&tx, s)?;
        tx.execute(
            "INSERT INTO summary_receipt (summary_id,run_id,idea_id,input_revision,input_hash,prompt_hash_full,system_prompt,provider_id,provider_kind,base_url,temperature) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![s.id,receipt.run_id,s.idea_id,receipt.input_revision,receipt.input_hash,receipt.prompt_hash_full,receipt.system_prompt,receipt.provider_id,receipt.provider_kind,receipt.base_url,receipt.temperature],
        )?;
        tx.commit()
    }

    pub fn get_summary_receipt(&self, summary_id: &str) -> rusqlite::Result<Option<SummaryReceipt>> {
        self.conn().query_row(
            "SELECT run_id,input_revision,input_hash,prompt_hash_full,system_prompt,provider_id,provider_kind,base_url,temperature FROM summary_receipt WHERE summary_id=?1",
            params![summary_id],
            |r| Ok(SummaryReceipt { run_id:r.get(0)?, input_revision:r.get(1)?, input_hash:r.get(2)?, prompt_hash_full:r.get(3)?, system_prompt:r.get(4)?, provider_id:r.get(5)?, provider_kind:r.get(6)?, base_url:r.get(7)?, temperature:r.get(8)? })
        ).optional()
    }

    pub fn insert_decision_receipt(&self, idea_id: &str, revision: &str, result: &crate::decisions::CascadeResult) -> rusqlite::Result<()> {
        let json = serde_json::to_string(result).map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        self.conn().execute("INSERT INTO decision_receipt VALUES(?1,?2,?3,?4,?5)", params![uuid::Uuid::new_v4().to_string(),idea_id,revision,now(),json])?;
        Ok(())
    }

    pub fn list_summaries(&self, idea_id: &str) -> rusqlite::Result<Vec<Summary>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id,idea_id,mode,provider,model,prompt_hash,content,tokens_in,tokens_out,latency_ms,created_at,status
             FROM summary WHERE idea_id=?1 AND EXISTS(SELECT 1 FROM idea WHERE idea.id=summary.idea_id AND deleted_at IS NULL) ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![idea_id], |r| {
            Ok(Summary { id: r.get(0)?, idea_id: r.get(1)?, mode: r.get(2)?, provider: r.get(3)?, model: r.get(4)?, prompt_hash: r.get(5)?, content: r.get(6)?, tokens_in: r.get(7)?, tokens_out: r.get(8)?, latency_ms: r.get(9)?, created_at: r.get(10)?, status: r.get(11)? })
        })?;
        rows.collect()
    }

    pub fn delete_summary(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        if conn.execute("DELETE FROM summary WHERE id=?1",params![id])? != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
        Ok(())
    }

    // ---- providers ----
    pub fn list_providers(&self) -> rusqlite::Result<Vec<Provider>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id,kind,name,base_url,api_key,default_model,enabled,secret_slot FROM provider ORDER BY rowid ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok(Provider { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, base_url: r.get(3)?, api_key: r.get(4)?, default_model: r.get(5)?, enabled: r.get::<_, i64>(6)? != 0, secret_slot: r.get(7)? })
        })?;
        rows.collect()
    }

    pub fn get_provider(&self, id: &str) -> rusqlite::Result<Option<Provider>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id,kind,name,base_url,api_key,default_model,enabled,secret_slot FROM provider WHERE id=?1",
            params![id],
            |r| Ok(Provider { id: r.get(0)?, kind: r.get(1)?, name: r.get(2)?, base_url: r.get(3)?, api_key: r.get(4)?, default_model: r.get(5)?, enabled: r.get::<_, i64>(6)? != 0, secret_slot: r.get(7)? }),
        ).optional()
    }

    pub fn upsert_provider(&self, p: &Provider) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("INSERT OR IGNORE INTO secret_cleanup SELECT secret_slot,id,kind,base_url FROM provider
            WHERE id=?1 AND secret_slot IS NOT NULL AND (base_url<>?2 OR kind<>?3 OR (?4 IS NOT NULL AND secret_slot<>?4) OR ?5 IS NOT NULL)",
            params![p.id,p.base_url,p.kind,p.secret_slot,p.api_key])?;
        tx.execute(
            "INSERT INTO provider (id,kind,name,base_url,api_key,default_model,enabled,secret_slot) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,name=excluded.name,base_url=excluded.base_url,
               api_key=CASE WHEN excluded.secret_slot IS NOT NULL THEN NULL WHEN excluded.base_url=provider.base_url AND excluded.kind=provider.kind THEN COALESCE(excluded.api_key,provider.api_key) ELSE excluded.api_key END,
               secret_slot=CASE WHEN excluded.api_key IS NOT NULL THEN NULL WHEN excluded.base_url=provider.base_url AND excluded.kind=provider.kind THEN COALESCE(excluded.secret_slot,provider.secret_slot) ELSE excluded.secret_slot END,
               default_model=excluded.default_model,enabled=excluded.enabled",
            params![p.id,p.kind,p.name,p.base_url,p.api_key,p.default_model,p.enabled as i64,p.secret_slot],
        )?;
        if let Some(slot) = &p.secret_slot {
            tx.execute("DELETE FROM secret_cleanup WHERE slot=?1",params![slot])?;
        }
        tx.commit()
    }

    pub fn queue_secret_cleanup(&self, p: &Provider, slot: &str) -> rusqlite::Result<()> {
        self.conn().execute("INSERT INTO secret_cleanup VALUES (?1,?2,?3,?4)",params![slot,p.id,p.kind,p.base_url])?;
        Ok(())
    }

    pub fn pending_secret_cleanup(&self) -> rusqlite::Result<Vec<(String,String,String,String)>> {
        let conn=self.conn();
        let mut stmt=conn.prepare("SELECT slot,provider_id,kind,base_url FROM secret_cleanup ORDER BY rowid LIMIT 2")?;
        let rows=stmt.query_map([],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        rows.collect()
    }

    pub fn finish_secret_cleanup(&self, slot: &str) -> rusqlite::Result<()> {
        self.conn().execute("DELETE FROM secret_cleanup WHERE slot=?1",params![slot])?;
        Ok(())
    }

    pub fn clear_provider_key(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn=self.conn();
        let tx=conn.transaction()?;
        tx.execute("INSERT OR IGNORE INTO secret_cleanup SELECT secret_slot,id,kind,base_url FROM provider WHERE id=?1 AND secret_slot IS NOT NULL",params![id])?;
        if tx.execute("UPDATE provider SET api_key=NULL,secret_slot=NULL WHERE id=?1",params![id])? != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.commit()
    }

    pub fn delete_provider(&self, id: &str) -> rusqlite::Result<()> {
        let mut conn = self.0.lock().expect("db mutex poisoned");
        let tx = conn.transaction()?;
        if id != "ollama" {
            tx.execute("INSERT OR IGNORE INTO secret_cleanup SELECT secret_slot,id,kind,base_url FROM provider WHERE id=?1 AND secret_slot IS NOT NULL",params![id])?;
            if tx.execute("DELETE FROM provider WHERE id=?1", params![id])? != 1 { return Err(rusqlite::Error::QueryReturnedNoRows); }
            let active: Option<String> = tx.query_row(
                "SELECT v FROM settings WHERE k='active_provider_id'",
                [],
                |r| r.get(0),
            ).optional()?;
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
            conn.query_row("SELECT v FROM settings WHERE k=?1", params![k], |r| r.get(0))
                .optional().map(|o| o.unwrap_or_else(|| d.into()))
        };
        Ok(Settings {
            allow_remote_inference: get("allow_remote_inference", "0")? == "1",
            active_provider_id: get("active_provider_id", "ollama")?,
            active_model: get("active_model", "")?,
            active_cluster_id: get("active_cluster_id", "").ok().filter(|s| !s.is_empty()),
            summarize_mode_default: get("summarize_mode_default", "distill")?,
            follow_omarchy_theme: get("follow_omarchy_theme", "1")? == "1",
            dictation_hotkey_mode: get("dictation_hotkey_mode", "hold")?,
            wake_word_enabled: get("wake_word_enabled", "0")? == "1",
            wake_word_model_path: get("wake_word_model_path", "").ok().filter(|s| !s.is_empty()),
        })
    }

    pub fn set_setting(&self, k: &str, v: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute("INSERT INTO settings (k,v) VALUES (?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, v])?;
        Ok(())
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
        let c = db.create_cluster("edge-ai", "#de6145", "ESP32 + tinyML").unwrap();
        let idea = db.create_idea(Some(&c.id), "LSTM on S3", "Run int4 LSTM at 32 tok/s", &["esp32".into(), "lstm".into()], "app").unwrap();
        let got = db.get_idea(&idea.id).unwrap().unwrap();
        assert_eq!(got.title, "LSTM on S3");
        assert_eq!(got.tags.len(), 2);
        db.update_idea(&idea.id, "LSTM on S3 v2", "updated body", &["esp32".into()], Some(&c.id), true, &idea.updated_at).unwrap();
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
        db.create_idea(Some("inbox"), "Quantum KV", "lossless compression of the KV cache using poly codecs", &["kv".into()], "app").unwrap();
        db.create_idea(Some("inbox"), "Groceries", "buy milk and eggs", &[], "app").unwrap();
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
        db.create_idea(Some("inbox"), "t", "hello world", &[], "app").unwrap();
        // Must not panic / error on FTS-syntax characters.
        let _ = db.search("hello AND OR \" ( )", 10).unwrap();
        let hits = db.search("hello", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn search_snippet_preserves_literal_brackets_and_marks_matches() {
        let db = open_memory().unwrap();
        db.create_idea(Some("inbox"), "t", "literal [brackets] plus needle", &[], "app").unwrap();
        let hits = db.search("needle", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains("[brackets]"), "literal brackets should remain text: {}", hits[0].snippet);
        assert!(hits[0].snippet.contains("⸢needle⸥"), "match markers should surround hit: {}", hits[0].snippet);
    }

    #[test]
    fn summary_history_and_cascade() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "b", &[], "app").unwrap();
        let s = Summary { id: uuid::Uuid::new_v4().to_string(), idea_id: idea.id.clone(), mode: "distill".into(), provider: "ollama".into(), model: "qwen3.5:0.8b".into(), prompt_hash: "abc".into(), content: "summary text".into(), tokens_in: Some(10), tokens_out: Some(20), latency_ms: 1234, created_at: now(), status: "ok".into() };
        db.insert_summary(&s).unwrap();
        let list = db.list_summaries(&idea.id).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].content, "summary text");
        db.delete_idea(&idea.id).unwrap();
        assert!(db.list_summaries(&idea.id).unwrap().is_empty());
    }

    #[test]
    fn provider_key_preserved_on_partial_upsert() {
        let db = open_memory().unwrap();
        let p = Provider { id: "groq".into(), kind: "openai_compat".into(), name: "Groq".into(), base_url: "https://api.groq.com/openai/v1".into(), api_key: Some("secret".into()), secret_slot: None, default_model: "llama".into(), enabled: true };
        db.upsert_provider(&p).unwrap();
        // Upsert without a key must NOT wipe the stored key.
        let p2 = Provider { api_key: None, ..p.clone() };
        db.upsert_provider(&p2).unwrap();
        let got = db.get_provider("groq").unwrap().unwrap();
        assert_eq!(got.api_key.as_deref(), Some("secret"));
        let view: ProviderView = got.into();
        assert!(view.has_key);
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
            secret_slot: None,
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
    fn settings_defaults_and_update() {
        let db = open_memory().unwrap();
        let s = db.get_settings().unwrap();
        assert_eq!(s.active_provider_id, "ollama");
        assert_eq!(s.summarize_mode_default, "distill");
        assert_eq!(s.dictation_hotkey_mode, "hold");
        db.set_setting("dictation_hotkey_mode", "toggle").unwrap();
        assert_eq!(db.get_settings().unwrap().dictation_hotkey_mode, "toggle");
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
        let dir_mode = std::fs::metadata(db_path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    #[test]
    fn update_missing_idea_errors_not_silent() {
        // F-01: updating a deleted row must surface an error, not report success.
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "b", &[], "app").unwrap();
        db.delete_idea(&idea.id).unwrap();
        let res = db.update_idea(&idea.id, "t2", "b2", &[], Some("inbox"), false, &idea.updated_at);
        assert!(res.unwrap_err().contains("Trash"));
    }

    #[test]
    fn draft_watermark_prevents_late_ipc_from_resurrecting_saved_text() {
        let db=open_memory().unwrap();
        let idea=db.create_idea(Some("inbox"),"t","old",&[],"app").unwrap();
        let payload=DraftPayload{idea_id:Some(idea.id.clone()),title:"t".into(),body:"edited".into(),tags:vec![],dictation_sessions:vec![]};
        let ack=DraftAck{id:"editor".into(),generation:1};
        db.stage_draft("main",&ack,&payload).unwrap();
        db.update_idea_with_draft(&idea.id,"t","edited",&[],Some("inbox"),false,&idea.updated_at,"main",&[],Some(&ack)).unwrap();
        db.stage_draft("main",&ack,&payload).unwrap();
        assert_eq!(db.recover_pending_drafts().unwrap(),0);
    }

    #[test]
    fn unreadable_draft_does_not_block_other_drafts_or_discard_tags() {
        let db = open_memory().unwrap();
        db.conn().execute(
            "INSERT INTO editor_draft(owner,draft_id,staged_seq,committed_seq,payload) VALUES('main','broken',1,0,'{')",
            [],
        ).unwrap();
        let draft = DraftPayload {
            idea_id: None, title: String::new(), body: String::new(),
            tags: vec!["architecture".into()], dictation_sessions: vec![],
        };
        db.stage_draft("main", &DraftAck { id: "valid".into(), generation: 1 }, &draft).unwrap();
        assert_eq!(db.recover_pending_drafts().unwrap(), 1);
        assert_eq!(db.recover_pending_drafts().unwrap(), 0);
        let raw: String = db.conn().query_row(
            "SELECT payload FROM editor_draft WHERE draft_id='broken'", [], |row| row.get(0),
        ).unwrap();
        assert_eq!(raw, "{");
        assert_eq!(db.search("architecture", 10).unwrap().len(), 1);
    }

    #[test]
    fn newer_draft_survives_previous_save_and_recovers_once() {
        let db=open_memory().unwrap();
        let idea=db.create_idea(Some("inbox"),"t","old",&[],"app").unwrap();
        let payload=DraftPayload{idea_id:Some(idea.id.clone()),title:"t".into(),body:"newer".into(),tags:vec![],dictation_sessions:vec![]};
        let ack=DraftAck{id:"editor".into(),generation:1};
        db.stage_draft("main",&DraftAck{id:"editor".into(),generation:2},&payload).unwrap();
        db.update_idea_with_draft(&idea.id,"t","first",&[],Some("inbox"),false,&idea.updated_at,"main",&[],Some(&ack)).unwrap();
        assert_eq!(db.recover_pending_drafts().unwrap(),1);
        assert_eq!(db.recover_pending_drafts().unwrap(),0);
        assert_eq!(db.count_ideas().unwrap(),2);
        assert_eq!(db.get_idea(&idea.id).unwrap().unwrap().body,"first");
        assert_eq!(db.search("newer",10).unwrap().len(),1);
    }

    #[test]
    fn stale_revision_cannot_overwrite_newer_text() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "original", &[], "app").unwrap();
        let revision = db.update_idea(&idea.id, "t", "first", &[], Some("inbox"), false, &idea.updated_at).unwrap();
        assert_ne!(revision, idea.updated_at);
        assert!(db.update_idea(&idea.id, "t", "stale", &[], Some("inbox"), false, &idea.updated_at).unwrap_err().contains("revision conflict"));
        assert_eq!(db.get_idea(&idea.id).unwrap().unwrap().body, "first");
    }

    #[test]
    fn revisions_preserve_input_and_receipt_commits_atomically() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"), "t", "original", &[], "app").unwrap();
        let _ = db.update_idea(&idea.id, "t", "edited", &[], Some("inbox"), false, &idea.updated_at).unwrap();
        let old: String = db.conn().query_row("SELECT body FROM idea_revision WHERE idea_id=?1 AND revision=?2", params![idea.id,idea.updated_at], |r| r.get(0)).unwrap();
        assert_eq!(old,"original");
        let summary = Summary { id:"receipt-test".into(), idea_id:idea.id.clone(), mode:"distill".into(), provider:"local".into(), model:"test".into(), prompt_hash:"old-format".into(), content:"summary".into(), tokens_in:None, tokens_out:None, latency_ms:0, created_at:now(), status:"ok".into() };
        let mut receipt = SummaryReceipt { run_id:"run".into(), input_revision:"missing".into(), input_hash:"hash".into(), prompt_hash_full:"prompt".into(), system_prompt:"system".into(), provider_id:"local".into(), provider_kind:"ollama".into(), base_url:"http://127.0.0.1:11434".into(), temperature:0.3 };
        assert!(db.insert_summary_receipt(&summary,&receipt).is_err());
        assert!(db.list_summaries(&idea.id).unwrap().is_empty());
        receipt.input_revision = idea.updated_at;
        db.insert_summary_receipt(&summary,&receipt).unwrap();
        assert_eq!(db.get_summary_receipt(&summary.id).unwrap().unwrap().input_revision,receipt.input_revision);
    }

    #[test]
    fn trash_restore_and_purge_preserve_boundaries() {
        let db = open_memory().unwrap();
        let idea = db.create_idea(Some("inbox"),"title","unique-needle",&[],"app").unwrap();
        db.trash_idea(&idea.id,&idea.updated_at).unwrap();
        assert!(db.get_idea(&idea.id).unwrap().is_none());
        assert!(db.search("unique",10).unwrap().is_empty());
        assert_eq!(db.list_trash().unwrap().len(),1);
        db.restore_idea(&idea.id).unwrap();
        assert_eq!(db.get_idea(&idea.id).unwrap().unwrap().body,"unique-needle");
        assert!(db.purge_idea(&idea.id).is_err());
        db.trash_idea(&idea.id,&idea.updated_at).unwrap();
        db.purge_idea(&idea.id).unwrap();
        assert!(db.list_trash().unwrap().is_empty());
    }

    #[test]
    fn capture_retries_are_idempotent() {
        let db = open_memory().unwrap();
        let (id,created) = db.create_capture("request","hash","note").unwrap();
        assert!(created);
        assert_eq!(db.create_capture("request","hash","note").unwrap(),(id.clone(),false));
        assert!(db.create_capture("request","different","note").is_err());
        assert_eq!(db.count_ideas().unwrap(),1);
        db.delete_idea(&id).unwrap();
        assert!(db.create_capture("request","hash","note").is_err());
    }

    #[test]
    fn dictation_consumption_is_atomic_and_recovery_idempotent() {
        let db = open_memory().unwrap();
        db.record_dictation("one","main","speech",1.0).unwrap();
        let idea = db.create_idea(Some("inbox"),"note","original",&[],"app").unwrap();
        assert!(db.update_idea_with_dictation(&idea.id,"note","speech",&[],Some("inbox"),false,&idea.updated_at,"capture",&["one".into()]).is_err());
        assert_eq!(db.get_idea(&idea.id).unwrap().unwrap().body,"original");
        db.update_idea_with_dictation(&idea.id,"note","speech",&[],Some("inbox"),false,&idea.updated_at,"main",&["one".into()]).unwrap();
        assert_eq!(db.recover_pending_dictations().unwrap(),0);
        db.record_dictation("two","capture","unclaimed",1.0).unwrap();
        assert_eq!(db.recover_pending_dictations().unwrap(),1);
        assert_eq!(db.recover_pending_dictations().unwrap(),0);
        assert_eq!(db.count_ideas().unwrap(),2);
    }

    #[test]
    fn changing_provider_origin_drops_saved_key() {
        let db = open_memory().unwrap();
        let mut p = Provider { id: "test".into(), kind: "openai_compat".into(), name: "test".into(), base_url: "https://one.example/v1".into(), api_key: Some("secret".into()), secret_slot: None, default_model: "".into(), enabled: true };
        db.upsert_provider(&p).unwrap();
        p.base_url = "https://two.example/v1".into();
        p.api_key = None;
        db.upsert_provider(&p).unwrap();
        assert!(db.get_provider("test").unwrap().unwrap().api_key.is_none());
    }

    #[test]
    fn secret_slot_rotation_removes_legacy_and_queues_retirement() {
        let db = open_memory().unwrap();
        let mut p = Provider { id:"secure".into(),kind:"openai_compat".into(),name:"test".into(),base_url:"https://one.test".into(),api_key:Some("legacy".into()),secret_slot:None,default_model:"".into(),enabled:true };
        db.upsert_provider(&p).unwrap();
        p.api_key=None;
        db.queue_secret_cleanup(&p,"slot1").unwrap();
        p.secret_slot=Some("slot1".into());
        db.upsert_provider(&p).unwrap();
        let stored=db.get_provider(&p.id).unwrap().unwrap();
        assert!(stored.api_key.is_none());
        assert_eq!(stored.secret_slot.as_deref(),Some("slot1"));
        assert!(db.pending_secret_cleanup().unwrap().is_empty());
        p.secret_slot=None;
        db.upsert_provider(&p).unwrap();
        assert_eq!(db.get_provider(&p.id).unwrap().unwrap().secret_slot.as_deref(),Some("slot1"));
        p.base_url="https://two.test".into();
        db.upsert_provider(&p).unwrap();
        assert!(db.get_provider(&p.id).unwrap().unwrap().secret_slot.is_none());
        assert_eq!(db.pending_secret_cleanup().unwrap()[0].0,"slot1");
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
}
