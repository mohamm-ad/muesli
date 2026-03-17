use meeting_capture_core::{
    CaptureBackend, CaptureBackendDescriptor, CaptureProbe, CaptureSourceKind,
};
use std::path::Path;

pub const HELPER_BINARY_NAME: &str = "meeting-capture-macos-helper";

pub struct MacOsCaptureBackend;

impl CaptureBackend for MacOsCaptureBackend {
    fn backend_id(&self) -> &'static str {
        "macos"
    }

    fn helper_binary_name(&self) -> &'static str {
        HELPER_BINARY_NAME
    }

    fn describe(&self) -> CaptureBackendDescriptor {
        CaptureBackendDescriptor {
            backend_id: self.backend_id(),
            platform: "macOS",
            helper_binary_name: self.helper_binary_name(),
            notes: "Helper-driven macOS capture using host audio inputs and optional loopback system audio devices.",
            live_capture: true,
            supported_sources: vec![
                CaptureSourceKind::SystemAudio,
                CaptureSourceKind::Microphone,
            ],
        }
    }

    fn probe(&self) -> CaptureProbe {
        let helper_available = command_available(Path::new(self.helper_binary_name()));
        CaptureProbe {
            backend_id: self.backend_id(),
            helper_binary_name: self.helper_binary_name(),
            helper_available,
            live_capture: true,
            supports_system_audio: true,
            supports_microphone: true,
            detail: if helper_available {
                "macOS helper binary is available".into()
            } else {
                "macOS helper binary was not found in PATH".into()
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
    fn backend_descriptor_mentions_screen_capturekit() {
        assert!(MacOsCaptureBackend.describe().live_capture);
        assert_eq!(
            MacOsCaptureBackend.describe().helper_binary_name,
            HELPER_BINARY_NAME
        );
    }

    #[test]
    fn probe_reports_helper_name() {
        let probe = MacOsCaptureBackend.probe();
        assert_eq!(probe.backend_id, "macos");
        assert_eq!(probe.helper_binary_name, HELPER_BINARY_NAME);
    }
}
