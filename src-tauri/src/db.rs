use rusqlite::{params, Connection, OptionalExtension, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatSession {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub active_branch_id: Option<String>,
    pub active_turn_id: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatMessage {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub sender: String, // "user", "ceo", or specific agent ID
    pub content: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatBranch {
    pub id: String,
    pub chat_id: String,
    pub name: String,
    pub created_from_turn_id: Option<i64>,
    pub head_turn_id: Option<i64>,
    pub is_active: bool,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatTurn {
    pub id: i64,
    pub chat_id: String,
    pub branch_id: String,
    pub parent_turn_id: Option<i64>,
    pub ordinal: i64,
    pub user_prompt: String,
    pub assistant_response: String,
    pub status: String,
    pub checkpoint_before_id: Option<String>,
    pub checkpoint_after_id: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CheckpointRecord {
    pub id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub turn_id: i64,
    pub kind: String,
    pub path: String,
    pub file_count: i64,
    pub byte_count: i64,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChatState {
    pub chat_id: String,
    pub active_branch_id: Option<String>,
    pub active_turn_id: Option<i64>,
    pub branches: Vec<ChatBranch>,
    pub turns: Vec<ChatTurn>,
    pub messages: Vec<ChatMessage>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentActivation {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub agent_id: String,
    pub activated_by: String,
    pub input_task: String,
    pub output_response: String,
    pub status: String, // "running", "done", "blocked", "needs_review"
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DurableMemory {
    pub id: Option<i64>,
    pub agent_id: String,
    pub key: String,
    pub observation: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolCallRecord {
    pub id: Option<i64>,
    pub chat_id: String,
    pub turn_id: Option<i64>,
    pub agent_id: String,
    pub tool_name: String,
    pub input: String,
    pub output: String,
    pub status: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ToolPermissionRule {
    pub id: Option<i64>,
    pub tool_name: String,
    pub input: String,
    pub scope: String,
    pub pattern: String,
    pub decision: String,
    pub created_at: String,
}

pub struct DbManager {
    conn: Mutex<Connection>,
}

impl DbManager {
    pub fn new<P: AsRef<Path>>(project_path: P) -> Result<Self> {
        let db_dir = project_path.as_ref().join(".codemycode");
        if !db_dir.exists() {
            std::fs::create_dir_all(&db_dir).unwrap_or_default();
        }
        let db_path = db_dir.join("project.db");
        let conn = Connection::open(db_path)?;

        let db = DbManager {
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("PRAGMA foreign_keys = ON", [])?;

        // Table for Chat Sessions
        conn.execute(
            "CREATE TABLE IF NOT EXISTS chats (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                active_branch_id TEXT,
                active_turn_id INTEGER,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS branches (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                name TEXT NOT NULL,
                created_from_turn_id INTEGER,
                head_turn_id INTEGER,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(created_from_turn_id) REFERENCES turns(id) ON DELETE SET NULL,
                FOREIGN KEY(head_turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                branch_id TEXT NOT NULL,
                parent_turn_id INTEGER,
                ordinal INTEGER NOT NULL,
                user_prompt TEXT NOT NULL,
                assistant_response TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'running',
                checkpoint_before_id TEXT,
                checkpoint_after_id TEXT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                completed_at DATETIME,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(branch_id) REFERENCES branches(id) ON DELETE CASCADE,
                FOREIGN KEY(parent_turn_id) REFERENCES turns(id) ON DELETE SET NULL
            )",
            [],
        )?;

        // Table for Messages
        conn.execute(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                sender TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            [],
        )?;

        // Table for Agent Activations (tracking logs and counters)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS activations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                activated_by TEXT NOT NULL,
                input_task TEXT NOT NULL,
                output_response TEXT NOT NULL,
                status TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS checkpoints (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                branch_id TEXT NOT NULL,
                turn_id INTEGER NOT NULL,
                kind TEXT NOT NULL,
                path TEXT NOT NULL,
                file_count INTEGER NOT NULL,
                byte_count INTEGER NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(branch_id) REFERENCES branches(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS tool_calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id TEXT NOT NULL,
                turn_id INTEGER,
                agent_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                output TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE,
                FOREIGN KEY(turn_id) REFERENCES turns(id) ON DELETE CASCADE
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS tool_permission_rules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tool_name TEXT NOT NULL,
                input TEXT NOT NULL,
                scope TEXT NOT NULL DEFAULT 'exact',
                pattern TEXT NOT NULL DEFAULT '',
                decision TEXT NOT NULL,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(tool_name, input)
            )",
            [],
        )?;
        let _ = conn.execute(
            "ALTER TABLE tool_permission_rules ADD COLUMN scope TEXT NOT NULL DEFAULT 'exact'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tool_permission_rules ADD COLUMN pattern TEXT NOT NULL DEFAULT ''",
            [],
        );

        // Table for Durable Memory (observations)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS durable_memory (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                agent_id TEXT NOT NULL,
                key TEXT NOT NULL,
                observation TEXT NOT NULL,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )?;

        conn.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS durable_memory_fts
             USING fts5(agent_id, key, observation, content='durable_memory', content_rowid='id')",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_ai AFTER INSERT ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
                VALUES (new.id, new.agent_id, new.key, new.observation);
             END",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_ad AFTER DELETE ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(durable_memory_fts, rowid, agent_id, key, observation)
                VALUES ('delete', old.id, old.agent_id, old.key, old.observation);
             END",
            [],
        )?;
        conn.execute(
            "CREATE TRIGGER IF NOT EXISTS durable_memory_au AFTER UPDATE ON durable_memory BEGIN
                INSERT INTO durable_memory_fts(durable_memory_fts, rowid, agent_id, key, observation)
                VALUES ('delete', old.id, old.agent_id, old.key, old.observation);
                INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
                VALUES (new.id, new.agent_id, new.key, new.observation);
             END",
            [],
        )?;
        conn.execute(
            "INSERT INTO durable_memory_fts(rowid, agent_id, key, observation)
             SELECT id, agent_id, key, observation FROM durable_memory
             WHERE id NOT IN (SELECT rowid FROM durable_memory_fts)",
            [],
        )?;

        Self::add_column_if_missing(&conn, "chats", "active_branch_id", "TEXT")?;
        Self::add_column_if_missing(&conn, "chats", "active_turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "messages", "turn_id", "INTEGER")?;
        Self::add_column_if_missing(&conn, "activations", "turn_id", "INTEGER")?;
        self.ensure_defaults_for_existing_chats(&conn)?;

        Ok(())
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for row in rows {
            if row? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn add_column_if_missing(
        conn: &Connection,
        table: &str,
        column: &str,
        definition: &str,
    ) -> Result<()> {
        if !Self::column_exists(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, definition),
                [],
            )?;
        }
        Ok(())
    }

    fn timestamp_id(prefix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        format!("{}_{}", prefix, nanos)
    }

    fn ensure_defaults_for_existing_chats(&self, conn: &Connection) -> Result<()> {
        let mut stmt = conn.prepare("SELECT id FROM chats")?;
        let chat_ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;

        for chat_id in chat_ids {
            Self::ensure_chat_defaults_conn(conn, &chat_id)?;
        }

        Ok(())
    }

    fn ensure_chat_defaults_conn(conn: &Connection, chat_id: &str) -> Result<String> {
        let branch_id: Option<String> = conn
            .query_row(
                "SELECT active_branch_id FROM chats WHERE id = ?1",
                params![chat_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if let Some(branch_id) = branch_id {
            let exists: Option<String> = conn
                .query_row(
                    "SELECT id FROM branches WHERE id = ?1",
                    params![branch_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Ok(branch_id);
            }
        }

        let main_branch_id = format!("branch_{}_main", chat_id);
        conn.execute(
            "INSERT OR IGNORE INTO branches (id, chat_id, name, is_active)
             VALUES (?1, ?2, 'main', 1)",
            params![main_branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE branches SET is_active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE chat_id = ?2",
            params![main_branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1 WHERE id = ?2",
            params![main_branch_id, chat_id],
        )?;

        Ok(main_branch_id)
    }

    // --- Chat Session Ops ---
    pub fn create_chat(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO chats (id, title) VALUES (?1, ?2)",
            params![id, title],
        )?;
        Self::ensure_chat_defaults_conn(&conn, id)?;
        Ok(())
    }

    pub fn rename_chat(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE chats SET title = ?1 WHERE id = ?2",
            params![title, id],
        )?;
        Ok(())
    }

    pub fn ensure_default_chat(&self) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM chats ORDER BY created_at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(chat_id) = existing {
            Self::ensure_chat_defaults_conn(&conn, &chat_id)?;
            return Ok(chat_id);
        }

        let chat_id = "chat_default".to_string();
        conn.execute(
            "INSERT INTO chats (id, title) VALUES (?1, 'Main session')",
            params![chat_id],
        )?;
        Self::ensure_chat_defaults_conn(&conn, &chat_id)?;
        Ok(chat_id)
    }

    pub fn get_chats(&self) -> Result<Vec<ChatSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, created_at, active_branch_id, active_turn_id
             FROM chats ORDER BY created_at DESC",
        )?;
        let chat_iter = stmt.query_map([], |row| {
            Ok(ChatSession {
                id: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
                active_branch_id: row.get(3)?,
                active_turn_id: row.get(4)?,
            })
        })?;

        let mut chats = Vec::new();
        for chat in chat_iter {
            chats.push(chat?);
        }
        Ok(chats)
    }

    pub fn delete_chat(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM chats WHERE id = ?1", params![id])?;
        Ok(())
    }

    // --- Message Ops ---
    pub fn add_message(&self, chat_id: &str, sender: &str, content: &str) -> Result<i64> {
        self.add_message_for_turn(chat_id, None, sender, content)
    }

    pub fn add_message_for_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        sender: &str,
        content: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, ?3, ?4)",
            params![chat_id, turn_id, sender, content],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_messages(&self, chat_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, sender, content, timestamp FROM messages WHERE chat_id = ?1 ORDER BY id ASC"
        )?;
        let msg_iter = stmt.query_map(params![chat_id], |row| {
            Ok(ChatMessage {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: row.get(2)?,
                sender: row.get(3)?,
                content: row.get(4)?,
                timestamp: row.get(5)?,
            })
        })?;

        let mut msgs = Vec::new();
        for msg in msg_iter {
            msgs.push(msg?);
        }
        Ok(msgs)
    }

    pub fn get_messages_until_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
    ) -> Result<Vec<ChatMessage>> {
        let Some(turn_id) = turn_id else {
            return Ok(Vec::new());
        };

        let turn_ids = self.collect_turn_path_ids(turn_id)?;
        if turn_ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.conn.lock().unwrap();
        Self::messages_for_turn_ids_conn(&conn, chat_id, &turn_ids)
    }

    // --- Branch and Turn Ops ---
    pub fn create_turn(
        &self,
        chat_id: &str,
        user_prompt: &str,
        history_mode: &str,
    ) -> Result<ChatTurn> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut branch_id = Self::ensure_chat_defaults_conn(&tx, chat_id)?;
        let active_turn_id: Option<i64> = tx
            .query_row(
                "SELECT active_turn_id FROM chats WHERE id = ?1",
                params![chat_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if history_mode == "fork" {
            if let Some(parent_id) = active_turn_id {
                branch_id = Self::timestamp_id("branch");
                let branch_name = format!(
                    "Fork from #{}",
                    Self::turn_ordinal_conn(&tx, parent_id)?.unwrap_or(parent_id)
                );
                tx.execute(
                    "UPDATE branches SET is_active = 0 WHERE chat_id = ?1",
                    params![chat_id],
                )?;
                tx.execute(
                    "INSERT INTO branches (id, chat_id, name, created_from_turn_id, head_turn_id, is_active)
                     VALUES (?1, ?2, ?3, ?4, ?4, 1)",
                    params![branch_id, chat_id, branch_name, parent_id],
                )?;
                tx.execute(
                    "UPDATE chats SET active_branch_id = ?1 WHERE id = ?2",
                    params![branch_id, chat_id],
                )?;
            }
        } else {
            Self::prune_future_turns_conn(&tx, chat_id, &branch_id, active_turn_id)?;
        }

        let parent_ordinal = match active_turn_id {
            Some(parent_id) => Self::turn_ordinal_conn(&tx, parent_id)?.unwrap_or(0),
            None => 0,
        };
        let ordinal = parent_ordinal + 1;

        tx.execute(
            "INSERT INTO turns (chat_id, branch_id, parent_turn_id, ordinal, user_prompt, status)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running')",
            params![chat_id, branch_id, active_turn_id, ordinal, user_prompt],
        )?;
        let turn_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, 'user', ?3)",
            params![chat_id, turn_id, user_prompt],
        )?;
        tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        tx.execute(
            "UPDATE branches SET head_turn_id = ?1, is_active = 1 WHERE id = ?2",
            params![turn_id, branch_id],
        )?;

        tx.commit()?;
        drop(conn);
        self.get_turn(turn_id)
    }

    pub fn complete_turn(
        &self,
        turn_id: i64,
        assistant_response: &str,
        checkpoint_after_id: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let (chat_id, branch_id): (String, String) = conn.query_row(
            "SELECT chat_id, branch_id FROM turns WHERE id = ?1",
            params![turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        conn.execute(
            "UPDATE turns
             SET assistant_response = ?1, status = 'done', checkpoint_after_id = COALESCE(?2, checkpoint_after_id), completed_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            params![assistant_response, checkpoint_after_id, turn_id],
        )?;
        conn.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, 'ceo', ?3)",
            params![chat_id, turn_id, assistant_response],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        conn.execute(
            "UPDATE branches SET head_turn_id = ?1 WHERE id = ?2",
            params![turn_id, branch_id],
        )?;
        Ok(())
    }

    pub fn fail_turn(
        &self,
        turn_id: i64,
        error_message: &str,
        checkpoint_after_id: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let (chat_id, branch_id): (String, String) = conn.query_row(
            "SELECT chat_id, branch_id FROM turns WHERE id = ?1",
            params![turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        conn.execute(
            "UPDATE turns
             SET assistant_response = ?1, status = 'failed', checkpoint_after_id = COALESCE(?2, checkpoint_after_id), completed_at = CURRENT_TIMESTAMP
             WHERE id = ?3",
            params![error_message, checkpoint_after_id, turn_id],
        )?;
        conn.execute(
            "INSERT INTO messages (chat_id, turn_id, sender, content) VALUES (?1, ?2, 'system', ?3)",
            params![chat_id, turn_id, error_message],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        Ok(())
    }

    pub fn set_turn_checkpoint_before(&self, turn_id: i64, checkpoint_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE turns SET checkpoint_before_id = ?1 WHERE id = ?2",
            params![checkpoint_id, turn_id],
        )?;
        Ok(())
    }

    pub fn restore_turn_pointer(&self, chat_id: &str, turn_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let branch_id: String = conn.query_row(
            "SELECT branch_id FROM turns WHERE id = ?1 AND chat_id = ?2",
            params![turn_id, chat_id],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE branches SET is_active = CASE WHEN id = ?1 THEN 1 ELSE 0 END WHERE chat_id = ?2",
            params![branch_id, chat_id],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        Ok(())
    }

    pub fn rewind_before_turn(&self, chat_id: &str, turn_id: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (branch_id, parent_turn_id, ordinal): (String, Option<i64>, i64) = tx.query_row(
            "SELECT branch_id, parent_turn_id, ordinal FROM turns WHERE id = ?1 AND chat_id = ?2",
            params![turn_id, chat_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        tx.execute(
            "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2 AND ordinal >= ?3",
            params![chat_id, branch_id, ordinal],
        )?;
        tx.execute(
            "UPDATE branches SET head_turn_id = ?1, is_active = CASE WHEN id = ?2 THEN 1 ELSE 0 END WHERE chat_id = ?3",
            params![parent_turn_id, branch_id, chat_id],
        )?;
        tx.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, parent_turn_id, chat_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn fork_at_turn(&self, chat_id: &str, turn_id: i64) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let ordinal = Self::turn_ordinal_conn(&conn, turn_id)?.unwrap_or(turn_id);
        let branch_id = Self::timestamp_id("branch");
        let branch_name = format!("Fork from #{}", ordinal);
        conn.execute(
            "UPDATE branches SET is_active = 0 WHERE chat_id = ?1",
            params![chat_id],
        )?;
        conn.execute(
            "INSERT INTO branches (id, chat_id, name, created_from_turn_id, head_turn_id, is_active)
             VALUES (?1, ?2, ?3, ?4, ?4, 1)",
            params![branch_id, chat_id, branch_name, turn_id],
        )?;
        conn.execute(
            "UPDATE chats SET active_branch_id = ?1, active_turn_id = ?2 WHERE id = ?3",
            params![branch_id, turn_id, chat_id],
        )?;
        Ok(branch_id)
    }

    pub fn add_checkpoint(&self, record: &CheckpointRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO checkpoints (id, chat_id, branch_id, turn_id, kind, path, file_count, byte_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id,
                record.chat_id,
                record.branch_id,
                record.turn_id,
                record.kind,
                record.path,
                record.file_count,
                record.byte_count,
            ],
        )?;
        Ok(())
    }

    pub fn checkpoint_after_for_turn(&self, turn_id: i64) -> Result<Option<CheckpointRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT c.id, c.chat_id, c.branch_id, c.turn_id, c.kind, c.path, c.file_count, c.byte_count, c.created_at
             FROM checkpoints c
             INNER JOIN turns t ON t.checkpoint_after_id = c.id
             WHERE t.id = ?1",
            params![turn_id],
            |row| {
                Ok(CheckpointRecord {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    turn_id: row.get(3)?,
                    kind: row.get(4)?,
                    path: row.get(5)?,
                    file_count: row.get(6)?,
                    byte_count: row.get(7)?,
                    created_at: row.get(8)?,
                })
            },
        ).optional()
    }

    pub fn checkpoint_before_for_turn(&self, turn_id: i64) -> Result<Option<CheckpointRecord>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT c.id, c.chat_id, c.branch_id, c.turn_id, c.kind, c.path, c.file_count, c.byte_count, c.created_at
             FROM checkpoints c
             INNER JOIN turns t ON t.checkpoint_before_id = c.id
             WHERE t.id = ?1",
            params![turn_id],
            |row| {
                Ok(CheckpointRecord {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    turn_id: row.get(3)?,
                    kind: row.get(4)?,
                    path: row.get(5)?,
                    file_count: row.get(6)?,
                    byte_count: row.get(7)?,
                    created_at: row.get(8)?,
                })
            },
        ).optional()
    }

    pub fn get_chat_state(&self, chat_id: &str) -> Result<ChatState> {
        let conn = self.conn.lock().unwrap();
        let (active_branch_id, active_turn_id): (Option<String>, Option<i64>) = conn.query_row(
            "SELECT active_branch_id, active_turn_id FROM chats WHERE id = ?1",
            params![chat_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        let branches = Self::branches_conn(&conn, chat_id)?;
        let turns = match active_turn_id {
            Some(turn_id) => {
                let turn_ids = Self::collect_turn_path_ids_conn(&conn, turn_id)?;
                Self::turns_for_ids_conn(&conn, &turn_ids)?
            }
            None => Vec::new(),
        };
        let turn_ids: Vec<i64> = turns.iter().map(|turn| turn.id).collect();
        let messages = Self::messages_for_turn_ids_conn(&conn, chat_id, &turn_ids)?;

        Ok(ChatState {
            chat_id: chat_id.to_string(),
            active_branch_id,
            active_turn_id,
            branches,
            turns,
            messages,
        })
    }

    fn get_turn(&self, turn_id: i64) -> Result<ChatTurn> {
        let conn = self.conn.lock().unwrap();
        Self::turn_conn(&conn, turn_id)
    }

    fn turn_conn(conn: &Connection, turn_id: i64) -> Result<ChatTurn> {
        conn.query_row(
            "SELECT id, chat_id, branch_id, parent_turn_id, ordinal, user_prompt, assistant_response,
                    status, checkpoint_before_id, checkpoint_after_id, created_at, completed_at
             FROM turns WHERE id = ?1",
            params![turn_id],
            |row| {
                Ok(ChatTurn {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    branch_id: row.get(2)?,
                    parent_turn_id: row.get(3)?,
                    ordinal: row.get(4)?,
                    user_prompt: row.get(5)?,
                    assistant_response: row.get(6)?,
                    status: row.get(7)?,
                    checkpoint_before_id: row.get(8)?,
                    checkpoint_after_id: row.get(9)?,
                    created_at: row.get(10)?,
                    completed_at: row.get(11)?,
                })
            },
        )
    }

    fn turn_ordinal_conn(conn: &Connection, turn_id: i64) -> Result<Option<i64>> {
        conn.query_row(
            "SELECT ordinal FROM turns WHERE id = ?1",
            params![turn_id],
            |row| row.get(0),
        )
        .optional()
    }

    fn prune_future_turns_conn(
        conn: &Connection,
        chat_id: &str,
        branch_id: &str,
        active_turn_id: Option<i64>,
    ) -> Result<()> {
        match active_turn_id {
            Some(turn_id) => {
                let ordinal = Self::turn_ordinal_conn(conn, turn_id)?.unwrap_or(0);
                conn.execute(
                    "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2 AND ordinal > ?3",
                    params![chat_id, branch_id, ordinal],
                )?;
            }
            None => {
                conn.execute(
                    "DELETE FROM turns WHERE chat_id = ?1 AND branch_id = ?2",
                    params![chat_id, branch_id],
                )?;
            }
        }
        Ok(())
    }

    fn branches_conn(conn: &Connection, chat_id: &str) -> Result<Vec<ChatBranch>> {
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, name, created_from_turn_id, head_turn_id, is_active, created_at
             FROM branches WHERE chat_id = ?1 ORDER BY created_at ASC",
        )?;
        let iter = stmt.query_map(params![chat_id], |row| {
            let is_active: i64 = row.get(5)?;
            Ok(ChatBranch {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                name: row.get(2)?,
                created_from_turn_id: row.get(3)?,
                head_turn_id: row.get(4)?,
                is_active: is_active == 1,
                created_at: row.get(6)?,
            })
        })?;

        let mut branches = Vec::new();
        for item in iter {
            branches.push(item?);
        }
        Ok(branches)
    }

    fn collect_turn_path_ids(&self, turn_id: i64) -> Result<Vec<i64>> {
        let conn = self.conn.lock().unwrap();
        Self::collect_turn_path_ids_conn(&conn, turn_id)
    }

    fn collect_turn_path_ids_conn(conn: &Connection, turn_id: i64) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        let mut current = Some(turn_id);
        while let Some(id) = current {
            ids.push(id);
            current = conn
                .query_row(
                    "SELECT parent_turn_id FROM turns WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
        }
        ids.reverse();
        Ok(ids)
    }

    fn turns_for_ids_conn(conn: &Connection, turn_ids: &[i64]) -> Result<Vec<ChatTurn>> {
        let mut turns = Vec::new();
        for turn_id in turn_ids {
            turns.push(Self::turn_conn(conn, *turn_id)?);
        }
        Ok(turns)
    }

    fn messages_for_turn_ids_conn(
        conn: &Connection,
        chat_id: &str,
        turn_ids: &[i64],
    ) -> Result<Vec<ChatMessage>> {
        if turn_ids.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, turn_id, sender, content, timestamp
                 FROM messages WHERE chat_id = ?1 AND turn_id IS NULL ORDER BY id ASC",
            )?;
            let iter = stmt.query_map(params![chat_id], |row| {
                Ok(ChatMessage {
                    id: Some(row.get(0)?),
                    chat_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    sender: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: row.get(5)?,
                })
            })?;
            let mut messages = Vec::new();
            for item in iter {
                messages.push(item?);
            }
            return Ok(messages);
        }

        let mut messages = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, sender, content, timestamp
             FROM messages WHERE chat_id = ?1 AND turn_id = ?2 ORDER BY id ASC",
        )?;
        for turn_id in turn_ids {
            let iter = stmt.query_map(params![chat_id, turn_id], |row| {
                Ok(ChatMessage {
                    id: Some(row.get(0)?),
                    chat_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    sender: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: row.get(5)?,
                })
            })?;
            for item in iter {
                messages.push(item?);
            }
        }
        Ok(messages)
    }

    // --- Agent Activation Ops ---
    pub fn add_activation(
        &self,
        chat_id: &str,
        agent_id: &str,
        activated_by: &str,
        input_task: &str,
        status: &str,
    ) -> Result<i64> {
        self.add_activation_for_turn(chat_id, None, agent_id, activated_by, input_task, status)
    }

    pub fn add_activation_for_turn(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        agent_id: &str,
        activated_by: &str,
        input_task: &str,
        status: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO activations (chat_id, turn_id, agent_id, activated_by, input_task, output_response, status)
             VALUES (?1, ?2, ?3, ?4, ?5, '', ?6)",
            params![chat_id, turn_id, agent_id, activated_by, input_task, status],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_activation_response(&self, id: i64, response: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE activations SET output_response = ?1, status = ?2 WHERE id = ?3",
            params![response, status, id],
        )?;
        Ok(())
    }

    pub fn block_running_activations_for_turn(&self, turn_id: i64, reason: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE activations
             SET output_response = CASE
                 WHEN output_response IS NULL OR output_response = '' THEN ?1
                 ELSE output_response
             END,
             status = 'blocked'
             WHERE turn_id = ?2 AND status = 'running'",
            params![reason, turn_id],
        )?;
        Ok(())
    }

    pub fn get_activations(&self, chat_id: &str) -> Result<Vec<AgentActivation>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, agent_id, activated_by, input_task, output_response, status, timestamp 
             FROM activations WHERE chat_id = ?1 ORDER BY id ASC"
        )?;
        let act_iter = stmt.query_map(params![chat_id], |row| {
            Ok(AgentActivation {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: None,
                agent_id: row.get(2)?,
                activated_by: row.get(3)?,
                input_task: row.get(4)?,
                output_response: row.get(5)?,
                status: row.get(6)?,
                timestamp: row.get(7)?,
            })
        })?;

        let mut acts = Vec::new();
        for act in act_iter {
            acts.push(act?);
        }
        Ok(acts)
    }

    pub fn turn_has_write_tool_call(&self, turn_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM tool_calls
             WHERE turn_id = ?1
               AND status = 'done'
               AND tool_name IN ('create_dir', 'create_file', 'write_file', 'append_file', 'edit_file')",
            params![turn_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn turn_agent_has_context_tool_call(&self, turn_id: i64, agent_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM tool_calls
             WHERE turn_id = ?1
               AND agent_id = ?2
               AND status = 'done'
               AND tool_name IN ('read_file', 'list_files', 'grep', 'glob')",
            params![turn_id, agent_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    // --- Tool Call Ops ---
    pub fn add_tool_call(
        &self,
        chat_id: &str,
        turn_id: Option<i64>,
        agent_id: &str,
        tool_name: &str,
        input: &str,
        status: &str,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tool_calls (chat_id, turn_id, agent_id, tool_name, input, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat_id, turn_id, agent_id, tool_name, input, status],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_tool_call_output(&self, id: i64, output: &str, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tool_calls SET output = ?1, status = ?2 WHERE id = ?3",
            params![output, status, id],
        )?;
        Ok(())
    }

    pub fn get_tool_calls(&self, chat_id: &str) -> Result<Vec<ToolCallRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, turn_id, agent_id, tool_name, input, output, status, timestamp
             FROM tool_calls WHERE chat_id = ?1 ORDER BY id ASC",
        )?;
        let iter = stmt.query_map(params![chat_id], |row| {
            Ok(ToolCallRecord {
                id: Some(row.get(0)?),
                chat_id: row.get(1)?,
                turn_id: row.get(2)?,
                agent_id: row.get(3)?,
                tool_name: row.get(4)?,
                input: row.get(5)?,
                output: row.get(6)?,
                status: row.get(7)?,
                timestamp: row.get(8)?,
            })
        })?;

        let mut calls = Vec::new();
        for item in iter {
            calls.push(item?);
        }
        Ok(calls)
    }

    pub fn add_tool_permission_rule(
        &self,
        tool_name: &str,
        input: &str,
        scope: &str,
        pattern: &str,
        decision: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tool_permission_rules (tool_name, input, scope, pattern, decision)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(tool_name, input) DO UPDATE SET
                scope = excluded.scope,
                pattern = excluded.pattern,
                decision = excluded.decision",
            params![tool_name, input, scope, pattern, decision],
        )?;
        Ok(())
    }

    pub fn exact_tool_permission_decision(
        &self,
        tool_name: &str,
        input: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT decision FROM tool_permission_rules
             WHERE tool_name = ?1 AND input = ?2 AND scope = 'exact'",
            params![tool_name, input],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn scoped_tool_permission_rules(&self, tool_name: &str) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool_name, input, scope, pattern, decision, created_at
             FROM tool_permission_rules
             WHERE tool_name = ?1 AND scope != 'exact'
             ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map(params![tool_name], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                tool_name: row.get(1)?,
                input: row.get(2)?,
                scope: row.get(3)?,
                pattern: row.get(4)?,
                decision: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;

        let mut rules = Vec::new();
        for item in iter {
            rules.push(item?);
        }
        Ok(rules)
    }

    pub fn get_tool_permission_rules(&self) -> Result<Vec<ToolPermissionRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, tool_name, input, scope, pattern, decision, created_at
             FROM tool_permission_rules ORDER BY created_at DESC, id DESC",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok(ToolPermissionRule {
                id: Some(row.get(0)?),
                tool_name: row.get(1)?,
                input: row.get(2)?,
                scope: row.get(3)?,
                pattern: row.get(4)?,
                decision: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;

        let mut rules = Vec::new();
        for item in iter {
            rules.push(item?);
        }
        Ok(rules)
    }

    pub fn delete_tool_permission_rule(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM tool_permission_rules WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    // --- Durable Memory Ops ---
    pub fn add_durable_memory(&self, agent_id: &str, key: &str, observation: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO durable_memory (agent_id, key, observation) VALUES (?1, ?2, ?3)",
            params![agent_id, key, observation],
        )?;
        Ok(())
    }

    pub fn get_durable_memories(&self) -> Result<Vec<DurableMemory>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, agent_id, key, observation, timestamp
             FROM durable_memory ORDER BY timestamp DESC, id DESC",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok(DurableMemory {
                id: Some(row.get(0)?),
                agent_id: row.get(1)?,
                key: row.get(2)?,
                observation: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })?;

        let mut memories = Vec::new();
        for item in iter {
            memories.push(item?);
        }
        Ok(memories)
    }

    pub fn update_durable_memory(
        &self,
        id: i64,
        agent_id: &str,
        key: &str,
        observation: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE durable_memory SET agent_id = ?1, key = ?2, observation = ?3 WHERE id = ?4",
            params![agent_id, key, observation, id],
        )?;
        Ok(())
    }

    pub fn delete_durable_memory(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM durable_memory WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn search_durable_memory(&self, query: &str) -> Result<Vec<DurableMemory>> {
        let conn = self.conn.lock().unwrap();
        if let Some(fts_query) = Self::memory_fts_query(query) {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.agent_id, m.key, m.observation, m.timestamp
                 FROM durable_memory_fts f
                 INNER JOIN durable_memory m ON m.id = f.rowid
                 WHERE durable_memory_fts MATCH ?1
                 ORDER BY bm25(durable_memory_fts), m.timestamp DESC
                 LIMIT 5",
            )?;
            let mem_iter = stmt.query_map(params![fts_query], |row| {
                Ok(DurableMemory {
                    id: Some(row.get(0)?),
                    agent_id: row.get(1)?,
                    key: row.get(2)?,
                    observation: row.get(3)?,
                    timestamp: row.get(4)?,
                })
            });

            if let Ok(iter) = mem_iter {
                let mut memory = Vec::new();
                for mem in iter {
                    memory.push(mem?);
                }
                if !memory.is_empty() {
                    return Ok(memory);
                }
            }
        }

        let pattern = format!("%{}%", query.trim());
        let mut stmt = conn.prepare(
            "SELECT id, agent_id, key, observation, timestamp 
             FROM durable_memory 
             WHERE key LIKE ?1 OR observation LIKE ?1 
             ORDER BY timestamp DESC LIMIT 5",
        )?;
        let mem_iter = stmt.query_map(params![pattern], |row| {
            Ok(DurableMemory {
                id: Some(row.get(0)?),
                agent_id: row.get(1)?,
                key: row.get(2)?,
                observation: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })?;

        let mut memory = Vec::new();
        for mem in mem_iter {
            memory.push(mem?);
        }
        Ok(memory)
    }

    fn memory_fts_query(query: &str) -> Option<String> {
        let tokens = query
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .map(str::trim)
            .filter(|token| token.len() >= 3)
            .take(8)
            .map(|token| format!("{}*", token))
            .collect::<Vec<_>>();

        if tokens.is_empty() {
            None
        } else {
            Some(tokens.join(" OR "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DbManager;
    use std::fs;

    fn temp_project_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "codemycode-db-{}-{}",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn deleting_chat_removes_messages_and_activations() {
        let root = temp_project_path("cascade");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.create_chat("chat-a", "Audit").unwrap();
        db.add_message("chat-a", "user", "hello").unwrap();
        db.add_activation("chat-a", "ceo", "user", "task", "running")
            .unwrap();

        db.delete_chat("chat-a").unwrap();

        assert!(db.get_messages("chat-a").unwrap().is_empty());
        assert!(db.get_activations("chat-a").unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn durable_memory_search_uses_token_relevance() {
        let root = temp_project_path("memory-fts");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.add_durable_memory(
            "cto",
            "architecture",
            "Project uses Tauri commands for backend IPC and SQLite for local state.",
        )
        .unwrap();

        let results = db
            .search_durable_memory("How does backend IPC work?")
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].agent_id, "cto");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permission_rules_support_exact_and_scoped_entries() {
        let root = temp_project_path("permission-rules");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();

        db.add_tool_permission_rule(
            "write_file",
            r#"{"path":"src/app.rs","content":"one"}"#,
            "exact",
            "",
            "allow",
        )
        .unwrap();
        db.add_tool_permission_rule(
            "write_file",
            "scope:path_prefix:src",
            "path_prefix",
            "src",
            "deny",
        )
        .unwrap();

        assert_eq!(
            db.exact_tool_permission_decision(
                "write_file",
                r#"{"path":"src/app.rs","content":"one"}"#
            )
            .unwrap(),
            Some("allow".to_string())
        );
        let scoped = db.scoped_tool_permission_rules("write_file").unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].scope, "path_prefix");
        assert_eq!(scoped[0].pattern, "src");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_mode_prunes_future_turns_on_active_branch() {
        let root = temp_project_path("replace");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Build").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();
        let turn_3 = db.create_turn("chat-a", "three", "replace").unwrap();
        db.complete_turn(turn_3.id, "done three", None).unwrap();

        db.restore_turn_pointer("chat-a", turn_1.id).unwrap();
        let replacement = db.create_turn("chat-a", "new two", "replace").unwrap();
        db.complete_turn(replacement.id, "done new two", None)
            .unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        assert_eq!(prompts, vec!["one".to_string(), "new two".to_string()]);
        assert_eq!(state.active_turn_id, Some(replacement.id));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rewind_before_turn_removes_selected_and_later_turns() {
        let root = temp_project_path("rewind-before-turn");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Retry").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();
        let turn_3 = db.create_turn("chat-a", "three", "replace").unwrap();
        db.complete_turn(turn_3.id, "done three", None).unwrap();

        db.rewind_before_turn("chat-a", turn_2.id).unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        let message_texts: Vec<String> = state
            .messages
            .iter()
            .map(|message| message.content.clone())
            .collect();

        assert_eq!(prompts, vec!["one".to_string()]);
        assert_eq!(
            message_texts,
            vec!["one".to_string(), "done one".to_string()]
        );
        assert_eq!(state.active_turn_id, Some(turn_1.id));
        assert!(!state.turns.iter().any(|turn| turn.id == turn_3.id));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn block_running_activations_marks_incomplete_turn_agents() {
        let root = temp_project_path("block-running-activations");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Chat").unwrap();
        let turn = db.create_turn("chat-a", "task", "replace").unwrap();
        db.add_activation_for_turn("chat-a", Some(turn.id), "cto", "ceo", "task", "running")
            .unwrap();

        db.block_running_activations_for_turn(turn.id, "stream failed")
            .unwrap();

        let activations = db.get_activations("chat-a").unwrap();
        assert_eq!(activations[0].status, "blocked");
        assert_eq!(activations[0].output_response, "stream failed");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fork_mode_preserves_original_branch() {
        let root = temp_project_path("fork");
        fs::create_dir_all(&root).unwrap();
        let db = DbManager::new(&root).unwrap();
        db.create_chat("chat-a", "Explore").unwrap();

        let turn_1 = db.create_turn("chat-a", "one", "replace").unwrap();
        db.complete_turn(turn_1.id, "done one", None).unwrap();
        let turn_2 = db.create_turn("chat-a", "two", "replace").unwrap();
        db.complete_turn(turn_2.id, "done two", None).unwrap();

        db.restore_turn_pointer("chat-a", turn_1.id).unwrap();
        let forked_turn = db.create_turn("chat-a", "alternate two", "fork").unwrap();
        db.complete_turn(forked_turn.id, "done alternate", None)
            .unwrap();

        let state = db.get_chat_state("chat-a").unwrap();
        let prompts: Vec<String> = state
            .turns
            .iter()
            .map(|turn| turn.user_prompt.clone())
            .collect();
        assert_eq!(
            prompts,
            vec!["one".to_string(), "alternate two".to_string()]
        );
        assert_eq!(state.branches.len(), 2);

        fs::remove_dir_all(root).unwrap();
    }
}
