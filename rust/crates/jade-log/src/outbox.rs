//! The outbox: the pages that wait for Notion, in `<workspace>/.jade/log.db`.
//!
//! This is sync state, not a log to read. A page leaves the table when
//! Notion has it. Three more things live here because they must survive a
//! restart: the open incident and the day counters (the `meta` table), and
//! how far each Claude Code session file was read (the `offsets` table).
//!
//! A page with a `key` is one that changes after its first push (the day
//! page). Its row stays, with the Notion page id, and [`Outbox::upsert`]
//! marks it pending again.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::Page;

/// `meta` keys.
pub const META_INCIDENT: &str = "incident";
pub const META_DAY: &str = "day";
pub const META_DATABASE_ID: &str = "notion_database_id";
pub const META_DATABASE_URL: &str = "notion_database_url";

/// One page to push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub id: i64,
    pub page: Page,
    /// Set when the page is already in Notion and needs an update.
    pub notion_page_id: Option<String>,
}

pub struct Outbox {
    conn: Connection,
}

impl Outbox {
    /// Open (creating if needed) the workspace's outbox at `.jade/log.db`.
    pub fn open(workspace_root: &Path) -> rusqlite::Result<Self> {
        let dir = workspace_root.join(".jade");
        let _ = std::fs::create_dir_all(&dir);
        Self::init(Connection::open(dir.join("log.db"))?)
    }

    /// In-memory outbox for tests.
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS pages (
                 id             INTEGER PRIMARY KEY AUTOINCREMENT,
                 key            TEXT UNIQUE,
                 payload        TEXT NOT NULL,
                 notion_page_id TEXT,
                 pending        INTEGER NOT NULL DEFAULT 1
             );
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS offsets (
                 file   TEXT PRIMARY KEY,
                 offset INTEGER NOT NULL
             );",
        )?;
        Ok(Outbox { conn })
    }

    /// Queue a page that is pushed once.
    pub fn enqueue(&self, page: &Page) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO pages (payload) VALUES (?1)",
            params![to_json(page)],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Queue a page that replaces the earlier page with the same key.
    pub fn upsert(&self, key: &str, page: &Page) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO pages (key, payload) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET payload = excluded.payload, pending = 1",
            params![key, to_json(page)],
        )?;
        Ok(())
    }

    /// The pages to push, oldest first.
    pub fn pending(&self) -> rusqlite::Result<Vec<Pending>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, payload, notion_page_id FROM pages WHERE pending = 1 ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, payload, notion_page_id) = row?;
            // A payload from an older format is dropped below, not retried
            // forever.
            match serde_json::from_str(&payload) {
                Ok(page) => out.push(Pending { id, page, notion_page_id }),
                Err(_) => {
                    self.conn.execute("DELETE FROM pages WHERE id = ?1", params![id])?;
                }
            }
        }
        Ok(out)
    }

    pub fn pending_count(&self) -> usize {
        self.conn
            .query_row("SELECT COUNT(*) FROM pages WHERE pending = 1", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    /// Notion has the page. A keyed row stays for its next update; any
    /// other row is done.
    pub fn mark_synced(&self, id: i64, notion_page_id: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE pages SET pending = 0, notion_page_id = ?2 WHERE id = ?1 AND key IS NOT NULL",
            params![id, notion_page_id],
        )?;
        self.conn
            .execute("DELETE FROM pages WHERE id = ?1 AND key IS NULL", params![id])?;
        Ok(())
    }

    /// The database is gone or replaced: every kept row is a new page for
    /// the next one.
    pub fn forget_notion_pages(&self) {
        let _ = self
            .conn
            .execute("UPDATE pages SET notion_page_id = NULL, pending = 1", []);
    }

    pub fn meta(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_meta(&self, key: &str, value: &str) {
        let _ = self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        );
    }

    pub fn clear_meta(&self, key: &str) {
        let _ = self.conn.execute("DELETE FROM meta WHERE key = ?1", params![key]);
    }

    /// A `meta` value that is JSON. `None` when absent or unreadable.
    pub fn meta_json<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        serde_json::from_str(&self.meta(key)?).ok()
    }

    pub fn set_meta_json<T: Serialize>(&self, key: &str, value: &T) {
        self.set_meta(key, &to_json(value));
    }

    /// Every stored session file offset.
    pub fn offsets(&self) -> Vec<(String, u64)> {
        let Ok(mut stmt) = self.conn.prepare("SELECT file, offset FROM offsets") else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn set_offset(&self, file: &str, offset: u64) {
        let _ = self.conn.execute(
            "INSERT INTO offsets (file, offset) VALUES (?1, ?2)
             ON CONFLICT(file) DO UPDATE SET offset = excluded.offset",
            params![file, offset as i64],
        );
    }
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{day_page, DayStats};

    fn day(builds: u32) -> DayStats {
        DayStats {
            date: "2026-11-16".into(),
            builds,
            ..DayStats::default()
        }
    }

    #[test]
    fn a_plain_page_leaves_when_synced() {
        let ob = Outbox::open_in_memory().unwrap();
        let id = ob.enqueue(&day_page(&day(1))).unwrap();
        assert_eq!(ob.pending_count(), 1);
        assert_eq!(ob.pending().unwrap()[0].id, id);
        ob.mark_synced(id, "n1").unwrap();
        assert_eq!(ob.pending_count(), 0);
        assert!(ob.pending().unwrap().is_empty());
    }

    #[test]
    fn a_keyed_page_keeps_its_notion_id_across_updates() {
        let ob = Outbox::open_in_memory().unwrap();
        ob.upsert("day:2026-11-16", &day_page(&day(1))).unwrap();
        let first = ob.pending().unwrap().remove(0);
        assert_eq!(first.notion_page_id, None);
        ob.mark_synced(first.id, "n1").unwrap();
        assert_eq!(ob.pending_count(), 0);

        ob.upsert("day:2026-11-16", &day_page(&day(2))).unwrap();
        let again = ob.pending().unwrap().remove(0);
        assert_eq!(again.id, first.id);
        assert_eq!(again.notion_page_id.as_deref(), Some("n1"));
        assert_eq!(again.page.counts, Some([2, 0, 0]));

        // A new database: the kept row goes out again as a new page.
        ob.mark_synced(again.id, "n1").unwrap();
        ob.forget_notion_pages();
        let fresh = ob.pending().unwrap().remove(0);
        assert_eq!(fresh.notion_page_id, None);
    }

    #[test]
    fn meta_and_offsets_round_trip() {
        let ob = Outbox::open_in_memory().unwrap();
        assert_eq!(ob.meta(META_DAY), None);
        ob.set_meta_json(META_DAY, &day(3));
        assert_eq!(ob.meta_json::<DayStats>(META_DAY).map(|d| d.builds), Some(3));
        ob.clear_meta(META_DAY);
        assert_eq!(ob.meta(META_DAY), None);

        ob.set_offset("a.jsonl", 10);
        ob.set_offset("a.jsonl", 25);
        assert_eq!(ob.offsets(), vec![("a.jsonl".to_string(), 25)]);
    }
}
