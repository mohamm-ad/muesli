use meeting_capture_core::{CaptureBackend, CaptureBackendDescriptor, CaptureSourceKind};

pub struct LinuxCaptureBackend;

impl CaptureBackend for LinuxCaptureBackend {
    fn backend_id(&self) -> &'static str {
        "linux"
    }

    fn describe(&self) -> CaptureBackendDescriptor {
        CaptureBackendDescriptor {
            backend_id: self.backend_id(),
            platform: "Linux",
            notes: "Planned PipeWire or PulseAudio loopback capture plus microphone input.",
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
    fn backend_descriptor_mentions_loopback_stack() {
        let notes = LinuxCaptureBackend.describe().notes;
        assert!(notes.contains("PipeWire") || notes.contains("PulseAudio"));
    }

    #[test]
    #[ignore = "requires a real host capture probe once the backend is implemented"]
    fn smoke_probe_placeholder() {
        let backend = LinuxCaptureBackend;
        assert_eq!(backend.backend_id(), "linux");
    }
}
