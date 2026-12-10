use chrono::{DateTime, Duration, Local, Utc};
use meeting_domain::{
    FinalizationMetadata, MeetingSession, SessionSetup, SessionSource, TranscriptEvent,
    TranscriptFormat, TranscriptSource, TranscriptState, FORMAT_VERSION,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const NOTE_FILE_NAME: &str = "note.md";
pub const SESSION_FILE_NAME: &str = "session.toml";
pub const TRANSCRIPT_FILE_NAME: &str = "transcript.jsonl";
pub const AUDIO_DIR_NAME: &str = "audio";
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";
pub const LIVE_DIR_NAME: &str = "live";
pub const CHECKPOINTS_DIR_NAME: &str = "checkpoints";
pub const IMPORTS_DIR_NAME: &str = "imports";
pub const FINALIZATIONS_DIR_NAME: &str = "finalizations";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactLayout {
    root: PathBuf,
}

impl ArtifactLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn for_session(&self, session: &MeetingSession) -> SessionArtifacts {
        let session_dir = if session.artifact_dir.as_os_str().is_empty() {
            self.default_session_dir(session)
        } else {
            session.artifact_dir.clone()
        };
        let artifacts_dir = session_dir.join(ARTIFACTS_DIR_NAME);
        let live_dir = artifacts_dir.join(LIVE_DIR_NAME);

        SessionArtifacts {
            session_dir: session_dir.clone(),
            note_path: session_dir.join(NOTE_FILE_NAME),
            session_path: session_dir.join(SESSION_FILE_NAME),
            transcript_path: session_dir.join(TRANSCRIPT_FILE_NAME),
            audio_dir: session_dir.join(AUDIO_DIR_NAME),
            artifacts_dir: artifacts_dir.clone(),
            live_dir: live_dir.clone(),
            checkpoints_dir: live_dir.join(CHECKPOINTS_DIR_NAME),
            imports_dir: artifacts_dir.join(IMPORTS_DIR_NAME),
            finalizations_dir: artifacts_dir.join(FINALIZATIONS_DIR_NAME),
        }
    }

    pub fn allocate_session_dir(&self, session: &MeetingSession) -> PathBuf {
        if !session.artifact_dir.as_os_str().is_empty() {
            return session.artifact_dir.clone();
        }

        let preferred = self.default_session_dir(session);
        if !preferred.exists() {
            return preferred;
        }

        self.default_session_parent(session).join(format!(
            "{}-{}",
            session.slug,
            &session.id.to_string()[..8]
        ))
    }

    fn default_session_dir(&self, session: &MeetingSession) -> PathBuf {
        self.default_session_parent(session).join(&session.slug)
    }

    fn default_session_parent(&self, session: &MeetingSession) -> PathBuf {
        self.root.join(
            session
                .started_at
                .with_timezone(&Local)
                .format("%Y-%m-%d")
                .to_string(),
        )
    }

    pub fn persist_session_bundle(
        &self,
        session: &MeetingSession,
        transcript: &[TranscriptEvent],
        note_markdown: &str,
    ) -> Result<SessionArtifacts, StorageError> {
        let mut session = session.clone();
        session.format_version = FORMAT_VERSION;
        let paths = self.for_session(&session);
        fs::create_dir_all(&paths.audio_dir)?;
        fs::create_dir_all(&paths.artifacts_dir)?;
        fs::create_dir_all(&paths.live_dir)?;
        fs::create_dir_all(&paths.checkpoints_dir)?;
        fs::create_dir_all(&paths.imports_dir)?;
        fs::create_dir_all(&paths.finalizations_dir)?;
        fs::write(&paths.note_path, note_markdown)?;
        fs::write(&paths.session_path, toml::to_string_pretty(&session)?)?;
        fs::write(&paths.transcript_path, transcript_jsonl(transcript)?)?;
        Ok(paths)
    }

    pub fn copy_imported_sources(
        &self,
        session: &MeetingSession,
        transcript_path: &Path,
        transcript_format: TranscriptFormat,
        audio_path: Option<&Path>,
    ) -> Result<ImportedSourceCopies, StorageError> {
        let paths = self.for_session(session);
        fs::create_dir_all(&paths.audio_dir)?;
        fs::create_dir_all(&paths.imports_dir)?;

        let original_transcript_copy = if transcript_format == TranscriptFormat::Jsonl {
            None
        } else {
            let file_name = required_file_name(transcript_path)?;
            let copy_path = paths.imports_dir.join(file_name);
            fs::copy(transcript_path, &copy_path)?;
            Some(copy_path)
        };

        let audio_copy = audio_path.map(|path| -> Result<PathBuf, StorageError> {
            let file_name = required_file_name(path)?;
            let copy_path = paths.audio_dir.join(file_name);
            fs::copy(path, &copy_path)?;
            Ok(copy_path)
        });

        Ok(ImportedSourceCopies {
            original_transcript_copy,
            audio_copy: audio_copy.transpose()?,
        })
    }

    pub fn write_finalization_receipt(
        &self,
        session: &MeetingSession,
        receipt: &FinalizationReceipt,
    ) -> Result<PathBuf, StorageError> {
        let paths = self.for_session(session);
        fs::create_dir_all(&paths.finalizations_dir)?;
        let file_name = format!("{}.json", receipt.recorded_at.format("%Y%m%dT%H%M%SZ"));
        let receipt_path = paths.finalizations_dir.join(file_name);
        fs::write(&receipt_path, serde_json::to_string_pretty(receipt)?)?;
        Ok(receipt_path)
    }

    pub fn load_session_bundle(
        &self,
        session_dir: impl AsRef<Path>,
    ) -> Result<SessionBundle, StorageError> {
        let session_dir = session_dir.as_ref();
        let session: MeetingSession =
            toml::from_str(&fs::read_to_string(session_dir.join(SESSION_FILE_NAME))?)?;
        let transcript =
            parse_canonical_jsonl(&fs::read_to_string(session_dir.join(TRANSCRIPT_FILE_NAME))?)?;
        let note_markdown = fs::read_to_string(session_dir.join(NOTE_FILE_NAME))?;

        Ok(SessionBundle {
            session,
            transcript,
            note_markdown,
        })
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
    pub live_dir: PathBuf,
    pub checkpoints_dir: PathBuf,
    pub imports_dir: PathBuf,
    pub finalizations_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSourceCopies {
    pub original_transcript_copy: Option<PathBuf>,
    pub audio_copy: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionBundle {
    pub session: MeetingSession,
    pub transcript: Vec<TranscriptEvent>,
    pub note_markdown: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTranscript {
    pub format: TranscriptFormat,
    pub events: Vec<TranscriptEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationOperation {
    Import,
    RerunSummary,
    LiveCapture,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationOutcome {
    Success,
    Failure,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinalizationReceipt {
    pub operation: FinalizationOperation,
    pub profile_name: String,
    pub template_id: String,
    pub outcome: FinalizationOutcome,
    #[serde(default)]
    pub finalization: FinalizationMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub recorded_at: DateTime<Utc>,
}

pub fn transcript_jsonl(transcript: &[TranscriptEvent]) -> Result<String, StorageError> {
    let mut lines = Vec::with_capacity(transcript.len());
    for event in transcript {
        lines.push(serde_json::to_string(event)?);
    }
    Ok(lines.join("\n"))
}

pub fn parse_transcript_file(path: &Path) -> Result<ParsedTranscript, StorageError> {
    let contents = fs::read_to_string(path)?;
    let format = detect_transcript_format(path)?;
    let events = match format {
        TranscriptFormat::Jsonl => parse_canonical_jsonl(&contents)?,
        TranscriptFormat::Srt => parse_subtitle_blocks(&contents, TranscriptFormat::Srt)?,
        TranscriptFormat::Vtt => parse_subtitle_blocks(&contents, TranscriptFormat::Vtt)?,
    };

    Ok(ParsedTranscript { format, events })
}

pub fn detect_transcript_format(path: &Path) -> Result<TranscriptFormat, StorageError> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("jsonl") => Ok(TranscriptFormat::Jsonl),
        Some("srt") => Ok(TranscriptFormat::Srt),
        Some("vtt") => Ok(TranscriptFormat::Vtt),
        _ => Err(StorageError::Import(format!(
            "unsupported transcript format for {}",
            path.display()
        ))),
    }
}

pub fn derive_session_ended_at(
    started_at: DateTime<Utc>,
    transcript: &[TranscriptEvent],
) -> DateTime<Utc> {
    let end_ms = transcript
        .iter()
        .map(|event| event.end_ms)
        .max()
        .unwrap_or(0);
    started_at + Duration::milliseconds(end_ms as i64)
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
                source TEXT NOT NULL DEFAULT 'live-capture',
                profile_name TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00',
                artifact_dir TEXT NOT NULL,
                session_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS app_state (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            "#,
        )?;

        let columns = self.session_columns()?;
        if !columns.iter().any(|column| column == "source") {
            self.connection.execute(
                "ALTER TABLE sessions ADD COLUMN source TEXT NOT NULL DEFAULT 'live-capture'",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "profile_name") {
            self.connection.execute(
                "ALTER TABLE sessions ADD COLUMN profile_name TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "updated_at") {
            self.connection.execute(
                "ALTER TABLE sessions ADD COLUMN updated_at TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00'",
                [],
            )?;
        }

        Ok(())
    }

    pub fn upsert_session(&self, session: &MeetingSession) -> Result<(), StorageError> {
        self.upsert_session_with_timestamp(session, Utc::now())
    }

    pub fn upsert_session_with_timestamp(
        &self,
        session: &MeetingSession,
        updated_at: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        let session_json = serde_json::to_string(session)?;
        self.connection.execute(
            r#"
            INSERT INTO sessions (
                id, title, slug, started_at, ended_at, status, source, profile_name, updated_at, artifact_dir, session_json
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO UPDATE SET
              title = excluded.title,
              slug = excluded.slug,
              started_at = excluded.started_at,
              ended_at = excluded.ended_at,
              status = excluded.status,
              source = excluded.source,
              profile_name = excluded.profile_name,
              updated_at = excluded.updated_at,
              artifact_dir = excluded.artifact_dir,
              session_json = excluded.session_json
            "#,
            params![
                session.id.to_string(),
                &session.title,
                &session.slug,
                session.started_at.to_rfc3339(),
                session.ended_at.as_ref().map(|ended| ended.to_rfc3339()),
                status_key(&session.status),
                session_source_key(&session.source),
                &session.provider_profile.name,
                updated_at.to_rfc3339(),
                session.artifact_dir.display().to_string(),
                session_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<IndexedSession>, StorageError> {
        let mut statement = self.connection.prepare(
            r#"
            SELECT id, title, slug, started_at, ended_at, status, source, profile_name, updated_at, artifact_dir
            FROM sessions
            ORDER BY updated_at DESC, started_at DESC
            "#,
        )?;

        let rows = statement.query_map([], |row| {
            let started_at: String = row.get(3)?;
            let ended_at: Option<String> = row.get(4)?;
            let updated_at: String = row.get(8)?;
            Ok(IndexedSession {
                id: parse_uuid(&row.get::<_, String>(0)?, 0)?,
                title: row.get(1)?,
                slug: row.get(2)?,
                started_at: parse_rfc3339_sql(&started_at, 3)?,
                ended_at: ended_at
                    .as_deref()
                    .map(|value| parse_rfc3339_sql(value, 4))
                    .transpose()?,
                status: normalize_status_text(&row.get::<_, String>(5)?),
                source: parse_session_source_sql(&row.get::<_, String>(6)?, 6)?,
                profile_name: row.get(7)?,
                updated_at: parse_rfc3339_sql(&updated_at, 8)?,
                artifact_dir: PathBuf::from(row.get::<_, String>(9)?),
            })
        })?;

        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    pub fn save_last_used_setup(&self, setup: &SessionSetup) -> Result<(), StorageError> {
        let value_json = serde_json::to_string(setup)?;
        self.connection.execute(
            r#"
            INSERT INTO app_state (key, value_json)
            VALUES ('last_used_setup', ?1)
            ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json
            "#,
            params![value_json],
        )?;
        Ok(())
    }

    pub fn load_last_used_setup(&self) -> Result<Option<SessionSetup>, StorageError> {
        let mut statement = self
            .connection
            .prepare("SELECT value_json FROM app_state WHERE key = 'last_used_setup'")?;
        let value = statement
            .query_row([], |row| row.get::<_, String>(0))
            .optional()?;
        value
            .map(|value| serde_json::from_str(&value).map_err(StorageError::Json))
            .transpose()
    }

    fn session_columns(&self) -> Result<Vec<String>, StorageError> {
        let mut statement = self.connection.prepare("PRAGMA table_info(sessions)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;

        let mut columns = Vec::new();
        for row in rows {
            columns.push(row?);
        }
        Ok(columns)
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
    pub source: SessionSource,
    pub profile_name: String,
    pub updated_at: DateTime<Utc>,
    pub artifact_dir: PathBuf,
}

fn parse_uuid(value: &str, index: usize) -> Result<Uuid, rusqlite::Error> {
    Uuid::parse_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_rfc3339(value: &str) -> Result<DateTime<Utc>, chrono::ParseError> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

fn parse_rfc3339_sql(value: &str, index: usize) -> Result<DateTime<Utc>, rusqlite::Error> {
    parse_rfc3339(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_session_source(value: &str) -> Result<SessionSource, StorageError> {
    match normalize_status_text(value).as_str() {
        "live-capture" => Ok(SessionSource::LiveCapture),
        "imported-transcript" => Ok(SessionSource::ImportedTranscript),
        "imported-transcript-with-audio" => Ok(SessionSource::ImportedTranscriptWithAudio),
        other => Err(StorageError::Import(format!(
            "unknown session source {other}"
        ))),
    }
}

fn parse_session_source_sql(value: &str, index: usize) -> Result<SessionSource, rusqlite::Error> {
    parse_session_source(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn session_source_key(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::LiveCapture => "live-capture",
        SessionSource::ImportedTranscript => "imported-transcript",
        SessionSource::ImportedTranscriptWithAudio => "imported-transcript-with-audio",
    }
}

fn status_key(status: &meeting_domain::SessionStatus) -> String {
    match status {
        meeting_domain::SessionStatus::Draft => "draft".into(),
        meeting_domain::SessionStatus::Recording => "recording".into(),
        meeting_domain::SessionStatus::Captured => "captured".into(),
        meeting_domain::SessionStatus::Finalizing => "finalizing".into(),
        meeting_domain::SessionStatus::Finalized => "finalized".into(),
        meeting_domain::SessionStatus::Failed(reason) => format!("failed:{reason}"),
    }
}

fn normalize_status_text(value: &str) -> String {
    serde_json::from_str::<String>(value).unwrap_or_else(|_| value.to_string())
}

fn required_file_name(path: &Path) -> Result<&std::ffi::OsStr, StorageError> {
    path.file_name()
        .ok_or_else(|| StorageError::Import(format!("expected file name for {}", path.display())))
}

fn parse_canonical_jsonl(input: &str) -> Result<Vec<TranscriptEvent>, StorageError> {
    let mut events = Vec::new();
    for (index, line) in input.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)?;
        let start_ms = required_u64(&value, "start_ms")?;
        let end_ms = required_u64(&value, "end_ms")?;
        let utterance_id = value
            .get("utterance_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| generated_utterance_id(index + 1));
        let raw_text = required_string(&value, "text")?;
        let explicit_speaker = value
            .get("speaker_label")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let (speaker_label, text) = if let Some(speaker) = explicit_speaker {
            (Some(speaker), raw_text.trim().to_string())
        } else {
            extract_speaker_label(raw_text)
        };
        let source = value
            .get("source")
            .cloned()
            .and_then(|raw| serde_json::from_value::<TranscriptSource>(raw).ok())
            .unwrap_or(TranscriptSource::Imported);
        let state = value
            .get("state")
            .cloned()
            .and_then(|raw| serde_json::from_value::<TranscriptState>(raw).ok())
            .unwrap_or(TranscriptState::Final);

        events.push(TranscriptEvent {
            utterance_id,
            start_ms,
            end_ms,
            text,
            speaker_label,
            confidence: value
                .get("confidence")
                .and_then(Value::as_f64)
                .map(|value| value as f32),
            source,
            state,
        });
    }
    Ok(events)
}

fn parse_subtitle_blocks(
    input: &str,
    format: TranscriptFormat,
) -> Result<Vec<TranscriptEvent>, StorageError> {
    let normalized = input.replace("\r\n", "\n");
    let mut events = Vec::new();

    for block in normalized.split("\n\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() || trimmed == "WEBVTT" {
            continue;
        }

        let lines = trimmed.lines().collect::<Vec<_>>();
        let time_index = lines
            .iter()
            .position(|line| line.contains("-->"))
            .ok_or_else(|| StorageError::Import("subtitle cue missing time range".into()))?;
        let time_line = lines[time_index];
        let mut text_lines = lines
            .iter()
            .skip(time_index + 1)
            .copied()
            .collect::<Vec<_>>();
        if text_lines.is_empty() {
            continue;
        }

        let (start_raw, end_raw) = time_line
            .split_once("-->")
            .ok_or_else(|| StorageError::Import("invalid cue time range".into()))?;
        let start_ms = match format {
            TranscriptFormat::Srt => parse_srt_timestamp(start_raw.trim())?,
            TranscriptFormat::Vtt => parse_vtt_timestamp(start_raw.trim())?,
            TranscriptFormat::Jsonl => unreachable!(),
        };
        let end_part = end_raw
            .split_whitespace()
            .next()
            .ok_or_else(|| StorageError::Import("missing cue end time".into()))?;
        let end_ms = match format {
            TranscriptFormat::Srt => parse_srt_timestamp(end_part.trim())?,
            TranscriptFormat::Vtt => parse_vtt_timestamp(end_part.trim())?,
            TranscriptFormat::Jsonl => unreachable!(),
        };

        let text = text_lines
            .drain(..)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            continue;
        }
        let (speaker_label, normalized_text) = extract_speaker_label(text);

        events.push(TranscriptEvent {
            utterance_id: generated_utterance_id(events.len() + 1),
            start_ms,
            end_ms,
            text: normalized_text,
            speaker_label,
            confidence: None,
            source: TranscriptSource::Imported,
            state: TranscriptState::Final,
        });
    }

    if events.is_empty() {
        return Err(StorageError::Import(
            "transcript did not contain any cues".into(),
        ));
    }

    Ok(events)
}

fn generated_utterance_id(index: usize) -> String {
    format!("imported-{index:06}")
}

fn required_u64(value: &Value, field: &str) -> Result<u64, StorageError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| StorageError::Import(format!("missing {field} in transcript event")))
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, StorageError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| StorageError::Import(format!("missing {field} in transcript event")))
}

fn extract_speaker_label(text: impl AsRef<str>) -> (Option<String>, String) {
    let trimmed = text.as_ref().trim();
    if let Some((candidate, rest)) = trimmed.split_once(':') {
        let candidate = candidate.trim();
        let rest = rest.trim();
        if !candidate.is_empty()
            && !rest.is_empty()
            && candidate.chars().any(char::is_alphabetic)
            && candidate
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.'))
        {
            return (Some(candidate.to_string()), rest.to_string());
        }
    }

    (None, trimmed.to_string())
}

fn parse_srt_timestamp(input: &str) -> Result<u64, StorageError> {
    parse_timestamp(input, ',')
}

fn parse_vtt_timestamp(input: &str) -> Result<u64, StorageError> {
    parse_timestamp(input, '.')
}

fn parse_timestamp(input: &str, millis_separator: char) -> Result<u64, StorageError> {
    let (clock, millis) = input
        .split_once(millis_separator)
        .ok_or_else(|| StorageError::Import(format!("invalid timestamp {input}")))?;
    let millis = millis
        .parse::<u64>()
        .map_err(|_| StorageError::Import(format!("invalid milliseconds in {input}")))?;
    let parts = clock
        .split(':')
        .map(|part| {
            part.parse::<u64>().map_err(|_| {
                StorageError::Import(format!("invalid timestamp component in {input}"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let (hours, minutes, seconds) = match parts.as_slice() {
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        [minutes, seconds] => (0, *minutes, *seconds),
        _ => return Err(StorageError::Import(format!("invalid timestamp {input}"))),
    };

    Ok((((hours * 60 + minutes) * 60) + seconds) * 1_000 + millis)
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("toml serialization error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("toml deserialization error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),
    #[error("import error: {0}")]
    Import(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use meeting_domain::{ImportMetadata, SessionSource, TranscriptFormat};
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
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();
        let date_dir = session
            .started_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let artifacts = layout.for_session(&session);

        assert_eq!(
            artifacts.session_dir,
            PathBuf::from("/tmp/repo")
                .join(&date_dir)
                .join("weekly-sync")
        );
        assert_eq!(
            artifacts.note_path,
            PathBuf::from("/tmp/repo")
                .join(&date_dir)
                .join("weekly-sync/note.md")
        );
        assert_eq!(
            artifacts.finalizations_dir,
            PathBuf::from("/tmp/repo")
                .join(&date_dir)
                .join("weekly-sync/artifacts/finalizations")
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
        assert_eq!(sessions[0].source, SessionSource::LiveCapture);
        assert_eq!(sessions[0].profile_name, "default");
        assert_eq!(sessions[0].status, "finalized");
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
        let mut session = sample_session();
        let canonical_artifact_dir = session.artifact_dir.display().to_string();
        session.artifact_dir = temp_dir.path().join("Meetings/2026-03-16/weekly-sync");
        let isolated_artifact_dir = session.artifact_dir.display().to_string();

        let note_markdown = meeting_export_markdown::render_note(
            &session,
            &sample_insights(),
            &sample_diarized_transcript(),
        );
        let persisted = layout
            .persist_session_bundle(&session, &sample_diarized_transcript(), &note_markdown)
            .expect("bundle persists");

        assert!(persisted.session_dir.starts_with(temp_dir.path()));
        assert!(persisted.audio_dir.exists());
        assert!(persisted.artifacts_dir.exists());
        assert!(persisted.imports_dir.exists());
        assert!(persisted.finalizations_dir.exists());
        assert_eq!(
            fs::read_to_string(&persisted.note_path)
                .expect("note")
                .replace(&isolated_artifact_dir, &canonical_artifact_dir),
            read_fixture("contracts/bundle/note.md")
        );
        assert_eq!(
            fs::read_to_string(&persisted.session_path)
                .expect("session")
                .replace(&isolated_artifact_dir, &canonical_artifact_dir),
            read_fixture("contracts/bundle/session.toml")
        );
        assert_eq!(
            fs::read_to_string(&persisted.transcript_path).expect("transcript"),
            read_fixture("contracts/bundle/transcript.jsonl").trim_end()
        );
        assert!(fixture_path("contracts/bundle/note.md").exists());
    }

    #[test]
    fn parses_srt_into_imported_events() {
        let temp_dir = tempdir().expect("tempdir");
        let transcript_path = temp_dir.path().join("sample.srt");
        fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,800\nAlex: We should keep notes in markdown.\n\n2\n00:00:01,900 --> 00:00:03,700\nThat lets people run their own automations.\n",
        )
        .expect("fixture");

        let parsed = parse_transcript_file(&transcript_path).expect("parse");

        assert_eq!(parsed.format, TranscriptFormat::Srt);
        assert_eq!(parsed.events.len(), 2);
        assert_eq!(parsed.events[0].speaker_label.as_deref(), Some("Alex"));
        assert_eq!(parsed.events[0].source, TranscriptSource::Imported);
        assert_eq!(parsed.events[0].state, TranscriptState::Final);
    }

    #[test]
    fn parses_vtt_into_imported_events() {
        let temp_dir = tempdir().expect("tempdir");
        let transcript_path = temp_dir.path().join("sample.vtt");
        fs::write(
            &transcript_path,
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.800\nSam: We should keep notes in markdown.\n\n00:00:01.900 --> 00:00:03.700\nThat lets people run their own automations.\n",
        )
        .expect("fixture");

        let parsed = parse_transcript_file(&transcript_path).expect("parse");

        assert_eq!(parsed.format, TranscriptFormat::Vtt);
        assert_eq!(parsed.events[0].speaker_label.as_deref(), Some("Sam"));
        assert_eq!(parsed.events[1].speaker_label, None);
    }

    #[test]
    fn malformed_import_is_rejected() {
        let temp_dir = tempdir().expect("tempdir");
        let transcript_path = temp_dir.path().join("bad.srt");
        fs::write(&transcript_path, "not a subtitle").expect("fixture");

        let error = parse_transcript_file(&transcript_path).expect_err("must fail");
        assert!(matches!(error, StorageError::Import(_)));
    }

    #[test]
    fn copies_imported_sources_into_bundle() {
        let temp_dir = tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(temp_dir.path());
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();
        session.source = SessionSource::ImportedTranscriptWithAudio;
        session.import = Some(ImportMetadata {
            transcript_format: TranscriptFormat::Srt,
            original_transcript_file_name: "sample.srt".into(),
            original_audio_file_name: Some("audio.wav".into()),
        });

        let transcript_path = temp_dir.path().join("sample.srt");
        let audio_path = temp_dir.path().join("audio.wav");
        fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,000\nAlex: Hello\n",
        )
        .expect("transcript");
        fs::write(&audio_path, "wav").expect("audio");

        let copies = layout
            .copy_imported_sources(
                &session,
                &transcript_path,
                TranscriptFormat::Srt,
                Some(&audio_path),
            )
            .expect("copies");

        let transcript_copy = copies.original_transcript_copy.expect("transcript copy");
        let audio_copy = copies.audio_copy.expect("audio copy");
        assert!(transcript_copy.starts_with(temp_dir.path()));
        assert!(audio_copy.starts_with(temp_dir.path()));
        assert!(transcript_copy.exists());
        assert!(audio_copy.exists());
    }

    #[test]
    fn writes_and_loads_v4_bundle() {
        let temp_dir = tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(temp_dir.path());
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();

        let note_markdown = meeting_export_markdown::render_note(
            &session,
            &sample_insights(),
            &sample_diarized_transcript(),
        );
        let persisted = layout
            .persist_session_bundle(&session, &sample_diarized_transcript(), &note_markdown)
            .expect("bundle persists");
        assert!(persisted.session_dir.starts_with(temp_dir.path()));

        let loaded = layout
            .load_session_bundle(&persisted.session_dir)
            .expect("bundle loads");

        assert_eq!(loaded.session.format_version, 4);
        assert_eq!(loaded.transcript.len(), 2);
        assert!(loaded.note_markdown.contains("# Weekly Sync"));
    }

    #[test]
    fn allocate_session_dir_avoids_slug_collisions() {
        let temp_dir = tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(temp_dir.path());
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();
        let first = layout.allocate_session_dir(&session);
        fs::create_dir_all(&first).expect("first session dir");
        session.artifact_dir = PathBuf::new();

        let second = layout.allocate_session_dir(&session);
        assert_ne!(first, second);
        let expected = format!("{}-{}", session.slug, &session.id.to_string()[..8]);
        assert_eq!(
            second.file_name().and_then(|name| name.to_str()),
            Some(expected.as_str())
        );
    }

    #[test]
    fn artifact_layout_does_not_duplicate_meetings_root() {
        let layout = ArtifactLayout::new("/tmp/repo/Meetings");
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();
        let date_dir = session
            .started_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let artifacts = layout.for_session(&session);

        assert_eq!(
            artifacts.session_dir,
            PathBuf::from("/tmp/repo/Meetings")
                .join(&date_dir)
                .join("weekly-sync")
        );
    }

    #[test]
    fn app_state_round_trips_last_used_setup() {
        let temp_dir = tempdir().expect("tempdir");
        let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");

        index
            .save_last_used_setup(&meeting_domain::SessionSetup {
                transcription_profile_id: "local-whisper".into(),
                summarization_profile_id: Some("openai-summary".into()),
                diarization_profile_id: None,
                template_id: "default".into(),
                capture: meeting_domain::CapturePlan::default(),
            })
            .expect("save");

        let loaded = index.load_last_used_setup().expect("load").expect("setup");
        assert_eq!(loaded.transcription_profile_id, "local-whisper");
    }

    #[test]
    fn v1_bundle_deserializes_with_phase2_defaults() {
        let temp_dir = tempdir().expect("tempdir");
        let session_dir = temp_dir.path().join("Meetings/2026/03/16/legacy-session");
        fs::create_dir_all(session_dir.join("audio")).expect("audio");
        fs::create_dir_all(session_dir.join("artifacts")).expect("artifacts");
        fs::write(
            session_dir.join(SESSION_FILE_NAME),
            "format_version = 1\nid = \"78c0cb6f-7383-4caf-b5f4-2d26a1796f67\"\ntitle = \"Legacy\"\nslug = \"legacy-session\"\nstarted_at = \"2026-03-16T21:00:00Z\"\nended_at = \"2026-03-16T21:00:00Z\"\nparticipants = []\nartifact_dir = \"/tmp/repo/Meetings/2026/03/16/legacy-session\"\nstatus = \"finalized\"\n\n[capture]\ninclude_system_audio = true\ninclude_microphone = true\n\n[provider_profile]\nname = \"default\"\nverification = \"unchecked\"\n\n[provider_profile.transcription]\nprovider = \"open-ai\"\nmodel = \"gpt-4o-transcribe\"\n\n[provider_profile.transcription.credential.environment]\nvariable = \"OPENAI_API_KEY\"\n\n[provider_profile.summarization]\nprovider = \"anthropic\"\nmodel = \"claude-3-7-sonnet-latest\"\n\n[provider_profile.summarization.credential.environment]\nvariable = \"ANTHROPIC_API_KEY\"\n\n[provider_profile.template]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n[retention]\nretain_audio = true\nretain_provider_payloads = false\nretain_debug_artifacts = false\n",
        )
        .expect("session");
        fs::write(
            session_dir.join(TRANSCRIPT_FILE_NAME),
            "{\"utterance_id\":\"utt-1\",\"start_ms\":0,\"end_ms\":1000,\"text\":\"Hello\",\"speaker_label\":null,\"confidence\":null,\"source\":\"imported\",\"state\":\"final\"}",
        )
        .expect("transcript");
        fs::write(session_dir.join(NOTE_FILE_NAME), "# Legacy").expect("note");

        let bundle = ArtifactLayout::new(temp_dir.path())
            .load_session_bundle(&session_dir)
            .expect("bundle loads");
        assert_eq!(bundle.session.source, SessionSource::LiveCapture);
        assert_eq!(bundle.session.import, None);
    }

    #[test]
    fn legacy_v3_bundle_is_rewritten_as_v4_on_persist() {
        let temp_dir = tempdir().expect("tempdir");
        let session_dir = temp_dir.path().join("Meetings/2026/03/16/legacy-v3");
        fs::create_dir_all(session_dir.join("audio")).expect("audio");
        fs::create_dir_all(session_dir.join("artifacts")).expect("artifacts");
        fs::write(
            session_dir.join(SESSION_FILE_NAME),
            format!(
                "format_version = 3\nid = \"78c0cb6f-7383-4caf-b5f4-2d26a1796f67\"\ntitle = \"Legacy\"\nslug = \"legacy-v3\"\nstarted_at = \"2026-03-16T21:00:00Z\"\nended_at = \"2026-03-16T21:00:00Z\"\nparticipants = []\nartifact_dir = \"{}\"\nstatus = \"finalized\"\nsource = \"live-capture\"\n\n[capture]\ninclude_system_audio = true\ninclude_microphone = true\n\n[provider_profile]\nname = \"default\"\nverification = \"unchecked\"\n\n[provider_profile.transcription]\nprovider = \"open-ai\"\nmodel = \"gpt-4o-transcribe\"\n\n[provider_profile.transcription.credential.environment]\nvariable = \"OPENAI_API_KEY\"\n\n[provider_profile.summarization]\nprovider = \"anthropic\"\nmodel = \"claude-3-7-sonnet-latest\"\n\n[provider_profile.summarization.credential.environment]\nvariable = \"ANTHROPIC_API_KEY\"\n\n[provider_profile.template]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n[retention]\nretain_audio = true\nretain_provider_payloads = false\nretain_debug_artifacts = false\n",
                session_dir.display(),
            ),
        )
        .expect("session");
        fs::write(
            session_dir.join(TRANSCRIPT_FILE_NAME),
            "{\"utterance_id\":\"utt-1\",\"start_ms\":0,\"end_ms\":1000,\"text\":\"Hello\",\"speaker_label\":null,\"confidence\":null,\"source\":\"imported\",\"state\":\"final\"}",
        )
        .expect("transcript");
        fs::write(session_dir.join(NOTE_FILE_NAME), "# Legacy").expect("note");

        let layout = ArtifactLayout::new(temp_dir.path());
        let bundle = layout
            .load_session_bundle(&session_dir)
            .expect("bundle loads");
        assert_eq!(bundle.session.format_version, 3);

        layout
            .persist_session_bundle(&bundle.session, &bundle.transcript, &bundle.note_markdown)
            .expect("bundle persists");

        let rewritten = layout
            .load_session_bundle(&session_dir)
            .expect("bundle reloads");
        assert_eq!(rewritten.session.format_version, 4);
    }

    #[test]
    fn session_end_is_derived_from_last_transcript_event() {
        let started_at = Utc
            .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
            .single()
            .expect("time");

        let ended_at = derive_session_ended_at(started_at, &sample_diarized_transcript());
        assert_eq!(ended_at, started_at + Duration::milliseconds(3_700));
    }

    #[test]
    fn load_session_bundle_preserves_source_state_and_colons_in_text() {
        let temp_dir = tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(temp_dir.path());
        let mut session = sample_session();
        session.artifact_dir = PathBuf::new();
        let transcript = vec![
            TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 1_500,
                text: "Note: deploy at 10:30 sharp".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.95),
                source: TranscriptSource::PostProcessed,
                state: TranscriptState::Final,
            },
            TranscriptEvent {
                utterance_id: "utt-2".into(),
                start_ms: 1_500,
                end_ms: 3_000,
                text: "10:30 works for me".into(),
                speaker_label: None,
                confidence: None,
                source: TranscriptSource::Live,
                state: TranscriptState::Partial,
            },
        ];

        let note_markdown =
            meeting_export_markdown::render_note(&session, &sample_insights(), &transcript);
        let persisted = layout
            .persist_session_bundle(&session, &transcript, &note_markdown)
            .expect("bundle persists");
        let loaded = layout
            .load_session_bundle(&persisted.session_dir)
            .expect("bundle loads");

        assert_eq!(loaded.transcript[0].speaker_label.as_deref(), Some("Alex"));
        assert_eq!(loaded.transcript[0].text, "Note: deploy at 10:30 sharp");
        assert_eq!(loaded.transcript[0].source, TranscriptSource::PostProcessed);
        assert_eq!(loaded.transcript[0].state, TranscriptState::Final);

        assert_eq!(loaded.transcript[1].speaker_label, None);
        assert_eq!(loaded.transcript[1].text, "10:30 works for me");
        assert_eq!(loaded.transcript[1].source, TranscriptSource::Live);
        assert_eq!(loaded.transcript[1].state, TranscriptState::Partial);
    }
}
