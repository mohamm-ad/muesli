use async_trait::async_trait;
use meeting_domain::{
    CredentialReference, ProviderKind, ProviderProfile, ProviderSelection, SummaryTemplate,
    VerificationStatus,
};
use meeting_provider_api::{
    build_summary_prompt, default_http_client, parse_meeting_insights_json,
    resolve_credential_value, send_http_request_with_retry, summary_http_client,
    CredentialVerifier, ProviderCallResult, ProviderError, ProviderFailure, SummaryProvider,
    SummaryRequest, VerificationRequest, VerificationResult,
};
use serde_json::json;

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-4o-transcribe";
pub const DEFAULT_SUMMARY_MODEL: &str = "gpt-4.1-mini";

pub fn default_profile(template: SummaryTemplate) -> ProviderProfile {
    ProviderProfile {
        name: "openai-default".into(),
        transcription: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
            language: None,
            runtime: None,
        },
        diarization: None,
        summarization: Some(ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: DEFAULT_SUMMARY_MODEL.into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
            language: None,
            runtime: None,
        }),
        template,
        verification: VerificationStatus::Unchecked,
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiSummaryProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    credential: CredentialReference,
}

impl OpenAiSummaryProvider {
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
impl SummaryProvider for OpenAiSummaryProvider {
    async fn summarize(
        &self,
        request: SummaryRequest,
    ) -> Result<ProviderCallResult<meeting_domain::MeetingInsights>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "OpenAI API key is required".into(),
            ))
        })?;
        let prompt = build_summary_prompt(&request);

        let response = send_http_request_with_retry(|| {
            self.client
                .post(format!("{}/responses", self.base_url.trim_end_matches('/')))
                .bearer_auth(api_key.clone())
                .json(&json!({
                    "model": self.model,
                    "input": prompt
                }))
        })
        .await?;

        let value: serde_json::Value = serde_json::from_str(&response.body).map_err(|error| {
            ProviderFailure::new(
                ProviderError::MalformedResponse(error.to_string()),
                response.retries,
            )
        })?;
        let content = extract_response_text(&value).ok_or_else(|| {
            ProviderFailure::new(
                ProviderError::MalformedResponse("missing response text".into()),
                response.retries,
            )
        })?;

        parse_meeting_insights_json(&content)
            .map(|insights| ProviderCallResult::new(insights, response.retries))
            .map_err(|error| ProviderFailure::new(error, response.retries))
    }
}

fn extract_response_text(value: &serde_json::Value) -> Option<String> {
    if let Some(items) = value.get("output").and_then(serde_json::Value::as_array) {
        let collected = items
            .iter()
            .filter(|item| {
                item.get("type")
                    .and_then(serde_json::Value::as_str)
                    .map_or(true, |kind| kind == "message")
            })
            .filter_map(|item| item.get("content").and_then(serde_json::Value::as_array))
            .flat_map(|content_items| content_items.iter())
            .filter(|content| {
                content
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .map_or(true, |kind| matches!(kind, "output_text" | "text"))
            })
            .filter_map(|content| content.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        if !collected.is_empty() {
            return Some(collected);
        }
    }

    value
        .get("output_text")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

#[derive(Debug, Clone)]
pub struct OpenAiCredentialVerifier {
    client: reqwest::Client,
    base_url: String,
    credential: CredentialReference,
}

impl OpenAiCredentialVerifier {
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
impl CredentialVerifier for OpenAiCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<ProviderCallResult<VerificationResult>, ProviderFailure> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key.ok_or_else(|| {
            ProviderFailure::from(ProviderError::Authentication(
                "OpenAI API key is required".into(),
            ))
        })?;

        let response = send_http_request_with_retry(|| {
            self.client
                .get(format!("{}/models", self.base_url.trim_end_matches('/')))
                .bearer_auth(api_key.clone())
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
    use meeting_provider_api::{
        CredentialVerifier, ProviderError, SummaryProvider, SummaryRequest, VerificationRequest,
    };
    use meeting_test_support::{
        install_fake_secret_store_command, loopback_http_available, sample_diarized_transcript,
        sample_template, spawn_mock_http_server, MockHttpResponse,
    };
    use serde_json::Value;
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
    fn openai_profile_uses_expected_defaults() {
        let profile = default_profile(SummaryTemplate {
            id: "default".into(),
            name: "Default".into(),
            system_prompt: "Summarize faithfully.".into(),
            output_instructions: "Return summary.".into(),
        });

        assert_eq!(profile.transcription.model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(
            profile
                .summarization
                .as_ref()
                .map(|selection| selection.model.as_str()),
            Some(DEFAULT_SUMMARY_MODEL)
        );
    }

    #[tokio::test]
    async fn summarize_posts_prompt_and_parses_response() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("OPENAI_PROVIDER_TEST_KEY", "test-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "output": [
                    {
                        "content": [
                            {
                                "text": "{\"summary\":\"Filesystem-first wins.\",\"decisions\":[\"Keep notes in markdown.\"],\"action_items\":[{\"owner\":\"Alex\",\"text\":\"Ship phase 2.\",\"due\":null}]}"
                            }
                        ]
                    }
                ]
            })
            .to_string(),
        )])
        .await;

        let provider = OpenAiSummaryProvider::new(
            server.base_url(),
            "gpt-5-mini",
            CredentialReference::Environment {
                variable: "OPENAI_PROVIDER_TEST_KEY".into(),
            },
        );
        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;
        let requests = server.requests();

        assert_eq!(insights.summary, "Filesystem-first wins.");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/responses");
        assert_eq!(
            requests[0].headers.get("authorization"),
            Some(&"Bearer test-key".to_string())
        );

        let body: Value = serde_json::from_str(&requests[0].body).expect("json body");
        assert_eq!(body["model"], "gpt-5-mini");
        assert!(body["input"]
            .as_str()
            .expect("prompt")
            .contains("We should keep notes in markdown."));
    }

    #[tokio::test]
    async fn summarize_extracts_text_after_reasoning_output_item() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("OPENAI_PROVIDER_TEST_KEY_REASONING", "test-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "output": [
                    {
                        "type": "reasoning",
                        "summary": []
                    },
                    {
                        "type": "message",
                        "content": [
                            {
                                "type": "output_text",
                                "text": "```json\n{\"summary\":\"Reasoning model response parsed.\",\"decisions\":[\"Use Responses API.\"],\"action_items\":[]}\n```"
                            }
                        ]
                    }
                ]
            })
            .to_string(),
        )])
        .await;

        let provider = OpenAiSummaryProvider::new(
            server.base_url(),
            "gpt-5-mini",
            CredentialReference::Environment {
                variable: "OPENAI_PROVIDER_TEST_KEY_REASONING".into(),
            },
        );
        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;

        assert_eq!(insights.summary, "Reasoning model response parsed.");
        assert_eq!(insights.decisions, vec!["Use Responses API."]);
    }

    #[tokio::test]
    async fn summarize_ignores_reasoning_content_text_items() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("OPENAI_PROVIDER_TEST_KEY_REASONING_TEXT", "test-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({
                "output": [
                    {
                        "type": "reasoning",
                        "content": [
                            {
                                "type": "reasoning_text",
                                "text": "Internal chain of thought that is not JSON."
                            }
                        ]
                    },
                    {
                        "type": "message",
                        "content": [
                            {
                                "type": "refusal",
                                "text": "Ignored non-output-text block"
                            },
                            {
                                "type": "output_text",
                                "text": "{\"summary\":\"Filtered reasoning text.\",\"decisions\":[\"Skip reasoning items.\"],\"action_items\":[]}"
                            }
                        ]
                    }
                ]
            })
            .to_string(),
        )])
        .await;

        let provider = OpenAiSummaryProvider::new(
            server.base_url(),
            "gpt-5-mini",
            CredentialReference::Environment {
                variable: "OPENAI_PROVIDER_TEST_KEY_REASONING_TEXT".into(),
            },
        );
        let insights = provider
            .summarize(summary_request())
            .await
            .expect("summary")
            .value;

        assert_eq!(insights.summary, "Filtered reasoning text.");
        assert_eq!(insights.decisions, vec!["Skip reasoning items."]);
    }

    #[tokio::test]
    async fn verifier_maps_auth_failures() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("OPENAI_PROVIDER_TEST_KEY_AUTH", "bad-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::text(401, "invalid api key")]).await;
        let verifier = OpenAiCredentialVerifier::new(
            server.base_url(),
            CredentialReference::Environment {
                variable: "OPENAI_PROVIDER_TEST_KEY_AUTH".into(),
            },
        );

        let error = verifier
            .verify(VerificationRequest {
                provider_name: "openai".into(),
                credential: CredentialReference::Environment {
                    variable: "OPENAI_PROVIDER_TEST_KEY_AUTH".into(),
                },
                model: None,
            })
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::Authentication(message) if message == "invalid api key"
        ));
    }

    #[tokio::test]
    async fn verifier_accepts_keychain_credentials() {
        if !loopback_http_available().await {
            return;
        }
        let _guard = install_fake_secret_store_command("keychain-openai-key");
        let server =
            spawn_mock_http_server(vec![MockHttpResponse::json(200, "{\"data\":[]}")]).await;
        let credential = CredentialReference::Keychain {
            service: "muesli".into(),
            account: "openai".into(),
        };
        let verifier = OpenAiCredentialVerifier::new(server.base_url(), credential.clone());

        let result = verifier
            .verify(VerificationRequest {
                provider_name: "openai".into(),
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
            requests[0].headers.get("authorization"),
            Some(&"Bearer keychain-openai-key".to_string())
        );
    }

    #[tokio::test]
    async fn summarize_rejects_malformed_payloads() {
        if !loopback_http_available().await {
            return;
        }
        std::env::set_var("OPENAI_PROVIDER_TEST_KEY_MALFORMED", "test-key");
        let server = spawn_mock_http_server(vec![MockHttpResponse::json(
            200,
            json!({ "output": [] }).to_string(),
        )])
        .await;
        let provider = OpenAiSummaryProvider::new(
            server.base_url(),
            "gpt-5-mini",
            CredentialReference::Environment {
                variable: "OPENAI_PROVIDER_TEST_KEY_MALFORMED".into(),
            },
        );

        let error = provider
            .summarize(summary_request())
            .await
            .expect_err("must fail");

        assert!(matches!(
            error.error,
            ProviderError::MalformedResponse(message) if message.contains("missing response text")
        ));
    }
}
