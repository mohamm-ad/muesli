use async_trait::async_trait;
use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};
use meeting_provider_api::{
    build_summary_prompt, default_http_client, parse_meeting_insights_json,
    resolve_credential_value, send_http_request_with_retry, summary_http_client,
    CredentialVerifier, ProviderCallResult, ProviderError, ProviderFailure, SummaryProvider,
    SummaryRequest, VerificationRequest, VerificationResult,
};
use serde_json::json;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const DEFAULT_SUMMARY_MODEL: &str = "claude-3-7-sonnet-latest";
const ANTHROPIC_VERSION: &str = "2023-06-01";

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Anthropic,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "ANTHROPIC_API_KEY".into(),
        },
        language: None,
        runtime: None,
    }
}

#[derive(Debug, Clone)]
pub struct AnthropicSummaryProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    credential: CredentialReference,
}

impl AnthropicSummaryProvider {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        credential: CredentialReference,
    ) -> Self {
        Self {
            client: summary_http_client(),
            base_url: base_url.into(),
            model: model.into(),
            credential,
        }
    }

    pub fn official(model: impl Into<String>, credential: CredentialReference) -> Self {
        Self::new(DEFAULT_BASE_URL, model, credential)
    }
}

#[async_trait]
impl SummaryProvider for AnthropicSummaryProvider {
    async fn summarize(
        &self,
        request: SummaryRequest,
    ) -> Result<ProviderCallResult<meeting_domain::MeetingInsights>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Anthropic API key is required".into(),
            ))
        })?;
        let prompt = build_summary_prompt(&request);

        let response = send_http_request_with_retry(|| {
            self.client
                .post(format!("{}/messages", self.base_url.trim_end_matches('/')))
                .header("x-api-key", api_key.clone())
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&json!({
                    "model": self.model,
                    "max_tokens": 4096,
                    "messages": [
                        { "role": "user", "content": prompt }
                    ]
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
            .get("content")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        item.get("type")
                            .and_then(serde_json::Value::as_str)
                            .map_or(true, |kind| kind == "text")
                    })
                    .filter_map(|item| item.get("text").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                ProviderFailure::new(
                    ProviderError::MalformedResponse("missing anthropic text".into()),
                    response.retries,
                )
            })?;

        parse_meeting_insights_json(&text)
            .map(|insights| ProviderCallResult::new(insights, response.retries))
            .map_err(|error| ProviderFailure::new(error, response.retries))
    }
}

#[derive(Debug, Clone)]
pub struct AnthropicCredentialVerifier {
    client: reqwest::Client,
    base_url: String,
    credential: CredentialReference,
}

impl AnthropicCredentialVerifier {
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
impl CredentialVerifier for AnthropicCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Anthropic API key is required".into(),
            ))
        })?;

        let response = send_http_request_with_retry(|| {
            self.client
                .get(format!("{}/models", self.base_url.trim_end_matches('/')))
                .header("x-api-key", api_key.clone())
                .header("anthropic-version", ANTHROPIC_VERSION)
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

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_domain::CredentialReference;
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
    fn anthropic_summary_default_is_stable() {
        assert_eq!(summary_selection().model, DEFAULT_SUMMARY_MODEL);
    }

    #[tokio::test]
    async fn summarize_posts_message_payload_and_parses_response() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("ANTHROPIC_PROVIDER_TEST_KEY", "anthropic-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "content": [
                    {
                        "text": "{\"summary\":\"Transcript-based summaries work.\",\"decisions\":[\"Keep import-first scope.\"],\"action_items\":[{\"owner\":null,\"text\":\"Add adapter tests.\",\"due\":null}]}"
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = AnthropicSummaryProvider::new(
            server.base_url(),
            "claude-test",
            CredentialReference::Environment {
                variable: "ANTHROPIC_PROVIDER_TEST_KEY".into(),
            },
        );

        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;
        let requests = server.requests();

        assert_eq!(insights.summary, "Transcript-based summaries work.");
        assert_eq!(requests[0].path, "/messages");
        assert_eq!(
            requests[0].headers.get("x-api-key"),
            Some(&"anthropic-key".to_string())
        );
        assert_eq!(
            requests[0].headers.get("anthropic-version"),
            Some(&"2023-06-01".to_string())
        );

        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body["model"], "claude-test");
        assert!(body["messages"][0]["content"]
            .as_str()
            .expect("prompt")
            .contains("That lets people run their own automations."));
    }

    #[tokio::test]
    async fn summarize_skips_non_text_blocks_and_parses_fenced_json() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("ANTHROPIC_PROVIDER_TEST_KEY_THINKING", "anthropic-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "content": [
                    {
                        "type": "thinking",
                        "thinking": "Analyzing transcript...",
                        "text": "Should be ignored because type != text"
                    },
                    {
                        "type": "text",
                        "text": "```json\n{\"summary\":\"Skipped thinking block.\",\"decisions\":[\"Keep markdown.\"],\"action_items\":[]}\n```"
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = AnthropicSummaryProvider::new(
            server.base_url(),
            "claude-test",
            CredentialReference::Environment {
                variable: "ANTHROPIC_PROVIDER_TEST_KEY_THINKING".into(),
            },
        );

        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;

        assert_eq!(insights.summary, "Skipped thinking block.");
        assert_eq!(insights.decisions, vec!["Keep markdown."]);
    }

    #[tokio::test]
    async fn verifier_maps_quota_failures() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("ANTHROPIC_PROVIDER_TEST_KEY_QUOTA", "anthropic-key");
        let server = spawn_mock_http_server(vec![
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "quota exceeded".into(),
            },
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "quota exceeded".into(),
            },
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "quota exceeded".into(),
            },
        ])
        .await;
        let verifier = AnthropicCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "ANTHROPIC_PROVIDER_TEST_KEY_QUOTA".into(),
            },
        );

        let error = verifier
            .verify(VerificationRequest {
                provider_name: "anthropic".into(),
                credential: CredentialReference::Environment {
                    variable: "ANTHROPIC_PROVIDER_TEST_KEY_QUOTA".into(),
                },
                model: None,
            })
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::Quota(message) if message == "quota exceeded"
        ));
        assert_eq!(error.retries, 2);
    }

    #[tokio::test]
    async fn verifier_accepts_keychain_credentials() {
        if !loopback_http_available().await {
            return;
        }
        let _guard = install_fake_secret_store_command("keychain-anthropic-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"data\":[]}")]).await;
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "anthropic".into(),
        };
        let verifier = AnthropicCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "anthropic".into(),
                credential,
                model: None,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/models");
        assert_eq!(
            requests[0].headers.get("x-api-key"),
            Some(&"keychain-anthropic-key".to_string())
        );
    }

    #[tokio::test]
    async fn summarize_rejects_malformed_payloads() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("ANTHROPIC_PROVIDER_TEST_KEY_BAD", "anthropic-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({ "content": [] }).to_string(),
        )])
        .await;
        let provider = AnthropicSummaryProvider::new(
            server.base_url(),
            "claude-test",
            CredentialReference::Environment {
                variable: "ANTHROPIC_PROVIDER_TEST_KEY_BAD".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::MalformedResponse(message) if message.contains("missing anthropic text")
        ));
    }
}
