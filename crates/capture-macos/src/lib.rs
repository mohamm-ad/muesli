use meeting_capture_core::{CaptureBackend, CaptureBackendDescriptor, CaptureSourceKind};

pub struct MacOsCaptureBackend;

impl CaptureBackend for MacOsCaptureBackend {
    fn backend_id(&self) -> &'static str {
        "macos"
    }

    fn describe(&self) -> CaptureBackendDescriptor {
        CaptureBackendDescriptor {
            backend_id: self.backend_id(),
            platform: "macOS",
            notes: "Planned ScreenCaptureKit system audio capture plus microphone input.",
            live_capture: false,
            supported_sources: vec![
                CaptureSourceKind::SystemAudio,
                CaptureSourceKind::Microphone,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_descriptor_mentions_screen_capturekit() {
        assert!(MacOsCaptureBackend
            .describe()
            .notes
            .contains("ScreenCaptureKit"));
    }

    #[test]
    #[ignore = "requires a real host capture probe once the backend is implemented"]
    fn smoke_probe_placeholder() {
        let backend = MacOsCaptureBackend;
        assert_eq!(backend.backend_id(), "macos");
    }
}
