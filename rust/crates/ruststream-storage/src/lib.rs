pub mod settings;
pub use settings::{
    AccentColor, AppLayout, BaseTheme, PlayerResize, Profile, Settings, SubtitleStyle,
    CURRENT_SETTINGS_VERSION, SETTINGS_STORAGE_KEY,
};

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use ruststream_core::error::RustStreamError;
use ruststream_core::models::TvType;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WatchStatus {
    Watching,
    Completed,
    OnHold,
    Dropped,
    PlanToWatch,
}

impl WatchStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Watching => "Watching",
            Self::Completed => "Completed",
            Self::OnHold => "OnHold",
            Self::Dropped => "Dropped",
            Self::PlanToWatch => "PlanToWatch",
        }
    }

    fn from_str(s: &str) -> Result<Self, RustStreamError> {
        match s {
            "Watching" => Ok(Self::Watching),
            "Completed" => Ok(Self::Completed),
            "OnHold" => Ok(Self::OnHold),
            "Dropped" => Ok(Self::Dropped),
            "PlanToWatch" => Ok(Self::PlanToWatch),
            other => Err(RustStreamError::Parse(format!("unknown WatchStatus `{other}`"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bookmark {
    pub url: String,
    pub api_name: String,
    pub name: String,
    #[serde(rename = "type")]
    pub tv_type: TvType,
    pub poster_url: Option<String>,
    pub watch_status: WatchStatus,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumePosition {
    pub media_url: String,
    pub episode_data: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub updated_at: i64,
}

/// The per-profile lists that need no columns of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Favorite,
    Subscription,
    /// Name and poster of a watched title; history itself only knows its URL.
    Title,
    Search,
}

impl ItemKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Favorite => "favorite",
            Self::Subscription => "subscription",
            Self::Title => "title",
            Self::Search => "search",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub key: String,
    pub json: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupItem {
    kind: String,
    #[serde(flatten)]
    item: Item,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ProfileData {
    bookmarks: Vec<Bookmark>,
    history: Vec<ResumePosition>,
    items: Vec<BackupItem>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct BackupPayload {
    /// The default profile, at the top level as in backups made before profiles had data.
    #[serde(flatten)]
    default_profile: ProfileData,
    profiles: HashMap<String, ProfileData>,
    settings: HashMap<String, String>,
}

pub const SCHEMA_VERSION: u32 = 3;
pub const DEFAULT_PROFILE: &str = "Default";

/// SQLite-backed persistence for bookmarks, watch history, settings, credentials, and backups.
pub struct Storage {
    conn: Mutex<Connection>,
    /// Bookmarks, history and items belong to this profile.
    profile: Mutex<String>,
}

impl Storage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RustStreamError> {
        let conn = Connection::open(path).map_err(db_err)?;
        Self::from_conn(conn)
    }

    pub fn open_in_memory() -> Result<Self, RustStreamError> {
        let conn = Connection::open_in_memory().map_err(db_err)?;
        Self::from_conn(conn)
    }

    pub fn schema_version(&self) -> Result<u32, RustStreamError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| RustStreamError::ErrorLoading("storage mutex poisoned".into()))?;
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(db_err)
    }

    fn from_conn(conn: Connection) -> Result<Self, RustStreamError> {
        let current: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(db_err)?;
        if current > SCHEMA_VERSION {
            return Err(RustStreamError::ErrorLoading(format!(
                "database schema version {current} is newer than supported {SCHEMA_VERSION}"
            )));
        }
        if current < 1 {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS bookmarks (
                    url TEXT PRIMARY KEY,
                    api_name TEXT NOT NULL,
                    name TEXT NOT NULL,
                    tv_type TEXT NOT NULL,
                    poster_url TEXT,
                    watch_status TEXT NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS history (
                    media_url TEXT PRIMARY KEY,
                    episode_data TEXT NOT NULL,
                    position_ms INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS settings (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS credentials (
                    provider TEXT PRIMARY KEY,
                    payload TEXT NOT NULL
                );
                PRAGMA user_version = 1;",
            )
            .map_err(db_err)?;
        }
        if current < 2 {
            // One position per episode instead of one per show.
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                CREATE TABLE history_v2 (
                    media_url TEXT NOT NULL,
                    episode_data TEXT NOT NULL,
                    position_ms INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (media_url, episode_data)
                );
                INSERT INTO history_v2
                    SELECT media_url, episode_data, position_ms, duration_ms, updated_at FROM history;
                DROP TABLE history;
                ALTER TABLE history_v2 RENAME TO history;
                PRAGMA user_version = 2;
                COMMIT;",
            )
            .map_err(db_err)?;
        }
        if current < 3 {
            // Profiles used to share one library: it becomes the default profile's.
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                CREATE TABLE bookmarks_v3 (
                    profile TEXT NOT NULL DEFAULT 'Default',
                    url TEXT NOT NULL,
                    api_name TEXT NOT NULL,
                    name TEXT NOT NULL,
                    tv_type TEXT NOT NULL,
                    poster_url TEXT,
                    watch_status TEXT NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (profile, url)
                );
                CREATE TABLE IF NOT EXISTS bookmarks (
                    url TEXT PRIMARY KEY, api_name TEXT NOT NULL, name TEXT NOT NULL, tv_type TEXT NOT NULL,
                    poster_url TEXT, watch_status TEXT NOT NULL, updated_at INTEGER NOT NULL
                );
                INSERT INTO bookmarks_v3 (url, api_name, name, tv_type, poster_url, watch_status, updated_at)
                    SELECT url, api_name, name, tv_type, poster_url, watch_status, updated_at FROM bookmarks;
                DROP TABLE bookmarks;
                ALTER TABLE bookmarks_v3 RENAME TO bookmarks;
                CREATE TABLE history_v3 (
                    profile TEXT NOT NULL DEFAULT 'Default',
                    media_url TEXT NOT NULL,
                    episode_data TEXT NOT NULL,
                    position_ms INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (profile, media_url, episode_data)
                );
                INSERT INTO history_v3 (media_url, episode_data, position_ms, duration_ms, updated_at)
                    SELECT media_url, episode_data, position_ms, duration_ms, updated_at FROM history;
                DROP TABLE history;
                ALTER TABLE history_v3 RENAME TO history;
                CREATE TABLE items (
                    profile TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    key TEXT NOT NULL,
                    json TEXT NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (profile, kind, key)
                );
                PRAGMA user_version = 3;
                COMMIT;",
            )
            .map_err(db_err)?;
        }
        let store = Self {
            conn: Mutex::new(conn),
            profile: Mutex::new(DEFAULT_PROFILE.into()),
        };
        store.set_profile(&store.load_settings().active_profile);
        Ok(store)
    }

    pub fn profile(&self) -> String {
        self.profile.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_profile(&self, name: &str) {
        *self.profile.lock().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    }

    /// Move everything a profile holds to a new name.
    pub fn rename_profile(&self, from: &str, to: &str) -> Result<(), RustStreamError> {
        self.each_profile_table(|t| format!("UPDATE {t} SET profile = ?2 WHERE profile = ?1"), params![from, to])
    }

    pub fn delete_profile(&self, name: &str) -> Result<(), RustStreamError> {
        self.each_profile_table(|t| format!("DELETE FROM {t} WHERE profile = ?1"), params![name])
    }

    fn each_profile_table(
        &self,
        sql: impl Fn(&str) -> String,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<(), RustStreamError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        for table in ["bookmarks", "history", "items"] {
            tx.execute(&sql(table), params).map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    pub fn put_item(&self, kind: ItemKind, item: &Item) -> Result<(), RustStreamError> {
        write_item(&*self.lock()?, &self.profile(), kind.as_str(), item)
    }

    pub fn remove_item(&self, kind: ItemKind, key: &str) -> Result<(), RustStreamError> {
        self.lock()?
            .execute(
                "DELETE FROM items WHERE profile = ?1 AND kind = ?2 AND key = ?3",
                params![self.profile(), kind.as_str(), key],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn clear_items(&self, kind: ItemKind) -> Result<(), RustStreamError> {
        self.lock()?
            .execute("DELETE FROM items WHERE profile = ?1 AND kind = ?2", params![self.profile(), kind.as_str()])
            .map_err(db_err)?;
        Ok(())
    }

    /// Newest first.
    pub fn list_items(&self, kind: ItemKind) -> Result<Vec<Item>, RustStreamError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT key, json, updated_at FROM items WHERE profile = ?1 AND kind = ?2 ORDER BY updated_at DESC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![self.profile(), kind.as_str()], |r| {
                Ok(Item { key: r.get(0)?, json: r.get(1)?, updated_at: r.get(2)? })
            })
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    /// Forget where one episode was left, or the whole title.
    pub fn remove_resume(&self, media_url: &str, episode_data: Option<&str>) -> Result<(), RustStreamError> {
        self.lock()?
            .execute(
                "DELETE FROM history WHERE profile = ?1 AND media_url = ?2 AND (?3 IS NULL OR episode_data = ?3)",
                params![self.profile(), media_url, episode_data],
            )
            .map_err(db_err)?;
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, RustStreamError> {
        self.conn
            .lock()
            .map_err(|_| RustStreamError::ErrorLoading("storage mutex poisoned".into()))
    }

    pub fn upsert_bookmark(&self, b: &Bookmark) -> Result<(), RustStreamError> {
        write_bookmark(&*self.lock()?, &self.profile(), b)
    }

    pub fn remove_bookmark(&self, url: &str) -> Result<(), RustStreamError> {
        self.lock()?
            .execute("DELETE FROM bookmarks WHERE profile = ?1 AND url = ?2", params![self.profile(), url])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn list_bookmarks(&self, status: Option<WatchStatus>) -> Result<Vec<Bookmark>, RustStreamError> {
        self.bookmarks_of(&self.profile(), status)
    }

    fn bookmarks_of(&self, profile: &str, status: Option<WatchStatus>) -> Result<Vec<Bookmark>, RustStreamError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT url, api_name, name, tv_type, poster_url, watch_status, updated_at
                 FROM bookmarks WHERE profile = ?1 AND (?2 IS NULL OR watch_status = ?2) ORDER BY updated_at DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![profile, status.map(WatchStatus::as_str)], row_to_bookmark)
            .map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    pub fn set_resume(
        &self,
        media_url: &str,
        episode_data: &str,
        position_ms: u64,
        duration_ms: u64,
        updated_at: i64,
    ) -> Result<(), RustStreamError> {
        let pos = ResumePosition {
            media_url: media_url.into(),
            episode_data: episode_data.into(),
            position_ms,
            duration_ms,
            updated_at,
        };
        write_resume(&*self.lock()?, &self.profile(), &pos)
    }

    pub fn get_resume(
        &self,
        media_url: &str,
        episode_data: &str,
    ) -> Result<Option<ResumePosition>, RustStreamError> {
        self.lock()?
            .query_row(
                "SELECT media_url, episode_data, position_ms, duration_ms, updated_at
                 FROM history WHERE profile = ?1 AND media_url = ?2 AND episode_data = ?3",
                params![self.profile(), media_url, episode_data],
                row_to_resume,
            )
            .optional()
            .map_err(db_err)
    }

    /// The episode last watched in each show, newest first.
    pub fn list_history(&self, limit: usize) -> Result<Vec<ResumePosition>, RustStreamError> {
        // With MAX(), SQLite takes the other columns from the row that holds the maximum.
        self.query_history(
            "SELECT media_url, episode_data, position_ms, duration_ms, MAX(updated_at) AS latest
             FROM history WHERE profile = ?1 GROUP BY media_url ORDER BY latest DESC LIMIT ?2",
            params![self.profile(), limit as i64],
        )
    }

    /// Every watched episode of one show, newest first.
    pub fn list_episode_progress(&self, media_url: &str) -> Result<Vec<ResumePosition>, RustStreamError> {
        self.query_history(
            "SELECT media_url, episode_data, position_ms, duration_ms, updated_at
             FROM history WHERE profile = ?1 AND media_url = ?2 ORDER BY updated_at DESC",
            params![self.profile(), media_url],
        )
    }

    fn query_history(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<ResumePosition>, RustStreamError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(sql).map_err(db_err)?;
        let rows = stmt.query_map(params, row_to_resume).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), RustStreamError> {
        write_setting(&*self.lock()?, key, value)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>, RustStreamError> {
        self.lock()?
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    pub fn load_settings(&self) -> Settings {
        self.get_setting(SETTINGS_STORAGE_KEY)
            .ok()
            .flatten()
            .map(|raw| Settings::from_json_migrated(&raw))
            .unwrap_or_default()
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), RustStreamError> {
        let json = serde_json::to_string(settings)
            .map_err(|e| RustStreamError::Parse(format!("serialize settings: {e}")))?;
        self.set_setting(SETTINGS_STORAGE_KEY, &json)
    }

    // shortcut: stored plaintext in SQLite; encrypt with OS keyring / SQLCipher before shipping auth tokens to users.
    pub fn set_credential(&self, provider: &str, payload: &str) -> Result<(), RustStreamError> {
        self.lock()?
            .execute(
                "INSERT INTO credentials (provider, payload) VALUES (?1, ?2)
                 ON CONFLICT(provider) DO UPDATE SET payload = excluded.payload",
                params![provider, payload],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_credential(&self, provider: &str) -> Result<Option<String>, RustStreamError> {
        self.lock()?
            .query_row(
                "SELECT payload FROM credentials WHERE provider = ?1",
                params![provider],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    pub fn export_backup(&self) -> Result<String, RustStreamError> {
        let mut profiles: HashMap<String, ProfileData> = HashMap::new();
        for name in self.profiles_with_data()? {
            let data = self.profile_data(&name)?;
            profiles.insert(name, data);
        }
        let settings = {
            let conn = self.lock()?;
            let mut stmt = conn.prepare("SELECT key, value FROM settings").map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(db_err)?;
            rows.collect::<Result<HashMap<_, _>, _>>().map_err(db_err)?
        };
        serde_json::to_string_pretty(&BackupPayload {
            default_profile: profiles.remove(DEFAULT_PROFILE).unwrap_or_default(),
            profiles,
            settings,
        })
        .map_err(|e| RustStreamError::Parse(e.to_string()))
    }

    fn profiles_with_data(&self) -> Result<Vec<String>, RustStreamError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT profile FROM bookmarks UNION SELECT profile FROM history UNION SELECT profile FROM items")
            .map_err(db_err)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
    }

    fn profile_data(&self, name: &str) -> Result<ProfileData, RustStreamError> {
        let bookmarks = self.bookmarks_of(name, None)?;
        let history = self.query_history(
            "SELECT media_url, episode_data, position_ms, duration_ms, updated_at FROM history WHERE profile = ?1",
            params![name],
        )?;
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT kind, key, json, updated_at FROM items WHERE profile = ?1")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![name], |r| {
                Ok(BackupItem {
                    kind: r.get(0)?,
                    item: Item { key: r.get(1)?, json: r.get(2)?, updated_at: r.get(3)? },
                })
            })
            .map_err(db_err)?;
        let items = rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?;
        Ok(ProfileData { bookmarks, history, items })
    }

    pub fn import_backup(&self, json: &str) -> Result<(), RustStreamError> {
        let payload: BackupPayload =
            serde_json::from_str(json).map_err(|e| RustStreamError::Parse(e.to_string()))?;
        // All or nothing, under one lock: dropping `tx` after an error undoes this restore only.
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        let default = (DEFAULT_PROFILE, &payload.default_profile);
        for (name, data) in payload.profiles.iter().map(|(n, d)| (n.as_str(), d)).chain([default]) {
            for bm in &data.bookmarks {
                write_bookmark(&tx, name, bm)?;
            }
            for pos in &data.history {
                write_resume(&tx, name, pos)?;
            }
            for i in &data.items {
                write_item(&tx, name, &i.kind, &i.item)?;
            }
        }
        for (k, v) in &payload.settings {
            write_setting(&tx, k, v)?;
        }
        tx.commit().map_err(db_err)?;
        drop(conn);
        self.set_profile(&self.load_settings().active_profile);
        Ok(())
    }
}

fn write_item(conn: &Connection, profile: &str, kind: &str, i: &Item) -> Result<(), RustStreamError> {
    conn.execute(
        "INSERT INTO items (profile, kind, key, json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(profile, kind, key) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at",
        params![profile, kind, i.key, i.json, i.updated_at],
    )
    .map_err(db_err)?;
    Ok(())
}

fn write_bookmark(conn: &Connection, profile: &str, b: &Bookmark) -> Result<(), RustStreamError> {
    let tv_type = serde_json::to_string(&b.tv_type).map_err(|e| RustStreamError::Parse(e.to_string()))?;
    conn.execute(
        "INSERT INTO bookmarks (profile, url, api_name, name, tv_type, poster_url, watch_status, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(profile, url) DO UPDATE SET
           api_name = excluded.api_name,
           name = excluded.name,
           tv_type = excluded.tv_type,
           poster_url = excluded.poster_url,
           watch_status = excluded.watch_status,
           updated_at = excluded.updated_at",
        params![profile, b.url, b.api_name, b.name, tv_type, b.poster_url, b.watch_status.as_str(), b.updated_at],
    )
    .map_err(db_err)?;
    Ok(())
}

fn write_resume(conn: &Connection, profile: &str, p: &ResumePosition) -> Result<(), RustStreamError> {
    conn.execute(
        "INSERT INTO history (profile, media_url, episode_data, position_ms, duration_ms, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(profile, media_url, episode_data) DO UPDATE SET
           position_ms = excluded.position_ms,
           duration_ms = excluded.duration_ms,
           updated_at = excluded.updated_at",
        params![profile, p.media_url, p.episode_data, p.position_ms as i64, p.duration_ms as i64, p.updated_at],
    )
    .map_err(db_err)?;
    Ok(())
}

fn write_setting(conn: &Connection, key: &str, value: &str) -> Result<(), RustStreamError> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(db_err)?;
    Ok(())
}

fn db_err(e: rusqlite::Error) -> RustStreamError {
    RustStreamError::ErrorLoading(format!("sqlite error: {e}"))
}

fn row_to_bookmark(r: &rusqlite::Row<'_>) -> rusqlite::Result<Bookmark> {
    let tv_raw: String = r.get(3)?;
    let status_raw: String = r.get(5)?;
    let tv_type: TvType = serde_json::from_str(&tv_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let watch_status = WatchStatus::from_str(&status_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Bookmark {
        url: r.get(0)?,
        api_name: r.get(1)?,
        name: r.get(2)?,
        tv_type,
        poster_url: r.get(4)?,
        watch_status,
        updated_at: r.get(6)?,
    })
}

fn row_to_resume(r: &rusqlite::Row<'_>) -> rusqlite::Result<ResumePosition> {
    Ok(ResumePosition {
        media_url: r.get(0)?,
        episode_data: r.get(1)?,
        position_ms: r.get::<_, i64>(2)? as u64,
        duration_ms: r.get::<_, i64>(3)? as u64,
        updated_at: r.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruststream_core::models::TvType;

    #[test]
    fn bookmark_roundtrip_and_delete() {
        let store = Storage::open_in_memory().unwrap();
        let bm = Bookmark {
            url: "https://mock.test/m/1".into(),
            api_name: "Mock".into(),
            name: "Movie 1".into(),
            tv_type: TvType::Movie,
            poster_url: Some("https://mock.test/p.jpg".into()),
            watch_status: WatchStatus::Watching,
            updated_at: 1000,
        };
        store.upsert_bookmark(&bm).unwrap();
        let list = store.list_bookmarks(Some(WatchStatus::Watching)).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Movie 1");

        store.remove_bookmark(&bm.url).unwrap();
        assert!(store.list_bookmarks(None).unwrap().is_empty());
    }

    #[test]
    fn each_episode_keeps_its_position_and_history_shows_the_latest() {
        let store = Storage::open_in_memory().unwrap();
        store
            .set_resume("https://mock.test/s/1", "ep-1", 12_000, 60_000, 100)
            .unwrap();
        store
            .set_resume("https://mock.test/s/1", "ep-2", 45_000, 60_000, 200)
            .unwrap();

        store
            .set_resume("https://mock.test/s/1", "ep-1", 13_000, 60_000, 150)
            .unwrap();

        let pos = store.get_resume("https://mock.test/s/1", "ep-1").unwrap().unwrap();
        assert_eq!(pos.position_ms, 13_000);
        let latest = store.list_history(10).unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!((latest[0].episode_data.as_str(), latest[0].position_ms), ("ep-2", 45_000));
        let all = store.list_episode_progress("https://mock.test/s/1").unwrap();
        assert_eq!(all.iter().map(|p| p.updated_at).collect::<Vec<_>>(), [200, 150]);
        assert!(store.list_episode_progress("other").unwrap().is_empty());
    }

    #[test]
    fn version_1_history_survives_the_upgrade() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (
                media_url TEXT PRIMARY KEY, episode_data TEXT NOT NULL, position_ms INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL, updated_at INTEGER NOT NULL
            );
            INSERT INTO history VALUES ('show', 'ep-1', 5, 10, 1), ('film', 'f', 7, 10, 2);
            PRAGMA user_version = 1;",
        )
        .unwrap();
        let store = Storage::from_conn(conn).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        store.set_resume("show", "ep-2", 6, 10, 3).unwrap();
        assert_eq!(store.get_resume("show", "ep-1").unwrap().unwrap().position_ms, 5);
        assert_eq!(store.list_history(10).unwrap().len(), 2);
    }

    #[test]
    fn profiles_are_separate_and_survive_backup_rename_and_delete() {
        let store = Storage::open_in_memory().unwrap();
        let fav = Item { key: "u".into(), json: "{}".into(), updated_at: 1 };
        store.set_resume("show", "ep", 1, 10, 1).unwrap();
        store.set_profile("Kids");
        assert!(store.list_history(10).unwrap().is_empty());
        store.set_resume("show", "ep", 5, 10, 1).unwrap();
        store.put_item(ItemKind::Favorite, &fav).unwrap();
        assert!(store.list_items(ItemKind::Subscription).unwrap().is_empty());

        let copy = Storage::open_in_memory().unwrap();
        copy.import_backup(&store.export_backup().unwrap()).unwrap();
        assert_eq!(copy.get_resume("show", "ep").unwrap().unwrap().position_ms, 1);
        copy.set_profile("Kids");
        assert_eq!(copy.get_resume("show", "ep").unwrap().unwrap().position_ms, 5);
        assert_eq!(copy.list_items(ItemKind::Favorite).unwrap(), [fav]);

        store.rename_profile("Kids", "Teens").unwrap();
        assert!(store.list_history(10).unwrap().is_empty());
        store.set_profile("Teens");
        assert_eq!(store.list_history(10).unwrap().len(), 1);
        store.delete_profile("Teens").unwrap();
        assert!(store.list_items(ItemKind::Favorite).unwrap().is_empty());
        store.set_profile(DEFAULT_PROFILE);
        assert_eq!(store.list_history(10).unwrap().len(), 1);
    }

    #[test]
    fn settings_and_credentials_roundtrip() {
        let store = Storage::open_in_memory().unwrap();
        store.set_setting("doh", "Cloudflare").unwrap();
        assert_eq!(
            store.get_setting("doh").unwrap().as_deref(),
            Some("Cloudflare")
        );

        store
            .set_credential("anilist", r#"{"token":"abc"}"#)
            .unwrap();
        assert_eq!(
            store.get_credential("anilist").unwrap().as_deref(),
            Some(r#"{"token":"abc"}"#)
        );
    }

    #[test]
    fn backup_export_and_import_restores_all_data() {
        let src = Storage::open_in_memory().unwrap();
        src.upsert_bookmark(&Bookmark {
            url: "https://mock.test/a".into(),
            api_name: "Mock".into(),
            name: "Anime A".into(),
            tv_type: TvType::Anime,
            poster_url: None,
            watch_status: WatchStatus::PlanToWatch,
            updated_at: 500,
        })
        .unwrap();
        src.set_resume("https://mock.test/a", "ep-3", 30_000, 120_000, 600)
            .unwrap();
        src.set_resume("https://mock.test/a", "ep-2", 120_000, 120_000, 500)
            .unwrap();
        src.set_setting("theme", "dark").unwrap();

        let json = src.export_backup().unwrap();

        let dst = Storage::open_in_memory().unwrap();
        dst.import_backup(&json).unwrap();
        assert_eq!(dst.list_bookmarks(None).unwrap().len(), 1);
        assert_eq!(
            dst.list_episode_progress("https://mock.test/a").unwrap(),
            src.list_episode_progress("https://mock.test/a").unwrap()
        );
        assert_eq!(dst.get_setting("theme").unwrap().as_deref(), Some("dark"));

        // Settings are written last; when that fails, nothing before it may stay.
        let broken = Storage::open_in_memory().unwrap();
        broken
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail BEFORE INSERT ON settings BEGIN SELECT RAISE(ABORT, 'full'); END;",
            )
            .unwrap();
        assert!(broken.import_backup(&json).is_err());
        assert!(broken.list_bookmarks(None).unwrap().is_empty());
        assert!(broken.get_resume("https://mock.test/a", "ep-3").unwrap().is_none());
    }

    #[test]
    fn schema_version_is_set_and_newer_versions_are_rejected() {
        let db = Storage::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);

        let dir = std::env::temp_dir().join(format!("ruststream_mig_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        {
            let conn = Connection::open(&dir).unwrap();
            conn.execute_batch("PRAGMA user_version = 999;").unwrap();
        }
        assert!(Storage::open(&dir).is_err());
        let _ = std::fs::remove_file(&dir);
    }
}
