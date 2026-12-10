use meeting_capture_core::{
    read_helper_command, write_helper_event, CaptureAudioChunk, CaptureHelperCommand,
    CaptureHelperEvent, CapturePermissionState, CaptureProbe, CaptureSourceKind, CaptureTransport,
};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::{sleep, Duration};

const SAMPLE_RATE_HZ: u32 = 16_000;
const CHANNELS: u16 = 1;
const CHUNK_MS: u64 = 250;
const BYTES_PER_SAMPLE: usize = 2;
const FIXTURE_ENV: &str = "MUESLI_CAPTURE_FIXTURE_PCM";
const LEGACY_FIXTURE_ENV: &str = "OSS_MEETING_TUI_CAPTURE_FIXTURE_PCM";
const MIC_SOURCE_ENV: &str = "MUESLI_LINUX_MIC_SOURCE";
const LEGACY_MIC_SOURCE_ENV: &str = "OSS_MEETING_TUI_LINUX_MIC_SOURCE";
const SYSTEM_SOURCE_ENV: &str = "MUESLI_LINUX_SYSTEM_SOURCE";
const LEGACY_SYSTEM_SOURCE_ENV: &str = "OSS_MEETING_TUI_LINUX_SYSTEM_SOURCE";

#[derive(Debug)]
struct SourcePacket {
    source: CaptureSourceKind,
    sequence: u64,
    start_ms: u64,
    duration_ms: u64,
    bytes: Vec<u8>,
    peak: f32,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();

    let start = match read_helper_command(&mut reader).await? {
        CaptureHelperCommand::Probe => {
            write_helper_event(
                &mut stdout,
                &CaptureHelperEvent::Probed {
                    probe: capture_probe(),
                },
            )
            .await?;
            return Ok(());
        }
        CaptureHelperCommand::StartCapture {
            include_system_audio,
            include_microphone,
            artifact_dir: _,
            retain_debug_artifacts: _,
        } => (include_system_audio, include_microphone),
        CaptureHelperCommand::StopCapture => {
            write_helper_event(
                &mut stdout,
                &CaptureHelperEvent::Error {
                    message: "received stop before start".into(),
                },
            )
            .await?;
            return Ok(());
        }
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut children = Vec::new();
    if let Err(error) = spawn_source_tasks(start.0, start.1, tx, &mut children).await {
        for child in &mut children {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        write_helper_event(
            &mut stdout,
            &CaptureHelperEvent::Error {
                message: error.to_string(),
            },
        )
        .await?;
        return Ok(());
    }

    write_helper_event(
        &mut stdout,
        &CaptureHelperEvent::Ready {
            backend_id: "linux".into(),
            detail: "capture helper running".into(),
        },
    )
    .await?;

    loop {
        tokio::select! {
            maybe_packet = rx.recv() => {
                match maybe_packet {
                    Some(Ok(packet)) => {
                        let chunk = CaptureAudioChunk::from_pcm_s16le(
                            packet.source,
                            packet.sequence,
                            SAMPLE_RATE_HZ,
                            CHANNELS,
                            packet.start_ms,
                            packet.duration_ms,
                            &packet.bytes,
                        );
                        write_helper_event(&mut stdout, &CaptureHelperEvent::AudioChunk { chunk }).await?;
                        write_helper_event(
                            &mut stdout,
                            &CaptureHelperEvent::Meter {
                                source: packet.source,
                                peak: packet.peak,
                                sequence: packet.sequence,
                            },
                        )
                        .await?;
                    }
                    Some(Err(message)) => {
                        write_helper_event(&mut stdout, &CaptureHelperEvent::Error { message }).await?;
                        break;
                    }
                    None => break,
                }
            }
            command = read_helper_command(&mut reader) => {
                match command {
                    Ok(CaptureHelperCommand::StopCapture) => break,
                    Ok(CaptureHelperCommand::Probe) => {
                        write_helper_event(
                            &mut stdout,
                            &CaptureHelperEvent::Warning {
                                message: "capture already started".into(),
                            },
                        )
                        .await?;
                    }
                    Ok(CaptureHelperCommand::StartCapture { .. }) => {
                        write_helper_event(
                            &mut stdout,
                            &CaptureHelperEvent::Warning {
                                message: "capture already started".into(),
                            },
                        )
                        .await?;
                    }
                    Err(error) if error.to_string().contains("connection closed") => break,
                    Err(error) => {
                        write_helper_event(
                            &mut stdout,
                            &CaptureHelperEvent::Error {
                                message: error.to_string(),
                            },
                        )
                        .await?;
                        break;
                    }
                }
            }
        }
    }

    for child in &mut children {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    write_helper_event(&mut stdout, &CaptureHelperEvent::Stopped).await?;
    Ok(())
}

fn capture_probe() -> CaptureProbe {
    let has_parecord = command_available("parecord");
    let has_ffmpeg = command_available("ffmpeg");
    let has_fixture =
        std::env::var_os(FIXTURE_ENV).is_some() || std::env::var_os(LEGACY_FIXTURE_ENV).is_some();
    let capture_tool_available = has_parecord || has_ffmpeg || has_fixture;
    let supported = cfg!(target_os = "linux") && capture_tool_available;
    let detail = if has_fixture {
        "Linux helper will stream fixture PCM for capture".into()
    } else if has_parecord {
        "Linux helper will use parecord for capture".into()
    } else if has_ffmpeg {
        "Linux helper will use ffmpeg -f pulse for capture".into()
    } else {
        "Linux capture requires `parecord` (PulseAudio/PipeWire) or `ffmpeg` on PATH".into()
    };

    CaptureProbe {
        backend_id: "linux".into(),
        platform: "Linux".into(),
        helper_binary_name: "muesli-capture-linux-helper".into(),
        supported,
        helper_available: true,
        live_capture: supported,
        transport: CaptureTransport::StreamingChunks,
        supports_system_audio: supported,
        supports_microphone: supported,
        system_audio_access: if supported {
            CapturePermissionState::NotRequired
        } else {
            CapturePermissionState::Unsupported
        },
        microphone_access: if supported {
            CapturePermissionState::NotRequired
        } else {
            CapturePermissionState::Unsupported
        },
        detail,
    }
}

async fn spawn_source_tasks(
    include_system_audio: bool,
    include_microphone: bool,
    tx: mpsc::UnboundedSender<Result<SourcePacket, String>>,
    children: &mut Vec<Child>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !include_system_audio && !include_microphone {
        return Err("at least one capture source must be enabled".into());
    }

    if let Some(fixture_path) =
        std::env::var_os(FIXTURE_ENV).or_else(|| std::env::var_os(LEGACY_FIXTURE_ENV))
    {
        let data = tokio::fs::read(PathBuf::from(fixture_path)).await?;
        if include_system_audio {
            tokio::spawn(stream_fixture(
                data.clone(),
                CaptureSourceKind::SystemAudio,
                tx.clone(),
            ));
        }
        if include_microphone {
            tokio::spawn(stream_fixture(data, CaptureSourceKind::Microphone, tx));
        }
        return Ok(());
    }

    if include_system_audio {
        let mut child = spawn_source_process(CaptureSourceKind::SystemAudio)?;
        let stdout = child.stdout.take().ok_or("system audio stdout missing")?;
        tokio::spawn(stream_pcm(
            stdout,
            CaptureSourceKind::SystemAudio,
            tx.clone(),
        ));
        children.push(child);
    }

    if include_microphone {
        let mut child = spawn_source_process(CaptureSourceKind::Microphone)?;
        let stdout = child.stdout.take().ok_or("microphone stdout missing")?;
        tokio::spawn(stream_pcm(stdout, CaptureSourceKind::Microphone, tx));
        children.push(child);
    }

    Ok(())
}

async fn stream_fixture(
    data: Vec<u8>,
    source: CaptureSourceKind,
    tx: mpsc::UnboundedSender<Result<SourcePacket, String>>,
) {
    let chunk_len = chunk_len_bytes();
    let mut sequence = 0u64;
    let mut start_ms = 0u64;

    for bytes in data.chunks(chunk_len).filter(|chunk| !chunk.is_empty()) {
        let packet = build_source_packet(source, &mut sequence, &mut start_ms, bytes.to_vec());
        if tx.send(Ok(packet)).is_err() {
            return;
        }
        sleep(Duration::from_millis(duration_for_bytes(bytes.len()))).await;
    }
}

fn spawn_source_process(source: CaptureSourceKind) -> Result<Child, Box<dyn std::error::Error>> {
    let source_name = match source {
        CaptureSourceKind::Microphone => std::env::var(MIC_SOURCE_ENV)
            .or_else(|_| std::env::var(LEGACY_MIC_SOURCE_ENV))
            .unwrap_or_else(|_| "default".into()),
        CaptureSourceKind::SystemAudio => std::env::var(SYSTEM_SOURCE_ENV)
            .or_else(|_| std::env::var(LEGACY_SYSTEM_SOURCE_ENV))
            .unwrap_or_else(|_| "@DEFAULT_MONITOR@".into()),
    };

    if command_available("parecord") {
        let mut command = Command::new("parecord");
        command
            .arg("--device")
            .arg(&source_name)
            .arg("--format=s16le")
            .arg("--rate")
            .arg(SAMPLE_RATE_HZ.to_string())
            .arg("--channels")
            .arg(CHANNELS.to_string())
            .arg("--raw")
            .arg("-")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped());
        return command.spawn().map_err(Into::into);
    }

    let mut command = Command::new("ffmpeg");
    command
        .arg("-loglevel")
        .arg("error")
        .arg("-f")
        .arg("pulse")
        .arg("-i")
        .arg(&source_name)
        .arg("-ac")
        .arg(CHANNELS.to_string())
        .arg("-ar")
        .arg(SAMPLE_RATE_HZ.to_string())
        .arg("-f")
        .arg("s16le")
        .arg("pipe:1")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    command.spawn().map_err(Into::into)
}

async fn stream_pcm(
    mut stdout: ChildStdout,
    source: CaptureSourceKind,
    tx: mpsc::UnboundedSender<Result<SourcePacket, String>>,
) {
    let mut sequence = 0u64;
    let mut start_ms = 0u64;
    let mut read_buffer = vec![0u8; chunk_len_bytes()];
    let mut pending = Vec::with_capacity(chunk_len_bytes() * 2);

    loop {
        match stdout.read(&mut read_buffer).await {
            Ok(0) => {
                match flush_pending_packet(&mut pending, source, &mut sequence, &mut start_ms) {
                    Ok(Some(packet)) => {
                        let _ = tx.send(Ok(packet));
                    }
                    Ok(None) => {}
                    Err(message) => {
                        let _ = tx.send(Err(message));
                    }
                }
                return;
            }
            Ok(read) => {
                pending.extend_from_slice(&read_buffer[..read]);
                for packet in
                    drain_completed_packets(&mut pending, source, &mut sequence, &mut start_ms)
                {
                    if tx.send(Ok(packet)).is_err() {
                        return;
                    }
                }
            }
            Err(error) => {
                let _ = tx.send(Err(format!("{source:?} capture read failed: {error}")));
                return;
            }
        }
    }
}

fn command_available(command: &str) -> bool {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .any(|path| path.join(command).exists())
}

fn chunk_len_bytes() -> usize {
    (SAMPLE_RATE_HZ as usize * BYTES_PER_SAMPLE * CHANNELS as usize * CHUNK_MS as usize) / 1000
}

fn drain_completed_packets(
    pending: &mut Vec<u8>,
    source: CaptureSourceKind,
    sequence: &mut u64,
    start_ms: &mut u64,
) -> Vec<SourcePacket> {
    let chunk_len = chunk_len_bytes();
    let mut packets = Vec::new();

    while pending.len() >= chunk_len {
        let bytes = pending.drain(..chunk_len).collect::<Vec<_>>();
        packets.push(build_source_packet(source, sequence, start_ms, bytes));
    }

    packets
}

fn flush_pending_packet(
    pending: &mut Vec<u8>,
    source: CaptureSourceKind,
    sequence: &mut u64,
    start_ms: &mut u64,
) -> Result<Option<SourcePacket>, String> {
    if pending.is_empty() {
        return Ok(None);
    }
    if pending.len() % BYTES_PER_SAMPLE != 0 {
        return Err(format!(
            "{source:?} capture ended with malformed PCM buffer ({} trailing bytes)",
            pending.len()
        ));
    }

    let bytes = std::mem::take(pending);
    Ok(Some(build_source_packet(source, sequence, start_ms, bytes)))
}

fn build_source_packet(
    source: CaptureSourceKind,
    sequence: &mut u64,
    start_ms: &mut u64,
    bytes: Vec<u8>,
) -> SourcePacket {
    let duration_ms = duration_for_bytes(bytes.len());
    let packet = SourcePacket {
        source,
        sequence: *sequence,
        start_ms: *start_ms,
        duration_ms,
        peak: pcm_peak(&bytes),
        bytes,
    };
    *sequence = sequence.saturating_add(1);
    *start_ms = start_ms.saturating_add(duration_ms);
    packet
}

fn duration_for_bytes(len: usize) -> u64 {
    ((len as u64) * 1000) / (SAMPLE_RATE_HZ as u64 * BYTES_PER_SAMPLE as u64 * CHANNELS as u64)
}

fn pcm_peak(bytes: &[u8]) -> f32 {
    bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .map(|sample| (sample as f32 / i16::MAX as f32).abs())
        .fold(0.0, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_completed_packets_uses_actual_chunk_duration() {
        let mut pending = vec![0u8; chunk_len_bytes() + chunk_len_bytes() / 2];
        let mut sequence = 0;
        let mut start_ms = 0;

        let packets = drain_completed_packets(
            &mut pending,
            CaptureSourceKind::SystemAudio,
            &mut sequence,
            &mut start_ms,
        );

        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].start_ms, 0);
        assert_eq!(packets[0].duration_ms, CHUNK_MS);
        assert_eq!(sequence, 1);
        assert_eq!(start_ms, CHUNK_MS);
        assert_eq!(pending.len(), chunk_len_bytes() / 2);
    }

    #[test]
    fn flush_pending_packet_rejects_odd_length_pcm() {
        let mut pending = vec![0u8; 3];
        let error =
            flush_pending_packet(&mut pending, CaptureSourceKind::Microphone, &mut 0, &mut 0)
                .expect_err("must reject odd buffers");

        assert!(error.contains("malformed PCM"));
    }

    #[test]
    fn flush_pending_packet_emits_short_final_chunk_with_correct_start() {
        let mut pending = vec![0u8; chunk_len_bytes() / 2];
        let mut sequence = 4;
        let mut start_ms = 750;

        let packet = flush_pending_packet(
            &mut pending,
            CaptureSourceKind::Microphone,
            &mut sequence,
            &mut start_ms,
        )
        .expect("flush succeeds")
        .expect("packet");

        assert_eq!(packet.sequence, 4);
        assert_eq!(packet.start_ms, 750);
        assert_eq!(packet.duration_ms, CHUNK_MS / 2);
        assert_eq!(sequence, 5);
        assert_eq!(start_ms, 750 + (CHUNK_MS / 2));
        assert!(pending.is_empty());
    }
}
