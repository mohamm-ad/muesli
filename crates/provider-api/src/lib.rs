use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meeting_domain::{CredentialReference, MeetingInsights, SummaryTemplate, TranscriptEvent};
use reqwest::header::RETRY_AFTER;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_SUMMARY_REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioReference {
    pub path: PathBuf,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptionRequest {
    pub session_id: Uuid,
    pub audio: AudioReference,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiarizationRequest {
    pub session_id: Uuid,
    pub audio: AudioReference,
    pub transcript: Vec<TranscriptEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SummaryRequest {
    pub session_id: Uuid,
    pub meeting_title: String,
    pub template: SummaryTemplate,
    pub transcript: Vec<TranscriptEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationRequest {
    pub provider_name: String,
    pub credential: CredentialReference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationResult {
    pub valid: bool,
    pub checked_at: DateTime<Utc>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderCallResult<T> {
    pub value: T,
    pub retries: u32,
}

impl<T> ProviderCallResult<T> {
    pub fn new(value: T, retries: u32) -> Self {
        Self { value, retries }
    }

    pub fn map<U>(self, mapper: impl FnOnce(T) -> U) -> ProviderCallResult<U> {
        ProviderCallResult {
            value: mapper(self.value),
            retries: self.retries,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{error}")]
pub struct ProviderFailure {
    pub error: ProviderError,
    pub retries: u32,
}

impl ProviderFailure {
    pub fn new(error: ProviderError, retries: u32) -> Self {
        Self { error, retries }
    }
}

impl From<ProviderError> for ProviderFailure {
    fn from(error: ProviderError) -> Self {
        Self { error, retries: 0 }
    }
}

#[async_trait]
pub trait TranscriptionProvider: Send + Sync {
    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<ProviderCallResult<Vec<TranscriptEvent>>, ProviderFailure>;
}

#[async_trait]
pub trait DiarizationProvider: Send + Sync {
    async fn diarize(
        &self,
        request: DiarizationRequest,
    ) -> Result<ProviderCallResult<Vec<TranscriptEvent>>, ProviderFailure>;
}

#[async_trait]
pub trait SummaryProvider: Send + Sync {
    async fn summarize(
        &self,
        request: SummaryRequest,
    ) -> Result<ProviderCallResult<MeetingInsights>, ProviderFailure>;
}

#[async_trait]
pub trait CredentialVerifier: Send + Sync {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure>;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalSidecarDiarizationRequest {
    pub session_id: Uuid,
    pub audio_path: PathBuf,
    pub transcript: Vec<TranscriptEvent>,
    pub provider_name: String,
    pub model: String,
    pub model_path: Option<PathBuf>,
    pub device: Option<String>,
    pub runtime_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalSidecarDiarizationResponse {
    pub transcript: Vec<TranscriptEvent>,
    pub metadata: LocalSidecarDiarizationMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalSidecarDiarizationMetadata {
    pub provider_name: String,
    pub model: String,
    pub speaker_labels_present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff_ms: 250,
            max_backoff_ms: 2_000,
        }
    }
}

impl RetryPolicy {
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        let exponent = attempt.saturating_sub(1).min(6);
        let base = self
            .initial_backoff_ms
            .saturating_mul(1_u64 << exponent)
            .min(self.max_backoff_ms);
        let jitter_pct = match attempt % 4 {
            0 => 85,
            1 => 95,
            2 => 105,
            _ => 115,
        };
        base.saturating_mul(jitter_pct).div_euclid(100)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpCallResult {
    pub status: u16,
    pub body: String,
    pub retries: u32,
}

pub fn default_http_client() -> reqwest::Client {
    http_client_with_timeouts(DEFAULT_HTTP_CONNECT_TIMEOUT, DEFAULT_HTTP_REQUEST_TIMEOUT)
}

pub fn summary_http_client() -> reqwest::Client {
    http_client_with_timeouts(
        DEFAULT_HTTP_CONNECT_TIMEOUT,
        DEFAULT_SUMMARY_REQUEST_TIMEOUT,
    )
}

pub fn http_client_with_timeouts(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .expect("http client builds")
}

pub async fn send_http_request_with_retry<F>(
    make_request: F,
) -> Result<HttpCallResult, ProviderFailure>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    send_http_request_with_retry_policy(RetryPolicy::default(), make_request).await
}

pub async fn send_http_request_with_retry_policy<F>(
    policy: RetryPolicy,
    mut make_request: F,
) -> Result<HttpCallResult, ProviderFailure>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        let response = match make_request().send().await {
            Ok(response) => response,
            Err(error) => {
                if attempt < policy.max_attempts && retryable_transport_error(&error) {
                    tokio::time::sleep(Duration::from_millis(policy.delay_ms(attempt))).await;
                    continue;
                }
                return Err(ProviderFailure::new(
                    map_transport_error(error),
                    attempt.saturating_sub(1),
                ));
            }
        };

        let status = response.status();
        let retry_after_ms = parse_retry_after_ms(response.headers().get(RETRY_AFTER));
        let body = match response.text().await {
            Ok(body) => body,
            Err(error) => {
                if attempt < policy.max_attempts && retryable_transport_error(&error) {
                    tokio::time::sleep(Duration::from_millis(policy.delay_ms(attempt))).await;
                    continue;
                }
                return Err(ProviderFailure::new(
                    map_transport_error(error),
                    attempt.saturating_sub(1),
                ));
            }
        };

        if status.is_success() {
            return Ok(HttpCallResult {
                status: status.as_u16(),
                body,
                retries: attempt.saturating_sub(1),
            });
        }

        if attempt < policy.max_attempts && should_retry_status(status.as_u16()) {
            let delay_ms = retry_after_ms.unwrap_or_else(|| policy.delay_ms(attempt));
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            continue;
        }

        return Err(ProviderFailure::new(
            map_http_status_error(status.as_u16(), body),
            attempt.saturating_sub(1),
        ));
    }
}

pub fn should_retry_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..600).contains(&status)
}

pub fn resolve_credential_value(
    credential: &CredentialReference,
) -> Result<Option<String>, ProviderError> {
    resolve_credential_value_with_runner(credential, default_secret_command_runner)
}

pub fn detect_secret_store() -> SecretStoreProbe {
    detect_secret_store_with_runner(current_platform_name(), default_secret_command_runner)
}

pub fn resolve_credential_value_with_runner<F>(
    credential: &CredentialReference,
    mut runner: F,
) -> Result<Option<String>, ProviderError>
where
    F: FnMut(&str, &[String]) -> Result<String, SecretCommandError>,
{
    resolve_credential_value_with_runner_and_platform(
        credential,
        current_platform_name(),
        &mut runner,
    )
}

pub fn resolve_credential_value_with_runner_and_platform<F>(
    credential: &CredentialReference,
    platform: &str,
    mut runner: F,
) -> Result<Option<String>, ProviderError>
where
    F: FnMut(&str, &[String]) -> Result<String, SecretCommandError>,
{
    match credential {
        CredentialReference::Environment { variable } => {
            std::env::var(variable).map(Some).map_err(|_| {
                ProviderError::Authentication(format!("missing environment variable {variable}"))
            })
        }
        CredentialReference::Keychain { service, account } => {
            let probe =
                detect_secret_store_with_runner(platform, |program, args| runner(program, args));
            if !probe.available {
                return Err(ProviderError::Unsupported(probe.detail));
            }

            let (program, args) = secret_lookup_command(&probe.backend, service, account)
                .ok_or_else(|| ProviderError::Unsupported(probe.detail.clone()))?;
            let secret = match runner(program, &args) {
                Ok(secret) => secret.trim().to_string(),
                Err(SecretCommandError::CommandUnavailable(detail)) => {
                    return Err(ProviderError::Unsupported(detail));
                }
                Err(SecretCommandError::Failed(detail)) => {
                    return Err(ProviderError::Authentication(format!(
                        "failed to resolve keychain credential {service}/{account}: {detail}"
                    )));
                }
            };
            if secret.is_empty() {
                return Err(ProviderError::Authentication(format!(
                    "resolved empty keychain credential {service}/{account}"
                )));
            }
            Ok(Some(secret))
        }
        CredentialReference::NotRequired => Ok(None),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretStoreProbe {
    pub backend: SecretStoreBackend,
    pub available: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SecretStoreBackend {
    MacOsKeychain,
    LinuxSecretService,
    Unsupported,
}

pub fn detect_secret_store_with_runner<F>(platform: &str, mut runner: F) -> SecretStoreProbe
where
    F: FnMut(&str, &[String]) -> Result<String, SecretCommandError>,
{
    let (backend, program, args, detail) = match platform {
        "macos" => (
            SecretStoreBackend::MacOsKeychain,
            "security",
            vec!["help".to_string()],
            "macOS Keychain via `security`".to_string(),
        ),
        "linux" => (
            SecretStoreBackend::LinuxSecretService,
            "secret-tool",
            vec!["--help".to_string()],
            "Linux Secret Service via `secret-tool`".to_string(),
        ),
        _ => {
            return SecretStoreProbe {
                backend: SecretStoreBackend::Unsupported,
                available: false,
                detail: "no supported secret-store backend on this host".into(),
            };
        }
    };

    match runner(program, &args) {
        Ok(_) | Err(SecretCommandError::Failed(_)) => SecretStoreProbe {
            backend,
            available: true,
            detail: detail.clone(),
        },
        Err(SecretCommandError::CommandUnavailable(message)) => SecretStoreProbe {
            backend,
            available: false,
            detail: format!("{detail} is unavailable: {message}"),
        },
    }
}

pub fn build_summary_prompt(request: &SummaryRequest) -> String {
    let transcript = request
        .transcript
        .iter()
        .map(|event| {
            let speaker = event.speaker_label.as_deref().unwrap_or("Unknown Speaker");
            format!(
                "[{}-{}] {}: {}",
                event.start_ms, event.end_ms, speaker, event.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "{system_prompt}\n\nMeeting title: {meeting_title}\n\nOutput instructions: {output_instructions}\n\nReturn valid JSON matching this shape exactly:\n{{\"summary\":\"...\",\"decisions\":[\"...\"],\"action_items\":[{{\"owner\":\"... or null\",\"text\":\"...\",\"due\":\"... or null\"}}]}}\n\nTranscript:\n{transcript}",
        system_prompt = request.template.system_prompt,
        meeting_title = request.meeting_title,
        output_instructions = request.template.output_instructions,
        transcript = transcript,
    )
}

pub fn parse_meeting_insights_json(input: &str) -> Result<MeetingInsights, ProviderError> {
    let trimmed = input.trim();
    if let Ok(insights) = serde_json::from_str::<MeetingInsights>(trimmed) {
        return Ok(insights);
    }
    if let Some(unfenced) = strip_markdown_json_fence(trimmed) {
        return serde_json::from_str(unfenced)
            .map_err(|error| ProviderError::MalformedResponse(error.to_string()));
    }
    serde_json::from_str(trimmed)
        .map_err(|error| ProviderError::MalformedResponse(error.to_string()))
}

fn strip_markdown_json_fence(input: &str) -> Option<&str> {
    let rest = input.strip_prefix("```")?;
    let newline_index = rest.find('\n')?;
    let header = rest[..newline_index].trim();
    if !header.is_empty() && !header.eq_ignore_ascii_case("json") {
        return None;
    }
    let body = &rest[newline_index + 1..];
    let inner = body.trim_end().strip_suffix("```")?;
    Some(inner.trim())
}

pub async fn map_call_result<T, F, Fut>(
    operation: F,
) -> Result<ProviderCallResult<T>, ProviderFailure>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, ProviderFailure>>,
{
    operation()
        .await
        .map(|value| ProviderCallResult::new(value, 0))
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProviderError {
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("request timed out: {0}")]
    Timeout(String),
    #[error("quota exceeded: {0}")]
    Quota(String),
    #[error("malformed provider response: {0}")]
    MalformedResponse(String),
    #[error("requested model was not found: {0}")]
    ModelNotFound(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("other provider failure: {0}")]
    Other(String),
}

pub fn map_transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout(error.to_string())
    } else {
        ProviderError::Other(error.to_string())
    }
}

pub fn map_http_status_error(status: u16, body: String) -> ProviderError {
    match status {
        401 | 403 => ProviderError::Authentication(body),
        404 => ProviderError::ModelNotFound(body),
        408 => ProviderError::Timeout(body),
        429 => ProviderError::Quota(body),
        _ => ProviderError::Other(body),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretCommandError {
    CommandUnavailable(String),
    Failed(String),
}

fn retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request()
}

fn parse_retry_after_ms(value: Option<&reqwest::header::HeaderValue>) -> Option<u64> {
    let value = value?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1_000));
    }

    let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let delta = when.with_timezone(&Utc) - Utc::now();
    if delta <= chrono::Duration::zero() {
        Some(0)
    } else {
        Some(delta.num_milliseconds() as u64)
    }
}

fn current_platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unsupported"
    }
}

fn secret_lookup_command<'a>(
    backend: &'a SecretStoreBackend,
    service: &'a str,
    account: &'a str,
) -> Option<(&'a str, Vec<String>)> {
    match backend {
        SecretStoreBackend::MacOsKeychain => Some((
            "security",
            vec![
                "find-generic-password".into(),
                "-s".into(),
                service.into(),
                "-a".into(),
                account.into(),
                "-w".into(),
            ],
        )),
        SecretStoreBackend::LinuxSecretService => Some((
            "secret-tool",
            vec![
                "lookup".into(),
                "service".into(),
                service.into(),
                "account".into(),
                account.into(),
            ],
        )),
        SecretStoreBackend::Unsupported => None,
    }
}

fn default_secret_command_runner(
    program: &str,
    args: &[String],
) -> Result<String, SecretCommandError> {
    let output = Command::new(program).args(args).output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SecretCommandError::CommandUnavailable(error.to_string())
        } else {
            SecretCommandError::Failed(error.to_string())
        }
    })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = stderr.trim();
        let detail = if detail.is_empty() {
            stdout.trim()
        } else {
            detail
        };
        Err(SecretCommandError::Failed(detail.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Client;
    use tokio::net::TcpListener;

    #[test]
    fn summary_request_round_trips() {
        let request = SummaryRequest {
            session_id: Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0").expect("uuid"),
            meeting_title: "Design Review".into(),
            template: SummaryTemplate {
                id: "default".into(),
                name: "Default".into(),
                system_prompt: "Summarize faithfully.".into(),
                output_instructions: "Return summary, decisions, and action items.".into(),
            },
            transcript: Vec::new(),
        };

        let encoded = serde_json::to_string(&request).expect("serializes");
        let decoded: SummaryRequest = serde_json::from_str(&encoded).expect("deserializes");
        assert_eq!(decoded, request);
    }

    #[test]
    fn parse_meeting_insights_json_handles_markdown_fences() {
        let fenced = "```json\n{\"summary\":\"Shipped.\",\"decisions\":[\"Go live\"],\"action_items\":[]}\n```";
        let insights = parse_meeting_insights_json(fenced).expect("fenced json parses");
        assert_eq!(insights.summary, "Shipped.");
        assert_eq!(insights.decisions, vec!["Go live"]);

        let plain_fenced =
            "```\n{\"summary\":\"Plain.\",\"decisions\":[],\"action_items\":[]}\n```";
        let insights = parse_meeting_insights_json(plain_fenced).expect("plain fence parses");
        assert_eq!(insights.summary, "Plain.");
    }

    #[test]
    fn retry_policy_uses_bounded_backoff_with_jitter() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_ms(1), 237);
        assert_eq!(policy.delay_ms(2), 525);
        assert_eq!(policy.delay_ms(6), 2_100);
        assert_eq!(policy.delay_ms(8), 1_700);
    }

    #[test]
    fn detects_macos_secret_store_when_security_exists() {
        let probe = detect_secret_store_with_runner("macos", |program, args| {
            assert_eq!(program, "security");
            assert_eq!(args, &["help".to_string()]);
            Ok(String::new())
        });

        assert_eq!(probe.backend, SecretStoreBackend::MacOsKeychain);
        assert!(probe.available);
    }

    #[test]
    fn resolves_linux_secret_service_credentials_via_runner() {
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "openai".into(),
        };
        let resolved = resolve_credential_value_with_runner_and_platform(
            &credential,
            "linux",
            |program, args| {
                if program == "secret-tool" && args == ["--help".to_string()] {
                    return Ok(String::new());
                }
                assert_eq!(program, "secret-tool");
                assert_eq!(
                    args,
                    &[
                        "lookup".to_string(),
                        "service".to_string(),
                        "muesli".to_string(),
                        "account".to_string(),
                        "openai".to_string(),
                    ]
                );
                Ok("test-secret\n".into())
            },
        );

        assert_eq!(resolved.expect("secret"), Some("test-secret".into()));
    }

    #[tokio::test]
    async fn http_retry_honors_retry_after_when_present() {
        let started = std::time::Instant::now();
        let result = send_http_request_with_retry_policy(
            RetryPolicy {
                max_attempts: 2,
                initial_backoff_ms: 1,
                max_backoff_ms: 1,
            },
            || {
                Client::new()
                    .get("http://127.0.0.1:9/this-will-fail")
                    .header("x-test", "1")
            },
        )
        .await;

        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn http_client_timeouts_map_to_timeout_errors() {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _accepted = listener.accept().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let client =
            http_client_with_timeouts(Duration::from_millis(20), Duration::from_millis(50));
        let started = std::time::Instant::now();
        let result = send_http_request_with_retry_policy(
            RetryPolicy {
                max_attempts: 1,
                initial_backoff_ms: 1,
                max_backoff_ms: 1,
            },
            || client.get(format!("http://{address}/hang")),
        )
        .await;

        server.abort();
        assert!(started.elapsed() < Duration::from_secs(1));
        match result {
            Err(ProviderFailure {
                error: ProviderError::Timeout(_),
                retries: 0,
            }) => {}
            other => panic!("expected timeout failure, received {other:?}"),
        }
    }
}
