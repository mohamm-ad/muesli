use async_trait::async_trait;
use meeting_domain::{ProviderKind, ProviderSelection};
use meeting_provider_api::{
    DiarizationProvider, DiarizationRequest, LocalSidecarDiarizationMetadata,
    LocalSidecarDiarizationRequest, LocalSidecarDiarizationResponse, ProviderCallResult,
    ProviderError, ProviderFailure,
};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct LocalSidecarDiarizationProvider {
    command: PathBuf,
    args: Vec<String>,
    model: String,
    model_path: Option<PathBuf>,
    device: Option<String>,
}

impl LocalSidecarDiarizationProvider {
    pub fn new(
        command: PathBuf,
        args: Vec<String>,
        model: impl Into<String>,
        model_path: Option<PathBuf>,
        device: Option<String>,
    ) -> Self {
        Self {
            command,
            args,
            model: model.into(),
            model_path,
            device,
        }
    }

    pub fn from_selection(selection: &ProviderSelection) -> Result<Self, ProviderError> {
        if selection.provider != ProviderKind::LocalSidecar {
            return Err(ProviderError::Unsupported(format!(
                "selection {} is not a local sidecar provider",
                selection.model
            )));
        }
        let runtime = selection.runtime.as_ref().ok_or_else(|| {
            ProviderError::Unsupported(format!(
                "local sidecar selection {} is missing runtime metadata",
                selection.model
            ))
        })?;
        let command = runtime.command.clone().ok_or_else(|| {
            ProviderError::Unsupported(format!(
                "local sidecar selection {} is missing a runtime command",
                selection.model
            ))
        })?;

        Ok(Self::new(
            command,
            runtime.args.clone(),
            selection.model.clone(),
            runtime.model_path.clone(),
            runtime.device.clone(),
        ))
    }
}

#[async_trait]
impl DiarizationProvider for LocalSidecarDiarizationProvider {
    async fn diarize(
        &self,
        request: DiarizationRequest,
    ) -> Result<ProviderCallResult<Vec<meeting_domain::TranscriptEvent>>, ProviderFailure> {
        let payload = LocalSidecarDiarizationRequest {
            session_id: request.session_id,
            audio_path: request.audio.path,
            transcript: request.transcript,
            provider_name: "local-sidecar".into(),
            model: self.model.clone(),
            model_path: self.model_path.clone(),
            device: self.device.clone(),
            runtime_args: self.args.clone(),
        };
        let encoded = serde_json::to_vec(&payload).map_err(|error| {
            ProviderFailure::from(ProviderError::MalformedResponse(error.to_string()))
        })?;

        let mut child = Command::new(&self.command)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                ProviderFailure::from(ProviderError::Other(format!(
                    "failed to launch local sidecar {}: {error}",
                    self.command.display()
                )))
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&encoded).await.map_err(|error| {
                ProviderFailure::from(ProviderError::Other(format!(
                    "failed to send local sidecar request: {error}"
                )))
            })?;
        }

        let output = child.wait_with_output().await.map_err(|error| {
            ProviderFailure::from(ProviderError::Other(format!(
                "failed to await local sidecar output: {error}"
            )))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ProviderFailure::from(ProviderError::Other(format!(
                "local sidecar {} failed: {}",
                self.command.display(),
                stderr.trim()
            ))));
        }

        let response: LocalSidecarDiarizationResponse = serde_json::from_slice(&output.stdout)
            .map_err(|error| {
                ProviderFailure::from(ProviderError::MalformedResponse(error.to_string()))
            })?;

        let _metadata: LocalSidecarDiarizationMetadata = response.metadata;
        Ok(ProviderCallResult::new(response.transcript, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_domain::{
        CredentialReference, LocalRuntimeConfig, ProviderSelection, TranscriptSource,
        TranscriptState,
    };
    use tempfile::tempdir;

    #[test]
    fn provider_requires_runtime_command() {
        let selection = ProviderSelection {
            provider: ProviderKind::LocalSidecar,
            model: "pyannote".into(),
            credential: CredentialReference::NotRequired,
            language: None,
            runtime: Some(LocalRuntimeConfig {
                command: None,
                args: Vec::new(),
                model_path: None,
                device: None,
            }),
        };

        let error = LocalSidecarDiarizationProvider::from_selection(&selection)
            .expect_err("missing command must fail");
        assert!(
            matches!(error, ProviderError::Unsupported(message) if message.contains("runtime command"))
        );
    }

    #[tokio::test]
    async fn provider_runs_sidecar_and_parses_transcript() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("fake-sidecar.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
cat >/dev/null
printf '%s' '{"transcript":[{"utterance_id":"utt-1","start_ms":0,"end_ms":1000,"text":"hello","speaker_label":"Speaker 1","confidence":0.9,"source":"post-processed","state":"final"}],"metadata":{"provider_name":"local-sidecar","model":"pyannote","speaker_labels_present":true}}'
"#,
        )
        .expect("script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");

        let provider = LocalSidecarDiarizationProvider::new(
            script_path.clone(),
            Vec::new(),
            "pyannote",
            None,
            None,
        );
        let result = provider
            .diarize(DiarizationRequest {
                session_id: uuid::Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0")
                    .expect("uuid"),
                audio: meeting_provider_api::AudioReference {
                    path: temp_dir.path().join("audio.wav"),
                    description: None,
                },
                transcript: vec![meeting_domain::TranscriptEvent {
                    utterance_id: "seed-1".into(),
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "hello".into(),
                    speaker_label: None,
                    confidence: Some(0.8),
                    source: TranscriptSource::Imported,
                    state: TranscriptState::Final,
                }],
            })
            .await
            .expect("diarization");

        assert_eq!(result.retries, 0);
        assert_eq!(result.value[0].speaker_label.as_deref(), Some("Speaker 1"));
    }

    #[tokio::test]
    async fn provider_surfaces_non_zero_exit() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("bad-sidecar.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
echo 'bad sidecar' >&2
exit 1
"#,
        )
        .expect("script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");

        let provider = LocalSidecarDiarizationProvider::new(
            script_path.clone(),
            Vec::new(),
            "pyannote",
            None,
            None,
        );
        let error = provider
            .diarize(DiarizationRequest {
                session_id: uuid::Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0")
                    .expect("uuid"),
                audio: meeting_provider_api::AudioReference {
                    path: temp_dir.path().join("audio.wav"),
                    description: None,
                },
                transcript: Vec::new(),
            })
            .await
            .expect_err("must fail");

        assert!(
            matches!(error.error, ProviderError::Other(message) if message.contains("bad sidecar"))
        );
    }

    #[tokio::test]
    async fn provider_rejects_malformed_json() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("malformed-sidecar.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
cat >/dev/null
printf '%s' 'not-json'
"#,
        )
        .expect("script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");

        let provider = LocalSidecarDiarizationProvider::new(
            script_path.clone(),
            Vec::new(),
            "pyannote",
            None,
            None,
        );
        let error = provider
            .diarize(DiarizationRequest {
                session_id: uuid::Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0")
                    .expect("uuid"),
                audio: meeting_provider_api::AudioReference {
                    path: temp_dir.path().join("audio.wav"),
                    description: None,
                },
                transcript: Vec::new(),
            })
            .await
            .expect_err("must fail");

        assert!(matches!(error.error, ProviderError::MalformedResponse(_)));
    }
}
