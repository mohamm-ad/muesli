use meeting_capture_core::{
    CaptureBackend, CaptureBackendDescriptor, CapturePermissionState, CaptureProbe,
    CaptureSourceKind, CaptureTransport,
};
use std::path::{Path, PathBuf};

pub const HELPER_BINARY_NAME: &str = "muesli-capture-macos-helper";
const BUILT_HELPER_PATH: Option<&str> = option_env!("MEETING_CAPTURE_MACOS_HELPER_BUILT_PATH");

pub struct MacOsCaptureBackend;

pub fn built_helper_path() -> Option<PathBuf> {
    BUILT_HELPER_PATH
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

pub fn preferred_helper_path() -> Option<PathBuf> {
    built_helper_path().or_else(|| find_in_path(Path::new(HELPER_BINARY_NAME)))
}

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
            notes: "Helper-driven macOS capture using Core Audio system-audio taps plus AVAudioEngine microphone capture.",
            live_capture: true,
            transport: CaptureTransport::ArtifactBacked,
            supported_sources: vec![
                CaptureSourceKind::SystemAudio,
                CaptureSourceKind::Microphone,
            ],
        }
    }

    fn probe(&self) -> CaptureProbe {
        let helper_available = preferred_helper_path().is_some();
        CaptureProbe {
            backend_id: self.backend_id().into(),
            platform: "macOS".into(),
            helper_binary_name: self.helper_binary_name().into(),
            supported: cfg!(target_os = "macos"),
            helper_available,
            live_capture: true,
            transport: CaptureTransport::ArtifactBacked,
            supports_system_audio: true,
            supports_microphone: true,
            system_audio_access: if helper_available {
                CapturePermissionState::NotDetermined
            } else {
                CapturePermissionState::Unsupported
            },
            microphone_access: if helper_available {
                CapturePermissionState::NotDetermined
            } else {
                CapturePermissionState::Unsupported
            },
            detail: if helper_available {
                "macOS Core Audio capture helper binary is available".into()
            } else {
                "macOS Core Audio capture helper binary was not found".into()
            },
        }
    }
}

fn find_in_path(command: &Path) -> Option<PathBuf> {
    if command.is_absolute() {
        return command.exists().then(|| command.to_path_buf());
    }

    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .map(|path| path.join(command))
        .find(|path| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_descriptor_mentions_helper() {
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
        assert_eq!(probe.platform, "macOS");
    }

    #[test]
    fn built_helper_path_is_optional() {
        let path = built_helper_path();
        if let Some(path) = path {
            assert!(path.exists());
        }
    }
}
