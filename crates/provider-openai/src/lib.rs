use async_trait::async_trait;
use meeting_domain::{
    CredentialReference, ProviderKind, ProviderProfile, ProviderSelection, SummaryTemplate,
    VerificationStatus,
};
use meeting_provider_api::{
    build_summary_prompt, parse_meeting_insights_json, resolve_credential_value,
    CredentialVerifier, ProviderError, SummaryProvider, SummaryRequest, VerificationRequest,
    VerificationResult,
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
            runtime: None,
        },
        diarization: None,
        summarization: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: DEFAULT_SUMMARY_MODEL.into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
            runtime: None,
        },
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
            client: reqwest::Client::new(),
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
    ) -> Result<meeting_domain::MeetingInsights, ProviderError> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key
            .ok_or_else(|| ProviderError::Authentication("OpenAI API key is required".into()))?;

        let response = self
            .client
            .post(format!("{}/responses", self.base_url.trim_end_matches('/')))
            .bearer_auth(api_key)
            .json(&json!({
                "model": self.model,
                "input": build_summary_prompt(&request)
            }))
            .send()
            .await
            .map_err(map_transport_error)?;

        let status = response.status();
        let body = response.text().await.map_err(map_transport_error)?;
        if !status.is_success() {
            return Err(map_status_error(status.as_u16(), body));
        }

        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| ProviderError::MalformedResponse(error.to_string()))?;
        let content = value
            .get("output")
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("content"))
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ProviderError::MalformedResponse("missing response text".into()))?;

        parse_meeting_insights_json(content)
    }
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
            client: reqwest::Client::new(),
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
    ) -> Result<VerificationResult, ProviderError> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key
            .ok_or_else(|| ProviderError::Authentication("OpenAI API key is required".into()))?;

        let response = self
            .client
            .get(format!("{}/models", self.base_url.trim_end_matches('/')))
            .bearer_auth(api_key)
            .send()
            .await
            .map_err(map_transport_error)?;

        let status = response.status();
        let body = response.text().await.map_err(map_transport_error)?;
        if !status.is_success() {
            return Err(map_status_error(status.as_u16(), body));
        }

        Ok(VerificationResult {
            valid: true,
            checked_at: chrono::Utc::now(),
            detail: format!("validated {} credentials", request.provider_name),
        })
    }
}

fn map_transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout(error.to_string())
    } else {
        ProviderError::Other(error.to_string())
    }
}

fn map_status_error(status: u16, body: String) -> ProviderError {
    match status {
        401 | 403 => ProviderError::Authentication(body),
        404 => ProviderError::ModelNotFound(body),
        429 => ProviderError::Quota(body),
        _ => ProviderError::Other(body),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_provider_api::{
        CredentialVerifier, SummaryProvider, SummaryRequest, VerificationRequest,
    };
    use meeting_test_support::{
        loopback_http_available, sample_diarized_transcript, sample_template,
        spawn_mock_http_server, MockHttpResponse,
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
        assert_eq!(profile.summarization.model, DEFAULT_SUMMARY_MODEL);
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
            .expect("summary");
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
            })
            .await
            .expect_err("must fail");

        assert!(
            matches!(error, ProviderError::Authentication(message) if message == "invalid api key")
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

        assert!(
            matches!(error, ProviderError::MalformedResponse(message) if message.contains("missing response text"))
        );
    }
}
