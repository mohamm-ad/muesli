use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use meeting_domain::{
    ActionItem, CredentialReference, FinalizationMetadata, FinalizationStepMetadata,
    FinalizationStepOutcome, ImportMetadata, MeetingInsights, MeetingSession, ProviderKind,
    ProviderProfile, ProviderSelection, SessionSource, SummaryTemplate, TranscriptEvent,
    TranscriptFormat, TranscriptSource, TranscriptState, VerificationStatus,
};
use meeting_provider_api::{
    DiarizationProvider, DiarizationRequest, ProviderCallResult, ProviderError, ProviderFailure,
    SummaryProvider, SummaryRequest, TranscriptionProvider, TranscriptionRequest,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

pub fn sample_template() -> SummaryTemplate {
    SummaryTemplate {
        id: "default".into(),
        name: "Default".into(),
        system_prompt: "Summarize faithfully.".into(),
        output_instructions: "Return summary, decisions, and action items.".into(),
    }
}

pub fn fixed_session_id() -> Uuid {
    Uuid::parse_str("78c0cb6f-7383-4caf-b5f4-2d26a1796f67").expect("valid uuid")
}

pub fn sample_provider_profile() -> ProviderProfile {
    ProviderProfile {
        name: "default".into(),
        transcription: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: "gpt-4o-transcribe".into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
            language: None,
            runtime: None,
        },
        diarization: Some(ProviderSelection {
            provider: ProviderKind::Deepgram,
            model: "nova-3".into(),
            credential: CredentialReference::Environment {
                variable: "DEEPGRAM_API_KEY".into(),
            },
            language: None,
            runtime: None,
        }),
        summarization: Some(ProviderSelection {
            provider: ProviderKind::Anthropic,
            model: "claude-3-7-sonnet-latest".into(),
            credential: CredentialReference::Environment {
                variable: "ANTHROPIC_API_KEY".into(),
            },
            language: None,
            runtime: None,
        }),
        template: sample_template(),
        verification: VerificationStatus::Unchecked,
    }
}

pub fn sample_draft_session() -> MeetingSession {
    let started_at = Utc
        .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
        .single()
        .expect("timestamp");
    let mut session = MeetingSession::new(
        "Weekly Sync",
        "weekly-sync",
        started_at,
        PathBuf::new(),
        sample_provider_profile(),
    );
    session.id = fixed_session_id();
    session
}

pub fn sample_session() -> MeetingSession {
    let started_at = Utc
        .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
        .single()
        .expect("timestamp");
    let mut session = sample_draft_session();
    session.start_recording().expect("recording");
    session
        .stop_recording(started_at + chrono::Duration::minutes(30))
        .expect("stopped");
    session
}

pub fn sample_finalized_session() -> MeetingSession {
    let mut session = sample_session();
    session.begin_finalization().expect("finalizing");
    session.mark_finalized().expect("finalized");
    session.finalization = FinalizationMetadata {
        diarization: FinalizationStepMetadata {
            outcome: FinalizationStepOutcome::Applied,
            retries: 0,
            detail: Some("speaker labels applied".into()),
        },
        summarization: FinalizationStepMetadata {
            outcome: FinalizationStepOutcome::Applied,
            retries: 0,
            detail: None,
        },
    };
    session.artifact_dir = PathBuf::from("/tmp/repo/Meetings/2026-03-16/weekly-sync");
    session
}

pub fn sample_imported_session() -> MeetingSession {
    let mut session = sample_finalized_session();
    session.source = SessionSource::ImportedTranscriptWithAudio;
    session.import = Some(ImportMetadata {
        transcript_format: TranscriptFormat::Srt,
        original_transcript_file_name: "sample.srt".into(),
        original_audio_file_name: Some("audio.wav".into()),
    });
    session
}

pub fn sample_transcript() -> Vec<TranscriptEvent> {
    vec![
        TranscriptEvent {
            utterance_id: "utt-1".into(),
            start_ms: 0,
            end_ms: 1_800,
            text: "We should keep notes in markdown.".into(),
            speaker_label: None,
            confidence: Some(0.94),
            source: TranscriptSource::Live,
            state: TranscriptState::Final,
        },
        TranscriptEvent {
            utterance_id: "utt-2".into(),
            start_ms: 1_900,
            end_ms: 3_700,
            text: "That lets people run their own automations.".into(),
            speaker_label: None,
            confidence: Some(0.93),
            source: TranscriptSource::Live,
            state: TranscriptState::Final,
        },
    ]
}

pub fn sample_diarized_transcript() -> Vec<TranscriptEvent> {
    vec![
        TranscriptEvent {
            speaker_label: Some("Alex".into()),
            source: TranscriptSource::PostProcessed,
            ..sample_transcript()[0].clone()
        },
        TranscriptEvent {
            speaker_label: Some("Sam".into()),
            source: TranscriptSource::PostProcessed,
            ..sample_transcript()[1].clone()
        },
    ]
}

pub fn sample_insights() -> MeetingInsights {
    MeetingInsights {
        summary: "The team aligned on filesystem-first meeting notes.".into(),
        decisions: vec![
            "Ship a daemon plus TUI architecture.".into(),
            "Favor post-call diarization for final quality.".into(),
        ],
        action_items: vec![ActionItem {
            owner: Some("Alex".into()),
            text: "Prototype provider verification flows.".into(),
            due: Some("2026-03-20".into()),
        }],
    }
}

pub fn fixture_path(relative: impl AsRef<Path>) -> PathBuf {
    workspace_root().join("fixtures").join(relative)
}

pub fn read_fixture(relative: impl AsRef<Path>) -> String {
    std::fs::read_to_string(fixture_path(relative)).expect("fixture should exist")
}

fn workspace_root() -> PathBuf {
    let manifest_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    if manifest_candidate.join("fixtures").exists() {
        return manifest_candidate;
    }

    if let Ok(current_dir) = std::env::current_dir() {
        if current_dir.join("fixtures").exists() {
            return current_dir;
        }
    }

    if let Ok(current_exe) = std::env::current_exe() {
        for ancestor in current_exe.ancestors() {
            if ancestor.join("fixtures").exists() {
                return ancestor.to_path_buf();
            }
        }
    }

    manifest_candidate
}

pub struct FakeSecretStoreCommandGuard {
    old_path: Option<OsString>,
    bin_dir: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

pub fn install_fake_secret_store_command(secret: &str) -> FakeSecretStoreCommandGuard {
    let lock = secret_store_path_lock()
        .lock()
        .expect("secret store path lock");
    let bin_dir = std::env::temp_dir().join(format!("meeting-secret-store-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&bin_dir).expect("secret store bin dir");

    let command_name = if cfg!(target_os = "macos") {
        "security"
    } else if cfg!(target_os = "linux") {
        "secret-tool"
    } else {
        panic!("unsupported host for fake secret store command");
    };
    let script_path = bin_dir.join(command_name);
    let escaped_secret = secret.replace('\'', "'\"'\"'");
    std::fs::write(
        &script_path,
        format!("#!/bin/sh\nprintf '%s\\n' '{escaped_secret}'\n"),
    )
    .expect("secret store script");
    let mut permissions = std::fs::metadata(&script_path)
        .expect("script metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script_path, permissions).expect("script chmod");

    let old_path = std::env::var_os("PATH");
    let new_path = std::env::join_paths(
        std::iter::once(bin_dir.clone()).chain(
            old_path
                .as_ref()
                .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
                .unwrap_or_default(),
        ),
    )
    .expect("joined path");
    std::env::set_var("PATH", new_path);

    FakeSecretStoreCommandGuard {
        old_path,
        bin_dir,
        _lock: lock,
    }
}

impl Drop for FakeSecretStoreCommandGuard {
    fn drop(&mut self) {
        match &self.old_path {
            Some(old_path) => std::env::set_var("PATH", old_path),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(&self.bin_dir);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl MockHttpResponse {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.into(),
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: body.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedHttpRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

#[derive(Debug)]
pub struct MockHttpServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedHttpRequest>>>,
}

impl MockHttpServer {
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn requests(&self) -> Vec<CapturedHttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

pub async fn spawn_mock_http_server(responses: Vec<MockHttpResponse>) -> MockHttpServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock server listener");
    let address = listener.local_addr().expect("listener address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let shared_requests = Arc::clone(&requests);

    tokio::spawn(async move {
        for response in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };

            let Ok(request) = read_http_request(&mut stream).await else {
                break;
            };
            shared_requests.lock().expect("requests lock").push(request);

            let reply = format_http_response(&response);
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    MockHttpServer {
        base_url: format!("http://{}", address),
        requests,
    }
}

pub async fn loopback_http_available() -> bool {
    TcpListener::bind("127.0.0.1:0").await.is_ok()
}

fn secret_store_path_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Result<CapturedHttpRequest, std::io::Error> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];

    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);

        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
    };

    let headers_raw = &buffer[..header_end];
    let mut body_bytes = buffer[header_end + 4..].to_vec();
    let headers_text = String::from_utf8(headers_raw.to_vec())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    let mut lines = headers_text.split("\r\n");
    let request_line = lines.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request line")
    })?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing method"))?
        .to_string();
    let path = request_parts
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing path"))?
        .to_string();

    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while body_bytes.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..read]);
    }
    body_bytes.truncate(content_length);

    let body = String::from_utf8(body_bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;

    Ok(CapturedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn format_http_response(response: &MockHttpResponse) -> String {
    let status_text = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Mock Response",
    };
    let mut encoded = format!(
        "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
        response.status,
        status_text,
        response.body.len()
    );
    for (name, value) in &response.headers {
        encoded.push_str(&format!("{name}: {value}\r\n"));
    }
    encoded.push_str("\r\n");
    encoded.push_str(&response.body);
    encoded
}

#[derive(Debug, Clone)]
pub struct MockTranscriptionProvider {
    transcript: Vec<TranscriptEvent>,
    requests: Arc<Mutex<Vec<TranscriptionRequest>>>,
}

impl MockTranscriptionProvider {
    pub fn new(transcript: Vec<TranscriptEvent>) -> Self {
        Self {
            transcript,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn requests(&self) -> Vec<TranscriptionRequest> {
        self.requests.lock().expect("request log").clone()
    }
}

#[async_trait]
impl TranscriptionProvider for MockTranscriptionProvider {
    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<ProviderCallResult<Vec<TranscriptEvent>>, ProviderFailure> {
        self.requests.lock().expect("request log").push(request);
        Ok(ProviderCallResult::new(self.transcript.clone(), 0))
    }
}

#[derive(Debug, Clone)]
pub struct MockDiarizationProvider {
    transcript: Vec<TranscriptEvent>,
}

impl MockDiarizationProvider {
    pub fn new(transcript: Vec<TranscriptEvent>) -> Self {
        Self { transcript }
    }
}

#[async_trait]
impl DiarizationProvider for MockDiarizationProvider {
    async fn diarize(
        &self,
        _request: DiarizationRequest,
    ) -> Result<ProviderCallResult<Vec<TranscriptEvent>>, ProviderFailure> {
        Ok(ProviderCallResult::new(self.transcript.clone(), 0))
    }
}

#[derive(Debug, Clone)]
pub struct MockSummaryProvider {
    insights: MeetingInsights,
}

impl MockSummaryProvider {
    pub fn new(insights: MeetingInsights) -> Self {
        Self { insights }
    }
}

#[async_trait]
impl SummaryProvider for MockSummaryProvider {
    async fn summarize(
        &self,
        _request: SummaryRequest,
    ) -> Result<ProviderCallResult<MeetingInsights>, ProviderFailure> {
        Ok(ProviderCallResult::new(self.insights.clone(), 0))
    }
}

#[derive(Debug, Clone)]
pub struct FailingSummaryProvider {
    error: ProviderError,
}

impl FailingSummaryProvider {
    pub fn new(error: ProviderError) -> Self {
        Self { error }
    }
}

#[async_trait]
impl SummaryProvider for FailingSummaryProvider {
    async fn summarize(
        &self,
        _request: SummaryRequest,
    ) -> Result<ProviderCallResult<MeetingInsights>, ProviderFailure> {
        Err(ProviderFailure::new(self.error.clone(), 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_session_is_ready_for_finalization() {
        assert_eq!(
            sample_session().status,
            meeting_domain::SessionStatus::Captured
        );
    }

    #[test]
    fn draft_session_starts_in_draft_state() {
        assert_eq!(
            sample_draft_session().status,
            meeting_domain::SessionStatus::Draft
        );
    }
}
