use async_trait::async_trait;
use meeting_domain::{
    CredentialReference, ProviderKind, ProviderSelection, TranscriptEvent, TranscriptSource,
    TranscriptState,
};
use meeting_provider_api::{
    default_http_client, http_client_with_timeouts, resolve_credential_value,
    send_http_request_with_retry, CredentialVerifier, DiarizationProvider, DiarizationRequest,
    ProviderCallResult, ProviderError, ProviderFailure, VerificationRequest, VerificationResult,
    DEFAULT_HTTP_CONNECT_TIMEOUT,
};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://api.deepgram.com/v1";
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "nova-3";
pub const DEFAULT_DIARIZATION_MODEL: &str = "nova-3";
const DEEPGRAM_DIARIZATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub fn transcription_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Deepgram,
        model: DEFAULT_TRANSCRIPTION_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "DEEPGRAM_API_KEY".into(),
        },
        language: None,
        runtime: None,
    }
}

pub fn diarization_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Deepgram,
        model: DEFAULT_DIARIZATION_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "DEEPGRAM_API_KEY".into(),
        },
        language: None,
        runtime: None,
    }
}

#[derive(Debug, Clone)]
pub struct DeepgramDiarizationProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    credential: CredentialReference,
    language: Option<String>,
}

impl DeepgramDiarizationProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        credential: CredentialReference,
    ) -> Self {
        Self {
            client: http_client_with_timeouts(
                DEFAULT_HTTP_CONNECT_TIMEOUT,
                DEEPGRAM_DIARIZATION_REQUEST_TIMEOUT,
            ),
            base_url: base_url.into(),
            model: model.into(),
            credential,
            language: None,
        }
    }

    pub fn official(model: impl Into<String>, credential: CredentialReference) -> Self {
        Self::new(DEFAULT_BASE_URL, model, credential)
    }

    pub fn with_language(mut self, language: Option<String>) -> Self {
        self.language = language
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self
    }
}

#[async_trait]
impl DiarizationProvider for DeepgramDiarizationProvider {
    async fn diarize(
        &self,
        request: DiarizationRequest,
    ) -> Result<ProviderCallResult<Vec<TranscriptEvent>>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Deepgram API key is required".into(),
            ))
        })?;
        let audio = std::fs::read(&request.audio.path).map_err(|error| {
            ProviderFailure::from(ProviderError::Other(format!(
                "failed to read audio for diarization: {error}"
            )))
        })?;
        let content_type = infer_content_type(&request.audio.path);
        let mut query = vec![
            ("model", self.model.as_str()),
            ("diarize", "true"),
            ("utterances", "true"),
            ("punctuate", "true"),
            ("smart_format", "true"),
        ];
        if let Some(language) = self.language.as_deref() {
            if language.eq_ignore_ascii_case("auto") {
                query.push(("detect_language", "true"));
            } else {
                query.push(("language", language));
            }
        }

        let response = send_http_request_with_retry(|| {
            self.client
                .post(format!("{}/listen", self.base_url.trim_end_matches('/')))
                .query(&query)
                .header("Authorization", format!("Token {api_key}"))
                .header("Content-Type", content_type)
                .body(audio.clone())
        })
        .await?;

        let value: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
            ProviderFailure::new(
                ProviderError::MalformedResponse(error.to_string()),
                response.retries,
            )
        })?;
        let utterances = value
            .get("results")
            .and_then(|results| results.get("utterances"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                ProviderFailure::new(
                    ProviderError::MalformedResponse("missing Deepgram utterances".into()),
                    response.retries,
                )
            })?;

        let transcript = utterances
            .iter()
            .enumerate()
            .map(|(index, utterance)| map_utterance(index, utterance))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| ProviderFailure::new(error, response.retries))?;

        Ok(ProviderCallResult::new(transcript, response.retries))
    }
}

#[derive(Debug, Clone)]
pub struct DeepgramCredentialVerifier {
    client: reqwest::Client,
    base_url: String,
    credential: CredentialReference,
}

impl DeepgramCredentialVerifier {
    pub fn new(base_url: impl Into<String>, credential: CredentialReference) -> Self {
        Self {
            client: default_http_client(),
            base_url: base_url.into(),
            credential,
        }
    }

    pub fn official(credential: CredentialReference) -> Self {
        Self::new(DEFAULT_BASE_URL, credential)
    }
}

#[async_trait]
impl CredentialVerifier for DeepgramCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Deepgram API key is required".into(),
            ))
        })?;

        let response = send_http_request_with_retry(|| {
            self.client
                .get(format!("{}/projects", self.base_url.trim_end_matches('/')))
                .header("Authorization", format!("Token {api_key}"))
        })
        .await?;

        Ok(ProviderCallResult::new(
            VerificationResult {
                valid: true,
                checked_at: chrono::Utc::now(),
                detail: format!("validated {} credentials", request.provider_name),
            },
            response.retries,
        ))
    }
}

fn infer_content_type(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        _ => "application/octet-stream",
    }
}

fn map_utterance(
    index: usize,
    utterance: &serde_json::Value,
) -> Result<TranscriptEvent, ProviderError> {
    let start = utterance
        .get("start")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| {
            ProviderError::MalformedResponse("missing Deepgram utterance start".into())
        })?;
    let end = utterance
        .get("end")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| ProviderError::MalformedResponse("missing Deepgram utterance end".into()))?;
    let text = utterance
        .get("transcript")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ProviderError::MalformedResponse("missing Deepgram utterance transcript".into())
        })?;
    let speaker = utterance
        .get("speaker")
        .and_then(serde_json::Value::as_u64)
        .map(|speaker| format!("Speaker {speaker}"));
    let confidence = utterance
        .get("confidence")
        .and_then(serde_json::Value::as_f64)
        .map(|value| value as f32);

    Ok(TranscriptEvent {
        utterance_id: format!("deepgram-utt-{index}"),
        start_ms: seconds_to_ms(start),
        end_ms: seconds_to_ms(end),
        text: text.to_string(),
        speaker_label: speaker,
        confidence,
        source: TranscriptSource::PostProcessed,
        state: TranscriptState::Final,
    })
}

fn seconds_to_ms(value: f64) -> u64 {
    (value * 1_000.0).round().max(0.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_domain::CredentialReference;
    use meeting_provider_api::{
        CredentialVerifier, DiarizationProvider, ProviderError, VerificationRequest,
    };
    use meeting_test_support::{
        install_fake_secret_store_command, loopback_http_available, sample_transcript,
        spawn_mock_http_server, MockHttpResponse,
    };
    use serde_json::json;
    use tempfile::tempdir;

    fn diarization_request(audio_path: std::path::PathBuf) -> DiarizationRequest {
        DiarizationRequest {
            session_id: uuid::Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0")
                .expect("uuid"),
            audio: meeting_provider_api::AudioReference {
                path: audio_path,
                description: Some("fixture audio".into()),
            },
            transcript: sample_transcript(),
        }
    }

    #[test]
    fn deepgram_defaults_share_the_same_model_today() {
        assert_eq!(transcription_selection().model, "nova-3");
        assert_eq!(diarization_selection().model, "nova-3");
    }

    #[tokio::test]
    async fn diarizer_posts_audio_and_maps_utterances() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("DEEPGRAM_PROVIDER_TEST_KEY_DIA", "deepgram-key");
        let temp_dir = tempdir().expect("tempdir");
        let audio_path = temp_dir.path().join("sample.wav");
        std::fs::write(&audio_path, "wav").expect("audio");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "results": {
                    "utterances": [
                        {
                            "start": 0.0,
                            "end": 1.8,
                            "transcript": "We should keep notes in markdown.",
                            "speaker": 0,
                            "confidence": 0.94
                        },
                        {
                            "start": 1.9,
                            "end": 3.7,
                            "transcript": "That lets people run their own automations.",
                            "speaker": 1,
                            "confidence": 0.93
                        }
                    ]
                }
            })
            .to_string(),
        )])
        .await;

        let provider = DeepgramDiarizationProvider::new(
            server.base_url(),
            "nova-3",
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_DIA".into(),
            },
        );
        let result = provider
            .diarize(diarization_request(audio_path))
            .await
            .expect("diarization");
        let requests = server.requests();

        assert_eq!(result.retries, 0);
        assert_eq!(result.value.len(), 2);
        assert_eq!(result.value[0].speaker_label.as_deref(), Some("Speaker 0"));
        assert_eq!(
            requests[0].path,
            "/listen?model=nova-3&diarize=true&utterances=true&punctuate=true&smart_format=true"
        );
        assert_eq!(
            requests[0].headers.get("authorization"),
            Some(&"Token deepgram-key".to_string())
        );
        assert_eq!(
            requests[0].headers.get("content-type"),
            Some(&"audio/wav".to_string())
        );
    }

    #[tokio::test]
    async fn diarizer_retries_rate_limits_and_returns_retry_count() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("DEEPGRAM_PROVIDER_TEST_KEY_RETRY", "deepgram-key");
        let temp_dir = tempdir().expect("tempdir");
        let audio_path = temp_dir.path().join("sample.wav");
        std::fs::write(&audio_path, "wav").expect("audio");
        let server = spawn_mock_http_server(vec![
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "rate limited".into(),
            },
            MockHttpResponse::json(
                200,
                json!({
                    "results": {
                        "utterances": []
                    }
                })
                .to_string(),
            ),
        ])
        .await;
        let provider = DeepgramDiarizationProvider::new(
            server.base_url(),
            "nova-3",
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_RETRY".into(),
            },
        );

        let result = provider
            .diarize(diarization_request(audio_path))
            .await
            .expect("diarization");

        assert_eq!(result.retries, 1);
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn diarizer_forwards_configured_language_query_parameter() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("DEEPGRAM_PROVIDER_TEST_KEY_LANG", "deepgram-key");
        let temp_dir = tempdir().expect("tempdir");
        let audio_path = temp_dir.path().join("sample.wav");
        std::fs::write(&audio_path, "wav").expect("audio");
        let server = spawn_mock_http_server(vec![
            MockHttpResponse::json(200, json!({ "results": { "utterances": [] } }).to_string()),
            MockHttpResponse::json(200, json!({ "results": { "utterances": [] } }).to_string()),
            MockHttpResponse::json(200, json!({ "results": { "utterances": [] } }).to_string()),
        ])
        .await;

        let provider = DeepgramDiarizationProvider::new(
            server.base_url(),
            "nova-3",
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_LANG".into(),
            },
        )
        .with_language(Some(" es ".into()));
        provider
            .diarize(diarization_request(audio_path.clone()))
            .await
            .expect("diarization with language");

        let auto_language_provider = DeepgramDiarizationProvider::new(
            server.base_url(),
            "nova-3",
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_LANG".into(),
            },
        )
        .with_language(Some(" AUTO ".into()));
        auto_language_provider
            .diarize(diarization_request(audio_path.clone()))
            .await
            .expect("diarization with auto language");

        let blank_language_provider = DeepgramDiarizationProvider::new(
            server.base_url(),
            "nova-3",
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_LANG".into(),
            },
        )
        .with_language(Some("   ".into()));
        blank_language_provider
            .diarize(diarization_request(audio_path))
            .await
            .expect("diarization with blank language");

        let requests = server.requests();
        assert_eq!(
            requests[0].path,
            "/listen?model=nova-3&diarize=true&utterances=true&punctuate=true&smart_format=true&language=es"
        );
        assert_eq!(
            requests[1].path,
            "/listen?model=nova-3&diarize=true&utterances=true&punctuate=true&smart_format=true&detect_language=true"
        );
        assert_eq!(
            requests[2].path,
            "/listen?model=nova-3&diarize=true&utterances=true&punctuate=true&smart_format=true"
        );
    }

    #[tokio::test]
    async fn verifier_calls_projects_endpoint_with_token_auth() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("DEEPGRAM_PROVIDER_TEST_KEY", "deepgram-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"projects\":[]}")]).await;
        let verifier = DeepgramCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY".into(),
            },
        );

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "deepgram".into(),
                credential: CredentialReference::Environment {
                    variable: "DEEPGRAM_PROVIDER_TEST_KEY".into(),
                },
                model: None,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/projects");
        assert_eq!(
            requests[0].headers.get("authorization"),
            Some(&"Token deepgram-key".to_string())
        );
    }

    #[tokio::test]
    async fn verifier_maps_auth_failures() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("DEEPGRAM_PROVIDER_TEST_KEY_AUTH", "bad-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::text(403, "forbidden")]).await;
        let verifier = DeepgramCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "DEEPGRAM_PROVIDER_TEST_KEY_AUTH".into(),
            },
        );

        let error = verifier
            .verify(VerificationRequest {
                provider_name: "deepgram".into(),
                credential: CredentialReference::Environment {
                    variable: "DEEPGRAM_PROVIDER_TEST_KEY_AUTH".into(),
                },
                model: None,
            })
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::Authentication(message) if message == "forbidden"
        ));
    }

    #[tokio::test]
    async fn verifier_accepts_keychain_credentials() {
        if !loopback_http_available().await {
            return;
        }
        let _guard = install_fake_secret_store_command("keychain-deepgram-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"projects\":[]}")]).await;
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "deepgram".into(),
        };
        let verifier = DeepgramCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "deepgram".into(),
                credential,
                model: None,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/projects");
        assert_eq!(
            requests[0].headers.get("authorization"),
            Some(&"Token keychain-deepgram-key".to_string())
        );
    }
}
