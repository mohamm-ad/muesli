use async_trait::async_trait;
use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};
use meeting_provider_api::{
    build_summary_prompt, default_http_client, http_client_with_timeouts,
    parse_meeting_insights_json, resolve_credential_value, send_http_request_with_retry,
    send_http_request_with_retry_policy, CredentialVerifier, ProviderCallResult, ProviderError,
    ProviderFailure, RetryPolicy, SummaryProvider, SummaryRequest, VerificationRequest,
    VerificationResult, DEFAULT_HTTP_CONNECT_TIMEOUT,
};
use serde_json::json;
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_SUMMARY_MODEL: &str = "llama3.2";
const OLLAMA_SUMMARY_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const OLLAMA_PULL_REQUEST_TIMEOUT: Duration = Duration::from_secs(1_800);

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Ollama,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::NotRequired,
        language: None,
        runtime: None,
    }
}

#[derive(Debug, Clone)]
pub struct OllamaSummaryProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    credential: CredentialReference,
}

impl OllamaSummaryProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        credential: CredentialReference,
    ) -> Self {
        Self {
            client: http_client_with_timeouts(
                DEFAULT_HTTP_CONNECT_TIMEOUT,
                OLLAMA_SUMMARY_REQUEST_TIMEOUT,
            ),
            base_url: base_url.into(),
            model: model.into(),
            credential,
        }
    }

    pub fn local(model: impl Into<String>, credential: CredentialReference) -> Self {
        Self::new(DEFAULT_BASE_URL, model, credential)
    }
}

#[async_trait]
impl SummaryProvider for OllamaSummaryProvider {
    async fn summarize(
        &self,
        request: SummaryRequest,
    ) -> Result<ProviderCallResult<meeting_domain::MeetingInsights>, ProviderFailure> {
        let _ = resolve_credential_value(&self.credential)?;
        let prompt = build_summary_prompt(&request);

        let response = send_http_request_with_retry(|| {
            self.client
                .post(format!(
                    "{}/api/generate",
                    self.base_url.trim_end_matches('/')
                ))
                .json(&json!({
                    "model": self.model,
                    "prompt": prompt,
                    "stream": false,
                    "format": "json"
                }))
        })
        .await?;

        let value: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
            ProviderFailure::new(
                ProviderError::MalformedResponse(error.to_string()),
                response.retries,
            )
        })?;
        let text = value
            .get("response")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ProviderFailure::new(
                    ProviderError::MalformedResponse("missing ollama response".into()),
                    response.retries,
                )
            })?;

        parse_meeting_insights_json(text)
            .map(|insights| ProviderCallResult::new(insights, response.retries))
            .map_err(|error| ProviderFailure::new(error, response.retries))
    }
}

#[derive(Debug, Clone)]
pub struct OllamaCredentialVerifier {
    client: reqwest::Client,
    base_url: String,
    credential: CredentialReference,
}

impl OllamaCredentialVerifier {
    pub fn new(base_url: impl Into<String>, credential: CredentialReference) -> Self {
        Self {
            client: default_http_client(),
            base_url: base_url.into(),
            credential,
        }
    }

    pub fn local(credential: CredentialReference) -> Self {
        Self::new(DEFAULT_BASE_URL, credential)
    }
}

#[async_trait]
impl CredentialVerifier for OllamaCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure> {
        let _ = resolve_credential_value(&self.credential)?;

        let response = send_http_request_with_retry(|| {
            self.client
                .get(format!("{}/api/tags", self.base_url.trim_end_matches('/')))
        })
        .await
        .map_err(|failure| map_ollama_connectivity_failure(&self.base_url, failure))?;

        let available_models = parse_available_models(&response.body).map_err(|error| {
            ProviderFailure::new(
                ProviderError::MalformedResponse(error.to_string()),
                response.retries,
            )
        })?;

        let detail = if let Some(model) = request.model.as_ref() {
            if !model_is_available(&available_models, model) {
                return Err(ProviderFailure::new(
                    ProviderError::ModelNotFound(format!(
                        "ollama model `{model}` is not available locally"
                    )),
                    response.retries,
                ));
            }
            format!(
                "validated {} connectivity and local model {}",
                request.provider_name, model
            )
        } else {
            format!("validated {} connectivity", request.provider_name)
        };

        Ok(ProviderCallResult::new(
            VerificationResult {
                valid: true,
                checked_at: chrono::Utc::now(),
                detail,
            },
            response.retries,
        ))
    }
}

pub async fn pull_model(base_url: &str, model: &str) -> Result<(), ProviderFailure> {
    pull_model_with_timeout(base_url, model, OLLAMA_PULL_REQUEST_TIMEOUT).await
}

async fn pull_model_with_timeout(
    base_url: &str,
    model: &str,
    request_timeout: Duration,
) -> Result<(), ProviderFailure> {
    let client = http_client_with_timeouts(DEFAULT_HTTP_CONNECT_TIMEOUT, request_timeout);
    let response = send_http_request_with_retry_policy(
        RetryPolicy {
            max_attempts: 1,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
        },
        || {
            client
                .post(format!("{}/api/pull", base_url.trim_end_matches('/')))
                .json(&json!({
                    "model": model,
                    "stream": false
                }))
        },
    )
    .await
    .map_err(|failure| map_ollama_pull_failure(base_url, failure))?;

    let value: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
        ProviderFailure::new(
            ProviderError::MalformedResponse(error.to_string()),
            response.retries,
        )
    })?;

    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(ProviderFailure::new(
            ProviderError::Other(error.to_string()),
            response.retries,
        ));
    }

    Ok(())
}

fn map_ollama_pull_failure(base_url: &str, failure: ProviderFailure) -> ProviderFailure {
    match failure.error {
        ProviderError::Timeout(_) => failure,
        _ => map_ollama_connectivity_failure(base_url, failure),
    }
}

fn map_ollama_connectivity_failure(base_url: &str, failure: ProviderFailure) -> ProviderFailure {
    match failure.error {
        ProviderError::Other(_) | ProviderError::Timeout(_) => ProviderFailure::new(
            ProviderError::Other(format!(
                "ollama is not reachable at {}; start the local service and retry",
                base_url.trim_end_matches('/')
            )),
            failure.retries,
        ),
        other => ProviderFailure::new(other, failure.retries),
    }
}

fn parse_available_models(body: &str) -> Result<Vec<String>, serde_json::Error> {
    let value: serde_json::Value = serde_json::from_str(body)?;
    Ok(value
        .get("models")
        .and_then(serde_json::Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    model
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .map(ToString::to_string)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default())
}

fn model_is_available(available_models: &[String], requested_model: &str) -> bool {
    available_models.iter().any(|available| {
        available == requested_model
            || available
                .strip_suffix(":latest")
                .is_some_and(|base| base == requested_model)
            || requested_model
                .strip_suffix(":latest")
                .is_some_and(|base| available == base)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_provider_api::{
        CredentialVerifier, ProviderError, SummaryProvider, SummaryRequest, VerificationRequest,
    };
    use meeting_test_support::{
        install_fake_secret_store_command, loopback_http_available, sample_diarized_transcript,
        sample_template, spawn_mock_http_server, MockHttpResponse,
    };
    use serde_json::{json, Value};
    use uuid::Uuid;

    fn summary_request() -> SummaryRequest {
        SummaryRequest {
            session_id: Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0").expect("uuid"),
            meeting_title: "Weekly Sync".into(),
            template: sample_template(),
            transcript: sample_diarized_transcript(),
        }
    }

    #[test]
    fn ollama_summary_requires_no_secret_reference() {
        assert!(matches!(
            summary_selection().credential,
            CredentialReference::NotRequired
        ));
    }

    #[tokio::test]
    async fn summarize_posts_generate_request_and_parses_json_response() {
        if !loopback_http_available().await {
            return;
        }
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "response": "{\"summary\":\"Local summaries are available.\",\"decisions\":[\"Keep BYOK and local modes.\"],\"action_items\":[{\"owner\":\"Sam\",\"text\":\"Document Ollama setup.\",\"due\":null}]}"
            })
            .to_string(),
        )])
        .await;
        let provider = OllamaSummaryProvider::new(
            server.base_url(),
            "llama-test",
            CredentialReference::NotRequired,
        );

        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;
        let requests = server.requests();

        assert_eq!(insights.summary, "Local summaries are available.");
        assert_eq!(requests[0].path, "/api/generate");
        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body["model"], "llama-test");
        assert_eq!(body["format"], "json");
        assert!(body["prompt"]
            .as_str()
            .expect("prompt")
            .contains("We should keep notes in markdown."));
    }

    #[tokio::test]
    async fn verifier_checks_tags_endpoint() {
        if !loopback_http_available().await {
            return;
        }
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            "{\"models\":[{\"name\":\"llama3.2:latest\"}]}",
        )])
        .await;
        let verifier =
            OllamaCredentialVerifier::new(server.base_url(), CredentialReference::NotRequired);

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "ollama".into(),
                credential: CredentialReference::NotRequired,
                model: Some("llama3.2".into()),
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/api/tags");
        assert!(result.detail.contains("llama3.2"));
    }

    #[tokio::test]
    async fn verifier_accepts_keychain_credentials() {
        if !loopback_http_available().await {
            return;
        }
        let _guard = install_fake_secret_store_command("keychain-ollama-token");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"models\":[]}")]).await;
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "ollama".into(),
        };
        let verifier = OllamaCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "ollama".into(),
                credential,
                model: None,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/api/tags");
    }

    #[tokio::test]
    async fn verifier_reports_missing_local_model() {
        if !loopback_http_available().await {
            return;
        }
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"models\":[]}")]).await;
        let verifier =
            OllamaCredentialVerifier::new(server.base_url(), CredentialReference::NotRequired);

        let error = verifier
            .verify(VerificationRequest {
                provider_name: "ollama".into(),
                credential: CredentialReference::NotRequired,
                model: Some("qwen2.5".into()),
            })
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::ModelNotFound(message) if message.contains("qwen2.5")
        ));
    }

    #[tokio::test]
    async fn summarize_rejects_malformed_payloads() {
        if !loopback_http_available().await {
            return;
        }
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({ "response": 1 }).to_string(),
        )])
        .await;
        let provider = OllamaSummaryProvider::new(
            server.base_url(),
            "llama-test",
            CredentialReference::NotRequired,
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::MalformedResponse(message) if message.contains("missing ollama response")
        ));
    }

    #[tokio::test]
    async fn pull_model_preserves_timeout_instead_of_unreachable_error() {
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _accepted = listener.accept().await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let error = pull_model_with_timeout(
            &format!("http://{address}"),
            "llama3.2",
            Duration::from_millis(50),
        )
        .await
        .expect_err("pull should time out");
        server.abort();

        assert!(matches!(error.error, ProviderError::Timeout(_)));
        assert_eq!(error.retries, 0);
    }
}
