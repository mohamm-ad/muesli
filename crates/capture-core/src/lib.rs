use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureSourceKind {
    SystemAudio,
    Microphone,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NormalizedAudioChunk {
    pub sample_rate_hz: u32,
    pub source: CaptureSourceKind,
    pub samples: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureBackendDescriptor {
    pub backend_id: &'static str,
    pub platform: &'static str,
    pub helper_binary_name: &'static str,
    pub notes: &'static str,
    pub live_capture: bool,
    #[serde(default)]
    pub transport: CaptureTransport,
    pub supported_sources: Vec<CaptureSourceKind>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureTransport {
    StreamingChunks,
    ArtifactBacked,
}

impl Default for CaptureTransport {
    fn default() -> Self {
        Self::StreamingChunks
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureProbe {
    pub backend_id: String,
    pub platform: String,
    pub helper_binary_name: String,
    pub supported: bool,
    pub helper_available: bool,
    pub live_capture: bool,
    #[serde(default)]
    pub transport: CaptureTransport,
    pub supports_system_audio: bool,
    pub supports_microphone: bool,
    #[serde(alias = "screen_capture_access")]
    pub system_audio_access: CapturePermissionState,
    pub microphone_access: CapturePermissionState,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CapturePermissionState {
    Granted,
    Denied,
    NotDetermined,
    NotRequired,
    Unsupported,
}

pub trait CaptureBackend {
    fn backend_id(&self) -> &'static str;
    fn helper_binary_name(&self) -> &'static str;
    fn describe(&self) -> CaptureBackendDescriptor;
    fn probe(&self) -> CaptureProbe;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CaptureHelperCommand {
    Probe,
    StartCapture {
        include_system_audio: bool,
        include_microphone: bool,
        artifact_dir: PathBuf,
        retain_debug_artifacts: bool,
    },
    StopCapture,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum CaptureHelperEvent {
    Probed {
        probe: CaptureProbe,
    },
    Ready {
        backend_id: String,
        detail: String,
    },
    AudioChunk {
        chunk: CaptureAudioChunk,
    },
    Meter {
        source: CaptureSourceKind,
        peak: f32,
        sequence: u64,
    },
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AudioEncoding {
    PcmS16Le,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptureAudioChunk {
    pub source: CaptureSourceKind,
    pub sequence: u64,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub encoding: AudioEncoding,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub audio_base64: String,
}

impl CaptureAudioChunk {
    pub fn from_pcm_s16le(
        source: CaptureSourceKind,
        sequence: u64,
        sample_rate_hz: u32,
        channels: u16,
        start_ms: u64,
        duration_ms: u64,
        bytes: &[u8],
    ) -> Self {
        Self {
            source,
            sequence,
            sample_rate_hz,
            channels,
            encoding: AudioEncoding::PcmS16Le,
            start_ms,
            duration_ms,
            audio_base64: BASE64.encode(bytes),
        }
    }

    pub fn decode_audio(&self) -> Result<Vec<u8>, CaptureError> {
        BASE64
            .decode(&self.audio_base64)
            .map_err(|error| CaptureError::Protocol(error.to_string()))
    }
}

pub async fn write_helper_command(
    writer: &mut (impl AsyncWrite + Unpin),
    command: &CaptureHelperCommand,
) -> Result<(), CaptureError> {
    let encoded = serde_json::to_string(command)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_helper_command(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<CaptureHelperCommand, CaptureError> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).await?;
    if bytes == 0 {
        return Err(CaptureError::Protocol("connection closed".into()));
    }
    Ok(serde_json::from_str(line.trim_end())?)
}

pub async fn write_helper_event(
    writer: &mut (impl AsyncWrite + Unpin),
    event: &CaptureHelperEvent,
) -> Result<(), CaptureError> {
    let encoded = serde_json::to_string(event)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_helper_event(
    reader: &mut (impl AsyncBufRead + Unpin),
) -> Result<CaptureHelperEvent, CaptureError> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).await?;
    if bytes == 0 {
        return Err(CaptureError::Protocol("connection closed".into()));
    }
    Ok(serde_json::from_str(line.trim_end())?)
}

pub fn normalize_interleaved_i16_to_mono(samples: &[i16], channels: usize) -> Vec<f32> {
    assert!(channels > 0, "channels must be greater than zero");

    samples
        .chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|sample| i32::from(*sample)).sum();
            let average = sum as f32 / frame.len() as f32;
            average / i16::MAX as f32
        })
        .collect()
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("capture io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("capture json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("capture protocol error: {0}")]
    Protocol(String),
    #[error("capture backend is not implemented yet: {0}")]
    NotImplemented(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;
    use serde_json::json;

    #[test]
    fn normalizes_interleaved_frames_to_mono() {
        let mono = normalize_interleaved_i16_to_mono(&[10_000, -10_000, 20_000, 20_000], 2);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.0).abs() < f32::EPSILON);
        assert!(mono[1] > 0.6);
    }

    #[test]
    fn audio_chunk_round_trips_bytes() {
        let chunk = CaptureAudioChunk::from_pcm_s16le(
            CaptureSourceKind::Microphone,
            3,
            16_000,
            1,
            250,
            250,
            &[1, 2, 3, 4],
        );

        assert_eq!(chunk.decode_audio().expect("decode"), vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn helper_protocol_round_trips() {
        let (client, server) = tokio::io::duplex(1024);
        let (mut reader, mut writer) = tokio::io::split(client);
        let (mut server_reader, mut server_writer) = tokio::io::split(server);

        let command = CaptureHelperCommand::StartCapture {
            include_system_audio: true,
            include_microphone: false,
            artifact_dir: PathBuf::from("/tmp/capture-artifacts"),
            retain_debug_artifacts: true,
        };
        let event = CaptureHelperEvent::Probed {
            probe: CaptureProbe {
                backend_id: "macos".into(),
                platform: "macOS".into(),
                helper_binary_name: "museli-capture-macos-helper".into(),
                supported: true,
                helper_available: true,
                live_capture: true,
                transport: CaptureTransport::ArtifactBacked,
                supports_system_audio: true,
                supports_microphone: true,
                system_audio_access: CapturePermissionState::Granted,
                microphone_access: CapturePermissionState::Granted,
                detail: "ready".into(),
            },
        };
        let command_for_task = command.clone();
        let event_for_task = event.clone();

        let write_task = tokio::spawn(async move {
            write_helper_command(&mut writer, &command_for_task)
                .await
                .expect("command");
            write_helper_event(&mut server_writer, &event_for_task)
                .await
                .expect("event");
        });

        let mut command_reader = BufReader::new(&mut server_reader);
        let mut event_reader = BufReader::new(&mut reader);
        let received_command = read_helper_command(&mut command_reader)
            .await
            .expect("read command");
        let received_event = read_helper_event(&mut event_reader)
            .await
            .expect("read event");

        write_task.await.expect("task");
        assert_eq!(received_command, command);
        assert_eq!(received_event, event);
    }

    #[test]
    fn legacy_probe_payload_defaults_transport_and_aliases_permission_name() {
        let decoded: CaptureProbe = serde_json::from_value(json!({
            "backend_id": "legacy-macos",
            "platform": "macOS",
            "helper_binary_name": "legacy-helper",
            "supported": true,
            "helper_available": true,
            "live_capture": true,
            "supports_system_audio": true,
            "supports_microphone": true,
            "screen_capture_access": "granted",
            "microphone_access": "granted",
            "detail": "legacy helper"
        }))
        .expect("legacy probe decodes");

        assert_eq!(decoded.transport, CaptureTransport::StreamingChunks);
        assert_eq!(decoded.system_audio_access, CapturePermissionState::Granted);
    }
}
