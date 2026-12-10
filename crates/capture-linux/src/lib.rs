use meeting_capture_core::{
    CaptureBackend, CaptureBackendDescriptor, CapturePermissionState, CaptureProbe,
    CaptureSourceKind, CaptureTransport,
};
use std::path::Path;

pub const HELPER_BINARY_NAME: &str = "muesli-capture-linux-helper";

pub struct LinuxCaptureBackend;

impl CaptureBackend for LinuxCaptureBackend {
    fn backend_id(&self) -> &'static str {
        "linux"
    }

    fn helper_binary_name(&self) -> &'static str {
        HELPER_BINARY_NAME
    }

    fn describe(&self) -> CaptureBackendDescriptor {
        CaptureBackendDescriptor {
            backend_id: self.backend_id(),
            platform: "Linux",
            helper_binary_name: self.helper_binary_name(),
            notes: "Helper-driven Linux capture with PipeWire/PulseAudio source selection plus microphone input.",
            live_capture: true,
            transport: CaptureTransport::StreamingChunks,
            supported_sources: vec![
                CaptureSourceKind::SystemAudio,
                CaptureSourceKind::Microphone,
            ],
        }
    }

    fn probe(&self) -> CaptureProbe {
        let helper_available = command_available(Path::new(self.helper_binary_name()));
        CaptureProbe {
            backend_id: self.backend_id().into(),
            platform: "Linux".into(),
            helper_binary_name: self.helper_binary_name().into(),
            supported: cfg!(target_os = "linux"),
            helper_available,
            live_capture: true,
            transport: CaptureTransport::StreamingChunks,
            supports_system_audio: true,
            supports_microphone: true,
            system_audio_access: CapturePermissionState::NotRequired,
            microphone_access: CapturePermissionState::NotRequired,
            detail: if helper_available {
                "Linux helper binary is available".into()
            } else {
                "Linux helper binary was not found in PATH".into()
            },
        }
    }
}

fn command_available(command: &Path) -> bool {
    if command.is_absolute() {
        return command.exists();
    }

    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .any(|path| path.join(command).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_descriptor_mentions_loopback_stack() {
        assert!(LinuxCaptureBackend.describe().live_capture);
        assert_eq!(
            LinuxCaptureBackend.describe().helper_binary_name,
            HELPER_BINARY_NAME
        );
    }

    #[test]
    fn probe_reports_helper_name() {
        let probe = LinuxCaptureBackend.probe();
        assert_eq!(probe.backend_id, "linux");
        assert_eq!(probe.helper_binary_name, HELPER_BINARY_NAME);
        assert_eq!(probe.platform, "Linux");
    }
}
