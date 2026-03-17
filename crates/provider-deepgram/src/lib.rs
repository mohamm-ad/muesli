use async_trait::async_trait;
use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};
use meeting_provider_api::{
    resolve_credential_value, CredentialVerifier, ProviderError, VerificationRequest,
    VerificationResult,
};

pub const DEFAULT_BASE_URL: &str = "https://api.deepgram.com/v1";
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "nova-3";
pub const DEFAULT_DIARIZATION_MODEL: &str = "nova-3";

pub fn transcription_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Deepgram,
        model: DEFAULT_TRANSCRIPTION_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "DEEPGRAM_API_KEY".into(),
        },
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
        runtime: None,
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
impl CredentialVerifier for DeepgramCredentialVerifier {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<VerificationResult, ProviderError> {
        let api_key = resolve_credential_value(&self.credential)?;
        let api_key = api_key
            .ok_or_else(|| ProviderError::Authentication("Deepgram API key is required".into()))?;

        let response = self
            .client
            .get(format!("{}/projects", self.base_url.trim_end_matches('/')))
            .header("Authorization", format!("Token {api_key}"))
            .send()
            .await
            .map_err(map_transport_error)?;

        let status = response.status();
        let body = response.text().await.map_err(map_transport_error)?;
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => ProviderError::Authentication(body),
                429 => ProviderError::Quota(body),
                _ => ProviderError::Other(body),
            });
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

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_domain::CredentialReference;
    use meeting_provider_api::{CredentialVerifier, VerificationRequest};
    use meeting_test_support::{loopback_http_available, spawn_mock_http_server, MockHttpResponse};

    #[test]
    fn deepgram_defaults_share_the_same_model_today() {
        assert_eq!(transcription_selection().model, "nova-3");
        assert_eq!(diarization_selection().model, "nova-3");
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
            })
            .await
            .expect("verification");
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
            })
            .await
            .expect_err("must fail");

        assert!(matches!(error, ProviderError::Authentication(message) if message == "forbidden"));
    }
}
