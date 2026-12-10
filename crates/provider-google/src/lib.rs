use async_trait::async_trait;
use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};
use meeting_provider_api::{
    build_summary_prompt, default_http_client, parse_meeting_insights_json,
    resolve_credential_value, send_http_request_with_retry, summary_http_client,
    CredentialVerifier, ProviderCallResult, ProviderError, ProviderFailure, SummaryProvider,
    SummaryRequest, VerificationRequest, VerificationResult,
};
use serde_json::json;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_SUMMARY_MODEL: &str = "gemini-2.5-flash";

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Google,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "GEMINI_API_KEY".into(),
        },
        language: None,
        runtime: None,
    }
}

#[derive(Debug, Clone)]
pub struct GoogleSummaryProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    credential: CredentialReference,
}

impl GoogleSummaryProvider {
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
impl SummaryProvider for GoogleSummaryProvider {
    async fn summarize(
        &self,
        request: SummaryRequest,
    ) -> Result<ProviderCallResult<meeting_domain::MeetingInsights>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Gemini API key is required".into(),
            ))
        })?;
        let prompt = build_summary_prompt(&request);

        let response = send_http_request_with_retry(|| {
            self.client
                .post(format!(
                    "{}/models/{}:generateContent",
                    self.base_url.trim_end_matches('/'),
                    self.model
                ))
                .header("x-goog-api-key", api_key.clone())
                .json(&json!({
                    "contents": [
                        {
                            "role": "user",
                            "parts": [
                                {
                                    "text": prompt
                                }
                            ]
                        }
                    ],
                    "generationConfig": {
                        "responseMimeType": "application/json",
                        "responseJsonSchema": meeting_insights_schema(),
                    }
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
            .get("candidates")
            .and_then(serde_json::Value::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(|candidate| candidate.get("content"))
            .and_then(|content| content.get("parts"))
            .and_then(serde_json::Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter(|part| {
                        part.get("thought").and_then(serde_json::Value::as_bool) != Some(true)
                    })
                    .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                ProviderFailure::new(
                    ProviderError::MalformedResponse("missing Gemini candidate text".into()),
                    response.retries,
                )
            })?;

        parse_meeting_insights_json(&text)
            .map(|insights| ProviderCallResult::new(insights, response.retries))
            .map_err(|error| ProviderFailure::new(error, response.retries))
    }
}

#[derive(Debug, Clone)]
pub struct GoogleCredentialVerifier {
    client: reqwest::Client,
    base_url: String,
    credential: CredentialReference,
}

impl GoogleCredentialVerifier {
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
impl CredentialVerifier for GoogleCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "Gemini API key is required".into(),
            ))
        })?;

        let response = send_http_request_with_retry(|| {
            self.client
                .get(format!("{}/models", self.base_url.trim_end_matches('/')))
                .header("x-goog-api-key", api_key.clone())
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

fn meeting_insights_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "summary": {
                "type": "string"
            },
            "decisions": {
                "type": "array",
                "items": {
                    "type": "string"
                }
            },
            "action_items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "owner": {
                            "type": ["string", "null"]
                        },
                        "text": {
                            "type": "string"
                        },
                        "due": {
                            "type": ["string", "null"]
                        }
                    },
                    "required": ["owner", "text", "due"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["summary", "decisions", "action_items"],
        "additionalProperties": false
    })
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
    fn google_summary_default_is_stable() {
        assert_eq!(summary_selection().model, DEFAULT_SUMMARY_MODEL);
    }

    #[tokio::test]
    async fn summarize_posts_generate_content_request_and_parses_response() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY", "gemini-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "candidates": [
                    {
                        "content": {
                            "parts": [
                                {
                                    "text": "{\"summary\":\"Google summaries work.\",\"decisions\":[\"Add Gemini support.\"],\"action_items\":[{\"owner\":\"Alex\",\"text\":\"Document Gemini profile.\",\"due\":null}]}"
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY".into(),
            },
        );

        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;
        let requests = server.requests();

        assert_eq!(insights.summary, "Google summaries work.");
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/models/gemini-2.5-flash:generateContent");
        assert_eq!(
            requests[0].headers.get("x-goog-api-key"),
            Some(&"gemini-key".to_string())
        );

        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            body["generationConfig"]["responseJsonSchema"]["properties"]["summary"]["type"],
            "string"
        );
        assert!(body["contents"][0]["parts"][0]["text"]
            .as_str()
            .expect("prompt")
            .contains("We should keep notes in markdown."));
    }

    #[tokio::test]
    async fn verifier_calls_models_endpoint() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_VERIFY", "gemini-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"models\":[]}")]).await;
        let verifier = GoogleCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_VERIFY".into(),
            },
        );

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "google".into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_PROVIDER_TEST_KEY_VERIFY".into(),
                },
                model: None,
            })
            .await
            .expect("verification")
            .value;
        let requests = server.requests();

        assert!(result.valid);
        assert_eq!(requests[0].path, "/models");
        assert_eq!(
            requests[0].headers.get("x-goog-api-key"),
            Some(&"gemini-key".to_string())
        );
    }

    #[tokio::test]
    async fn verifier_maps_auth_failures() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_AUTH", "bad-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::text(403, "forbidden")]).await;
        let verifier = GoogleCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_AUTH".into(),
            },
        );

        let error = verifier
            .verify(VerificationRequest {
                provider_name: "google".into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_PROVIDER_TEST_KEY_AUTH".into(),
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
        let _guard = install_fake_secret_store_command("keychain-gemini-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"models\":[]}")]).await;
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "google".into(),
        };
        let verifier = GoogleCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "google".into(),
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
            requests[0].headers.get("x-goog-api-key"),
            Some(&"keychain-gemini-key".to_string())
        );
    }

    #[tokio::test]
    async fn summarize_maps_model_not_found_errors() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_MISSING", "gemini-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::text(404, "unknown model")]).await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-missing",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_MISSING".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::ModelNotFound(message) if message == "unknown model"
        ));
    }

    #[tokio::test]
    async fn summarize_maps_quota_failures() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_QUOTA", "gemini-key");
        let server = spawn_mock_http_server(vec![
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "rate limited".into(),
            },
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "rate limited".into(),
            },
            MockHttpResponse {
                status: 429,
                headers: vec![("retry-after".into(), "0".into())],
                body: "rate limited".into(),
            },
        ])
        .await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_QUOTA".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::Quota(message) if message == "rate limited"
        ));
        assert_eq!(error.retries, 2);
    }

    #[tokio::test]
    async fn summarize_rejects_malformed_response_body() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_BAD_BODY", "gemini-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::text(200, "not json")]).await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_BAD_BODY".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(error.error, ProviderError::MalformedResponse(_)));
    }

    #[tokio::test]
    async fn summarize_rejects_missing_candidate_text() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_NO_TEXT", "gemini-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "candidates": [
                    {
                        "content": {
                            "parts": [
                                {}
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_NO_TEXT".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::MalformedResponse(message)
                if message.contains("missing Gemini candidate text")
        ));
    }

    #[tokio::test]
    async fn summarize_ignores_gemini_thinking_parts() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_THOUGHT", "gemini-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "candidates": [
                    {
                        "content": {
                            "parts": [
                                {
                                    "thought": true,
                                    "text": "Let me analyze the transcript and organize decisions first."
                                },
                                {
                                    "thought": false,
                                    "text": "{\"summary\":\"Filtered thought parts cleanly.\",\"decisions\":[\"Ignore thought parts.\"],\"action_items\":[{\"owner\":\"Alex\",\"text\":\"Ship fix.\",\"due\":null}]}"
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_THOUGHT".into(),
            },
        );

        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;

        assert_eq!(insights.summary, "Filtered thought parts cleanly.");
        assert_eq!(insights.decisions, vec!["Ignore thought parts."]);
        assert_eq!(insights.action_items.len(), 1);
    }

    #[tokio::test]
    async fn summarize_rejects_response_with_only_thinking_parts() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("GEMINI_PROVIDER_TEST_KEY_THOUGHT_ONLY", "gemini-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "candidates": [
                    {
                        "content": {
                            "parts": [
                                {
                                    "thought": true,
                                    "text": "Internal reasoning without final output."
                                }
                            ]
                        }
                    }
                ]
            })
            .to_string(),
        )])
        .await;
        let provider = GoogleSummaryProvider::new(
            server.base_url(),
            "gemini-2.5-flash",
            CredentialReference::Environment {
                variable: "GEMINI_PROVIDER_TEST_KEY_THOUGHT_ONLY".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::MalformedResponse(message)
                if message.contains("missing Gemini candidate text")
        ));
    }
}
