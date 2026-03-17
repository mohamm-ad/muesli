use chrono::{DateTime, Utc};
use meeting_domain::{MeetingSession, TranscriptEvent};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const ARTIFACT_BUNDLE_ROOT_DIR: &str = "Meetings";
pub const NOTE_FILE_NAME: &str = "note.md";
pub const SESSION_FILE_NAME: &str = "session.toml";
pub const TRANSCRIPT_FILE_NAME: &str = "transcript.jsonl";
pub const AUDIO_DIR_NAME: &str = "audio";
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactLayout {
    root: PathBuf,
}

impl ArtifactLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn for_session(&self, session: &MeetingSession) -> SessionArtifacts {
        let session_dir = self
            .root
            .join(ARTIFACT_BUNDLE_ROOT_DIR)
            .join(session.started_at.format("%Y/%m/%d").to_string())
            .join(&session.slug);

        SessionArtifacts {
            session_dir: session_dir.clone(),
            note_path: session_dir.join(NOTE_FILE_NAME),
            session_path: session_dir.join(SESSION_FILE_NAME),
            transcript_path: session_dir.join(TRANSCRIPT_FILE_NAME),
            audio_dir: session_dir.join(AUDIO_DIR_NAME),
            artifacts_dir: session_dir.join(ARTIFACTS_DIR_NAME),
        }
    }

    pub fn persist_session_bundle(
        &self,
        session: &MeetingSession,
        transcript: &[TranscriptEvent],
        note_markdown: &str,
    ) -> Result<SessionArtifacts, StorageError> {
        let paths = self.for_session(session);
        fs::create_dir_all(&paths.audio_dir)?;
        fs::create_dir_all(&paths.artifacts_dir)?;
        fs::write(&paths.note_path, note_markdown)?;
        fs::write(&paths.session_path, toml::to_string_pretty(session)?)?;
        fs::write(&paths.transcript_path, transcript_jsonl(transcript)?)?;
        Ok(paths)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionArtifacts {
    pub session_dir: PathBuf,
    pub note_path: PathBuf,
    pub session_path: PathBuf,
    pub transcript_path: PathBuf,
    pub audio_dir: PathBuf,
    pub artifacts_dir: PathBuf,
}

pub fn transcript_jsonl(transcript: &[TranscriptEvent]) -> Result<String, StorageError> {
    let mut lines = Vec::with_capacity(transcript.len());
    for event in transcript {
        lines.push(serde_json::to_string(event)?);
    }
    Ok(lines.join("\n"))
}

pub struct StorageIndex {
    connection: Connection,
}

impl StorageIndex {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let connection = Connection::open(path)?;
        let index = Self { connection };
        index.ensure_schema()?;
        Ok(index)
    }

    pub fn ensure_schema(&self) -> Result<(), StorageError> {
        self.connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                slug TEXT NOT NULL,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                status TEXT NOT NULL,
                artifact_dir TEXT NOT NULL,
                session_json TEXT NOT NULL
            );
            "#,
        )?;
        Ok(())
    }

    pub fn upsert_session(&self, session: &MeetingSession) -> Result<(), StorageError> {
        let session_json = serde_json::to_string(session)?;
        self.connection.execute(
            r#"
            INSERT INTO sessions (id, title, slug, started_at, ended_at, status, artifact_dir, session_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(id) DO UPDATE SET
              title = excluded.title,
              slug = excluded.slug,
              started_at = excluded.started_at,
              ended_at = excluded.ended_at,
              status = excluded.status,
              artifact_dir = excluded.artifact_dir,
              session_json = excluded.session_json
            "#,
            params![
                session.id.to_string(),
                &session.title,
                &session.slug,
                session.started_at.to_rfc3339(),
                session.ended_at.as_ref().map(|ended| ended.to_rfc3339()),
                serde_json::to_string(&session.status)?,
                session.artifact_dir.display().to_string(),
                session_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<IndexedSession>, StorageError> {
        let mut statement = self.connection.prepare(
            r#"
            SELECT id, title, slug, started_at, ended_at, status, artifact_dir
            FROM sessions
            ORDER BY started_at DESC
            "#,
        )?;

        let rows =
            statement.query_map([], |row| {
                let started_at: String = row.get(3)?;
                let ended_at: Option<String> = row.get(4)?;
                Ok(IndexedSession {
                    id: Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    title: row.get(1)?,
                    slug: row.get(2)?,
                    started_at: parse_rfc3339(&started_at).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    ended_at: ended_at.as_deref().map(parse_rfc3339).transpose().map_err(
                        |error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                4,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        },
                    )?,
                    status: row.get(5)?,
                    artifact_dir: PathBuf::from(row.get::<_, String>(6)?),
                })
            })?;

        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSession {
    pub id: Uuid,
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status: String,
    pub artifact_dir: PathBuf,
}

fn parse_rfc3339(value: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::ser::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_test_support::{
        fixture_path, read_fixture, sample_diarized_transcript, sample_finalized_session,
        sample_insights,
    };
    use tempfile::tempdir;

    fn sample_session() -> MeetingSession {
        sample_finalized_session()
    }

    #[test]
    fn artifact_layout_uses_expected_folder_shape() {
        let layout = ArtifactLayout::new("/tmp/repo");
        let session = sample_session();
        let artifacts = layout.for_session(&session);

        assert_eq!(
            artifacts.session_dir,
            PathBuf::from("/tmp/repo/Meetings/2026/03/16/weekly-sync")
        );
        assert_eq!(
            artifacts.note_path,
            PathBuf::from("/tmp/repo/Meetings/2026/03/16/weekly-sync/note.md")
        );
    }

    #[test]
    fn storage_index_round_trips_session_metadata() {
        let temp_dir = tempdir().expect("tempdir");
        let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");
        let session = sample_session();

        index.upsert_session(&session).expect("insert");
        let sessions = index.list_sessions().expect("list");

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].slug, "weekly-sync");
        assert!(sessions[0].status.contains("finalized"));
    }

    #[test]
    fn transcript_jsonl_matches_canonical_fixture() {
        let rendered = transcript_jsonl(&sample_diarized_transcript()).expect("jsonl");
        assert_eq!(
            rendered,
            read_fixture("contracts/bundle/transcript.jsonl").trim_end()
        );
    }

    #[test]
    fn persisted_bundle_matches_canonical_contract_files() {
        let temp_dir = tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(temp_dir.path());
        let session = sample_session();

        let note_markdown = meeting_export_markdown::render_note(
            &session,
            &sample_insights(),
            &sample_diarized_transcript(),
        );
        let persisted = layout
            .persist_session_bundle(&session, &sample_diarized_transcript(), &note_markdown)
            .expect("bundle persists");

        assert!(persisted.audio_dir.exists());
        assert!(persisted.artifacts_dir.exists());
        assert_eq!(
            fs::read_to_string(&persisted.note_path).expect("note"),
            read_fixture("contracts/bundle/note.md")
        );
        assert_eq!(
            fs::read_to_string(&persisted.session_path).expect("session"),
            read_fixture("contracts/bundle/session.toml")
        );
        assert_eq!(
            fs::read_to_string(&persisted.transcript_path).expect("transcript"),
            read_fixture("contracts/bundle/transcript.jsonl").trim_end()
        );
        assert!(fixture_path("contracts/bundle/note.md").exists());
    }
}
