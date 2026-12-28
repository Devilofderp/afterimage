use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

fn parse_rfc3339_utc_nanos(s: &str) -> Option<i128> {
    let dt = DateTime::parse_from_rfc3339(s.trim()).ok()?;
    let secs = dt.timestamp() as i128;
    let nanos = dt.timestamp_subsec_nanos() as i128;
    Some(secs * 1_000_000_000 + nanos)
}

fn recording_sort_timestamp_nanos(entry: &RecordingEntry) -> i128 {
    parse_rfc3339_utc_nanos(&entry.started_at)
        .or_else(|| entry.ended_at.as_deref().and_then(parse_rfc3339_utc_nanos))
        .unwrap_or(i128::MIN)
}

/// Deterministic newest-first comparator for recordings and clips:
/// 1. Parsed UTC timestamp descending (handles mixed offsets and variable fractional precision)
/// 2. Database row ID descending
/// 3. File path descending (case-insensitive)
pub fn compare_recordings_newest_first(a: &RecordingEntry, b: &RecordingEntry) -> Ordering {
    let ts_a = recording_sort_timestamp_nanos(a);
    let ts_b = recording_sort_timestamp_nanos(b);
    ts_b.cmp(&ts_a)
        .then_with(|| b.id.cmp(&a.id))
        .then_with(|| {
            b.file_path
                .to_ascii_lowercase()
                .cmp(&a.file_path.to_ascii_lowercase())
        })
}

/// Extracts an embedded `YYYY-MM-DD_HH-MM-SS` recording timestamp from a filename stem
/// (e.g. `Overwatch_2026-12-27_19-24-44_02` or `Desktop_clip_30s_2026-12-26_00-38-42`)
/// and converts it to a local RFC3339 timestamp string.
pub fn parse_timestamp_from_filename_stem(stem: &str) -> Option<String> {
    let bytes = stem.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    // Scan from the right so a game title containing numbers does not shadow the actual stamp.
    for start in (0..=bytes.len() - 19).rev() {
        let slice = &stem[start..start + 19];
        let b = slice.as_bytes();
        if b[4] == b'-'
            && b[7] == b'-'
            && b[10] == b'_'
            && b[13] == b'-'
            && b[16] == b'-'
        {
            if let Ok(naive) = NaiveDateTime::parse_from_str(slice, "%Y-%m-%d_%H-%M-%S") {
                let dt = Local
                    .from_local_datetime(&naive)
                    .earliest()
                    .or_else(|| Local.from_local_datetime(&naive).latest())?;
                return Some(dt.to_rfc3339());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GamePlaytimeStat {
    pub id: i64,
    pub name: String,
    pub exe_name: String,
    pub exe_path: String,
    pub folder_path: String,
    pub first_seen_at: String,
    pub last_played_at: String,
    pub total_seconds: i64,
    pub focused_seconds: i64,
    pub session_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaySessionRecord {
    pub id: i64,
    pub game_id: i64,
    pub game_name: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub total_seconds: i64,
    pub focused_seconds: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingKind {
    Session,
    Clip,
}

impl RecordingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Clip => "clip",
        }
    }

    pub fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("clip") {
            Self::Clip
        } else {
            Self::Session
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingEntry {
    pub id: i64,
    pub file_path: String,
    pub kind: RecordingKind,
    pub game_name: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_secs: f64,
    pub file_size_bytes: i64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub audio_tracks: u32,
    pub thumbnail_path: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct NewRecordingEntry {
    pub file_path: PathBuf,
    pub kind: RecordingKind,
    pub game_name: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub audio_tracks: u32,
    pub thumbnail_path: Option<PathBuf>,
}

/// Local SQLite database storing per-game playtime (total + focused) and recordings/clips catalog.
pub struct RecorderDb {
    conn: Connection,
}

impl RecorderDb {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create database directory {}", parent.display())
                })?;
            }
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("Failed to open SQLite database {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS games (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                name            TEXT NOT NULL UNIQUE,
                exe_name        TEXT NOT NULL DEFAULT '',
                exe_path        TEXT NOT NULL DEFAULT '',
                folder_path     TEXT NOT NULL DEFAULT '',
                first_seen_at   TEXT NOT NULL,
                last_played_at  TEXT NOT NULL,
                total_seconds   INTEGER NOT NULL DEFAULT 0,
                focused_seconds INTEGER NOT NULL DEFAULT 0,
                session_count   INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS play_sessions (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                game_id         INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
                started_at      TEXT NOT NULL,
                ended_at        TEXT,
                total_seconds   INTEGER NOT NULL DEFAULT 0,
                focused_seconds INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS recordings (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                file_path       TEXT NOT NULL UNIQUE,
                kind            TEXT NOT NULL,
                game_name       TEXT NOT NULL,
                started_at      TEXT NOT NULL,
                ended_at        TEXT,
                duration_secs   REAL NOT NULL DEFAULT 0.0,
                file_size_bytes INTEGER NOT NULL DEFAULT 0,
                width           INTEGER NOT NULL DEFAULT 0,
                height          INTEGER NOT NULL DEFAULT 0,
                fps             INTEGER NOT NULL DEFAULT 0,
                codec           TEXT NOT NULL DEFAULT '',
                audio_tracks    INTEGER NOT NULL DEFAULT 0,
                thumbnail_path  TEXT,
                pinned          INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_recordings_started ON recordings(started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_recordings_kind ON recordings(kind);
            CREATE INDEX IF NOT EXISTS idx_play_sessions_game ON play_sessions(game_id);
            ",
        )?;
        Ok(())
    }

    /// Starts a new playtime session for `game_name`, returning `(game_id, session_id)`.
    pub fn start_play_session(
        &self,
        game_name: &str,
        exe_name: &str,
        exe_path: &Path,
        folder_path: &Path,
    ) -> Result<(i64, i64)> {
        let now = Local::now().to_rfc3339();
        let existing_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM games WHERE name = ?1",
                params![game_name],
                |row| row.get(0),
            )
            .optional()?;

        let game_id = match existing_id {
            Some(id) => {
                self.conn.execute(
                    "UPDATE games SET exe_name = ?1, exe_path = ?2, folder_path = ?3,
                     last_played_at = ?4, session_count = session_count + 1 WHERE id = ?5",
                    params![
                        exe_name,
                        exe_path.to_string_lossy(),
                        folder_path.to_string_lossy(),
                        now,
                        id
                    ],
                )?;
                id
            }
            None => {
                self.conn.execute(
                    "INSERT INTO games (name, exe_name, exe_path, folder_path, first_seen_at, last_played_at, total_seconds, focused_seconds, session_count)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5, 0, 0, 1)",
                    params![
                        game_name,
                        exe_name,
                        exe_path.to_string_lossy(),
                        folder_path.to_string_lossy(),
                        now
                    ],
                )?;
                self.conn.last_insert_rowid()
            }
        };

        self.conn.execute(
            "INSERT INTO play_sessions (game_id, started_at, total_seconds, focused_seconds)
             VALUES (?1, ?2, 0, 0)",
            params![game_id, now],
        )?;
        let session_id = self.conn.last_insert_rowid();
        Ok((game_id, session_id))
    }

    /// Adds incremental playtime seconds (both total and focused) atomically so crashes lose minimal data.
    pub fn add_playtime_delta(
        &self,
        game_id: i64,
        session_id: i64,
        delta_total_secs: i64,
        delta_focused_secs: i64,
    ) -> Result<()> {
        if delta_total_secs <= 0 && delta_focused_secs <= 0 {
            return Ok(());
        }
        let now = Local::now().to_rfc3339();
        self.conn.execute(
            "UPDATE play_sessions SET total_seconds = total_seconds + ?1, focused_seconds = focused_seconds + ?2
             WHERE id = ?3",
            params![delta_total_secs.max(0), delta_focused_secs.max(0), session_id],
        )?;
        self.conn.execute(
            "UPDATE games SET total_seconds = total_seconds + ?1, focused_seconds = focused_seconds + ?2,
             last_played_at = ?3 WHERE id = ?4",
            params![delta_total_secs.max(0), delta_focused_secs.max(0), now, game_id],
        )?;
        Ok(())
    }

    pub fn end_play_session(&self, session_id: i64) -> Result<()> {
        let now = Local::now().to_rfc3339();
        self.conn.execute(
            "UPDATE play_sessions SET ended_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?;
        Ok(())
    }

    pub fn list_game_playtime(&self) -> Result<Vec<GamePlaytimeStat>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, exe_name, exe_path, folder_path, first_seen_at, last_played_at,
                    total_seconds, focused_seconds, session_count
             FROM games ORDER BY total_seconds DESC, last_played_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(GamePlaytimeStat {
                id: row.get(0)?,
                name: row.get(1)?,
                exe_name: row.get(2)?,
                exe_path: row.get(3)?,
                folder_path: row.get(4)?,
                first_seen_at: row.get(5)?,
                last_played_at: row.get(6)?,
                total_seconds: row.get(7)?,
                focused_seconds: row.get(8)?,
                session_count: row.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_recent_play_sessions(&self, limit: usize) -> Result<Vec<PlaySessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.game_id, g.name, s.started_at, s.ended_at, s.total_seconds, s.focused_seconds
             FROM play_sessions s JOIN games g ON s.game_id = g.id
             ORDER BY s.started_at DESC, s.id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(PlaySessionRecord {
                id: row.get(0)?,
                game_id: row.get(1)?,
                game_name: row.get(2)?,
                started_at: row.get(3)?,
                ended_at: row.get(4)?,
                total_seconds: row.get(5)?,
                focused_seconds: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn upsert_recording(&self, rec: &NewRecordingEntry) -> Result<i64> {
        let path_str = rec.file_path.to_string_lossy().into_owned();
        let thumb_str = rec
            .thumbnail_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        self.conn.execute(
            "INSERT INTO recordings
             (file_path, kind, game_name, started_at, ended_at, duration_secs, file_size_bytes,
              width, height, fps, codec, audio_tracks, thumbnail_path, pinned)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0)
             ON CONFLICT(file_path) DO UPDATE SET
              ended_at = excluded.ended_at,
              duration_secs = excluded.duration_secs,
              file_size_bytes = excluded.file_size_bytes,
              width = excluded.width,
              height = excluded.height,
              fps = excluded.fps,
              codec = excluded.codec,
              audio_tracks = excluded.audio_tracks,
              thumbnail_path = COALESCE(excluded.thumbnail_path, recordings.thumbnail_path)",
            params![
                path_str,
                rec.kind.as_str(),
                rec.game_name,
                rec.started_at,
                rec.ended_at,
                rec.duration_secs,
                rec.file_size_bytes as i64,
                rec.width,
                rec.height,
                rec.fps,
                rec.codec,
                rec.audio_tracks,
                thumb_str
            ],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM recordings WHERE file_path = ?1",
            params![path_str],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn list_recordings(&self, kind_filter: Option<RecordingKind>) -> Result<Vec<RecordingEntry>> {
        let sql = match kind_filter {
            Some(_) => {
                "SELECT id, file_path, kind, game_name, started_at, ended_at, duration_secs,
                        file_size_bytes, width, height, fps, codec, audio_tracks, thumbnail_path, pinned
                 FROM recordings WHERE kind = ?1 ORDER BY started_at DESC, id DESC"
            }
            None => {
                "SELECT id, file_path, kind, game_name, started_at, ended_at, duration_secs,
                        file_size_bytes, width, height, fps, codec, audio_tracks, thumbnail_path, pinned
                 FROM recordings ORDER BY started_at DESC, id DESC"
            }
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            let kind_s: String = row.get(2)?;
            let pinned_i: i64 = row.get(14)?;
            Ok(RecordingEntry {
                id: row.get(0)?,
                file_path: row.get(1)?,
                kind: RecordingKind::parse(&kind_s),
                game_name: row.get(3)?,
                started_at: row.get(4)?,
                ended_at: row.get(5)?,
                duration_secs: row.get(6)?,
                file_size_bytes: row.get(7)?,
                width: row.get(8)?,
                height: row.get(9)?,
                fps: row.get(10)?,
                codec: row.get(11)?,
                audio_tracks: row.get(12)?,
                thumbnail_path: row.get(13)?,
                pinned: pinned_i != 0,
            })
        };
        let mut out = Vec::new();
        if let Some(k) = kind_filter {
            let rows = stmt.query_map(params![k.as_str()], map_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map([], map_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        out.sort_by(compare_recordings_newest_first);
        Ok(out)
    }

    /// Lists unpinned full session recordings oldest-first (used by storage cleanup).
    /// Clips are explicitly excluded at the SQL level as an additional safety guarantee.
    pub fn list_prunable_sessions_oldest_first(&self) -> Result<Vec<RecordingEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_path, kind, game_name, started_at, ended_at, duration_secs,
                    file_size_bytes, width, height, fps, codec, audio_tracks, thumbnail_path, pinned
             FROM recordings
             WHERE kind = 'session' AND pinned = 0
             ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let kind_s: String = row.get(2)?;
            Ok(RecordingEntry {
                id: row.get(0)?,
                file_path: row.get(1)?,
                kind: RecordingKind::parse(&kind_s),
                game_name: row.get(3)?,
                started_at: row.get(4)?,
                ended_at: row.get(5)?,
                duration_secs: row.get(6)?,
                file_size_bytes: row.get(7)?,
                width: row.get(8)?,
                height: row.get(9)?,
                fps: row.get(10)?,
                codec: row.get(11)?,
                audio_tracks: row.get(12)?,
                thumbnail_path: row.get(13)?,
                pinned: false,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Lists unpinned saved clips oldest-first (used only when `include_clips_in_storage_limit` is enabled).
    pub fn list_prunable_clips_oldest_first(&self) -> Result<Vec<RecordingEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_path, kind, game_name, started_at, ended_at, duration_secs,
                    file_size_bytes, width, height, fps, codec, audio_tracks, thumbnail_path, pinned
             FROM recordings
             WHERE kind = 'clip' AND pinned = 0
             ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let kind_s: String = row.get(2)?;
            Ok(RecordingEntry {
                id: row.get(0)?,
                file_path: row.get(1)?,
                kind: RecordingKind::parse(&kind_s),
                game_name: row.get(3)?,
                started_at: row.get(4)?,
                ended_at: row.get(5)?,
                duration_secs: row.get(6)?,
                file_size_bytes: row.get(7)?,
                width: row.get(8)?,
                height: row.get(9)?,
                fps: row.get(10)?,
                codec: row.get(11)?,
                audio_tracks: row.get(12)?,
                thumbnail_path: row.get(13)?,
                pinned: false,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Returns lowercase file paths of all pinned recordings (sessions and clips) so cleanup never deletes them.
    pub fn list_pinned_paths_lower(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT file_path FROM recordings WHERE pinned != 0")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = std::collections::HashSet::new();
        for r in rows {
            out.insert(r?.to_ascii_lowercase());
        }
        Ok(out)
    }

    pub fn set_recording_pinned(&self, id: i64, pinned: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE recordings SET pinned = ?1 WHERE id = ?2",
            params![if pinned { 1i64 } else { 0i64 }, id],
        )?;
        Ok(())
    }

    pub fn set_recording_thumbnail(&self, id: i64, thumbnail_path: &Path) -> Result<()> {
        self.conn.execute(
            "UPDATE recordings SET thumbnail_path = ?1 WHERE id = ?2",
            params![thumbnail_path.to_string_lossy(), id],
        )?;
        Ok(())
    }

    pub fn delete_recording_by_id(&self, id: i64) -> Result<Option<RecordingEntry>> {
        let entry: Option<RecordingEntry> = self
            .conn
            .query_row(
                "SELECT id, file_path, kind, game_name, started_at, ended_at, duration_secs,
                        file_size_bytes, width, height, fps, codec, audio_tracks, thumbnail_path, pinned
                 FROM recordings WHERE id = ?1",
                params![id],
                |row| {
                    let kind_s: String = row.get(2)?;
                    let pinned_i: i64 = row.get(14)?;
                    Ok(RecordingEntry {
                        id: row.get(0)?,
                        file_path: row.get(1)?,
                        kind: RecordingKind::parse(&kind_s),
                        game_name: row.get(3)?,
                        started_at: row.get(4)?,
                        ended_at: row.get(5)?,
                        duration_secs: row.get(6)?,
                        file_size_bytes: row.get(7)?,
                        width: row.get(8)?,
                        height: row.get(9)?,
                        fps: row.get(10)?,
                        codec: row.get(11)?,
                        audio_tracks: row.get(12)?,
                        thumbnail_path: row.get(13)?,
                        pinned: pinned_i != 0,
                    })
                },
            )
            .optional()?;
        if entry.is_some() {
            self.conn
                .execute("DELETE FROM recordings WHERE id = ?1", params![id])?;
        }
        Ok(entry)
    }

    pub fn delete_recording_by_path(&self, file_path: &Path) -> Result<()> {
        self.conn.execute(
            "DELETE FROM recordings WHERE file_path = ?1",
            params![file_path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Removes database rows whose underlying files no longer exist on disk.
    pub fn prune_missing_files(&self) -> Result<usize> {
        let all = self.list_recordings(None)?;
        let mut removed = 0usize;
        for rec in all {
            if !Path::new(&rec.file_path).exists() {
                let _ = self.delete_recording_by_id(rec.id);
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_total_and_focused_playtime_separately() {
        let db = RecorderDb::open_in_memory().unwrap();
        let (gid, sid) = db
            .start_play_session(
                "League of Legends",
                "League of Legends.exe",
                Path::new(r"X:\Riot Games\League of Legends\Game\League of Legends.exe"),
                Path::new(r"X:\Riot Games\League of Legends"),
            )
            .unwrap();
        db.add_playtime_delta(gid, sid, 120, 95).unwrap();
        db.add_playtime_delta(gid, sid, 60, 40).unwrap();
        db.end_play_session(sid).unwrap();

        let stats = db.list_game_playtime().unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].name, "League of Legends");
        assert_eq!(stats[0].total_seconds, 180);
        assert_eq!(stats[0].focused_seconds, 135);
        assert_eq!(stats[0].session_count, 1);

        let sessions = db.list_recent_play_sessions(10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].ended_at.is_some());
    }

    #[test]
    fn prunable_sessions_excludes_clips_and_pinned() {
        let db = RecorderDb::open_in_memory().unwrap();
        let s1 = db
            .upsert_recording(&NewRecordingEntry {
                file_path: PathBuf::from(r"R:\Sessions\Game_01.mkv"),
                kind: RecordingKind::Session,
                game_name: "Game".into(),
                started_at: "2026-12-20T10:00:00Z".into(),
                ended_at: None,
                duration_secs: 600.0,
                file_size_bytes: 1_000_000,
                width: 1920,
                height: 1080,
                fps: 60,
                codec: "h264_nvenc".into(),
                audio_tracks: 5,
                thumbnail_path: None,
            })
            .unwrap();
        let s2 = db
            .upsert_recording(&NewRecordingEntry {
                file_path: PathBuf::from(r"R:\Sessions\Game_02.mkv"),
                kind: RecordingKind::Session,
                game_name: "Game".into(),
                started_at: "2026-12-21T10:00:00Z".into(),
                ended_at: None,
                duration_secs: 600.0,
                file_size_bytes: 1_000_000,
                width: 1920,
                height: 1080,
                fps: 60,
                codec: "h264_nvenc".into(),
                audio_tracks: 5,
                thumbnail_path: None,
            })
            .unwrap();
        db.upsert_recording(&NewRecordingEntry {
            file_path: PathBuf::from(r"R:\Clips\Game_clip_30s.mp4"),
            kind: RecordingKind::Clip,
            game_name: "Game".into(),
            started_at: "2026-12-19T10:00:00Z".into(),
            ended_at: None,
            duration_secs: 30.0,
            file_size_bytes: 500_000,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "h264_nvenc".into(),
            audio_tracks: 5,
            thumbnail_path: None,
        })
        .unwrap();
        db.set_recording_pinned(s1, true).unwrap();

        let prunable = db.list_prunable_sessions_oldest_first().unwrap();
        assert_eq!(prunable.len(), 1);
        assert_eq!(prunable[0].id, s2);
    }

    #[test]
    fn list_recordings_sorts_newest_first_across_sessions_clips_offsets_and_ties() {
        let db = RecorderDb::open_in_memory().unwrap();
        let insert = |path: &str, kind: RecordingKind, game: &str, ts: &str| {
            db.upsert_recording(&NewRecordingEntry {
                file_path: PathBuf::from(path),
                kind,
                game_name: game.into(),
                started_at: ts.into(),
                ended_at: None,
                duration_secs: 60.0,
                file_size_bytes: 1_000_000,
                width: 1920,
                height: 1080,
                fps: 60,
                codec: "hevc_nvenc".into(),
                audio_tracks: 5,
                thumbnail_path: None,
            })
            .unwrap()
        };

        // Insert intentionally out of chronological order, including:
        // - DST/timezone offset difference (01:15-07:00 is 45m AFTER 01:30-06:00)
        // - Variable fractional-second precision (.1 vs .123456789 vs whole second)
        // - Exact timestamp tie broken deterministically by higher id first
        let s_old = insert(
            r"R:\Sessions\GameA_old.mkv",
            RecordingKind::Session,
            "GameA",
            "2026-11-01T01:30:00-06:00", // 07:30:00 UTC
        );
        let c_mid = insert(
            r"R:\Clips\GameB_clip_mid.mp4",
            RecordingKind::Clip,
            "GameB",
            "2026-11-01T01:15:00-07:00", // 08:15:00 UTC (newer despite earlier local clock!)
        );
        let s_tie_first = insert(
            r"R:\Sessions\GameA_tie1.mkv",
            RecordingKind::Session,
            "GameA",
            "2026-12-27T19:36:27.317081400-07:00",
        );
        let s_tie_second = insert(
            r"R:\Sessions\GameB_tie2.mkv",
            RecordingKind::Session,
            "GameB",
            "2026-12-27T19:36:27.317081400-07:00",
        );
        let c_newest = insert(
            r"R:\Clips\GameA_clip_newest.mp4",
            RecordingKind::Clip,
            "GameA",
            "2026-12-28T10:30:00.5-07:00",
        );
        let s_between = insert(
            r"R:\Sessions\GameB_between.mkv",
            RecordingKind::Session,
            "GameB",
            "2026-12-28T10:30:00.123456789-07:00",
        );

        let all = db.list_recordings(None).unwrap();
        let all_ids: Vec<i64> = all.iter().map(|r| r.id).collect();
        assert_eq!(
            all_ids,
            vec![c_newest, s_between, s_tie_second, s_tie_first, c_mid, s_old]
        );

        let sessions = db.list_recordings(Some(RecordingKind::Session)).unwrap();
        let session_ids: Vec<i64> = sessions.iter().map(|r| r.id).collect();
        assert_eq!(session_ids, vec![s_between, s_tie_second, s_tie_first, s_old]);

        let clips = db.list_recordings(Some(RecordingKind::Clip)).unwrap();
        let clip_ids: Vec<i64> = clips.iter().map(|r| r.id).collect();
        assert_eq!(clip_ids, vec![c_newest, c_mid]);
    }

    #[test]
    fn parses_recording_timestamp_from_session_and_clip_filenames() {
        let sess_ts = parse_timestamp_from_filename_stem("Overwatch_2026-12-27_19-24-44_02")
            .expect("session stem should parse");
        let clip_ts = parse_timestamp_from_filename_stem("Desktop_clip_30s_2026-12-27_19-25-10")
            .expect("clip stem should parse");
        let dt_sess = DateTime::parse_from_rfc3339(&sess_ts).unwrap();
        let dt_clip = DateTime::parse_from_rfc3339(&clip_ts).unwrap();
        assert!(dt_clip > dt_sess);
        assert!(parse_timestamp_from_filename_stem("random_video_without_stamp").is_none());
    }
}
