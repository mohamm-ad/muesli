use async_trait::async_trait;
use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};
use meeting_provider_api::{
    build_summary_prompt, parse_meeting_insights_json, resolve_credential_value,
    send_http_request_with_retry, CredentialVerifier, ProviderCallResult, ProviderError,
    ProviderFailure, SummaryProvider, SummaryRequest, VerificationRequest, VerificationResult,
};
use serde_json::json;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_SUMMARY_MODEL: &str = "llama3.2";

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Ollama,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::NotRequired,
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
            client: reqwest::Client::new(),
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
            client: reqwest::Client::new(),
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
        .await?;

        Ok(ProviderCallResult::new(
            VerificationResult {
                valid: true,
                checked_at: chrono::Utc::now(),
                detail: format!("validated {} connectivity", request.provider_name),
            },
            response.retries,
        ))
    }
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
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"models\":[]}")]).await;
        let verifier =
            OllamaCredentialVerifier::new(server.base_url(), CredentialReference::NotRequired);

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "ollama".into(),
                credential: CredentialReference::NotRequired,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/api/tags");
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
            service: "oss-meeting-tui".into(),
            account: "ollama".into(),
        };
        let verifier = OllamaCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "ollama".into(),
                credential,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/api/tags");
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
}
