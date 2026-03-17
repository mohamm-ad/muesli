use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSourceKind {
    SystemAudio,
    Microphone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedAudioChunk {
    pub sample_rate_hz: u32,
    pub source: CaptureSourceKind,
    pub samples: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureBackendDescriptor {
    pub backend_id: &'static str,
    pub platform: &'static str,
    pub notes: &'static str,
    pub live_capture: bool,
    pub supported_sources: Vec<CaptureSourceKind>,
}

pub trait CaptureBackend {
    fn backend_id(&self) -> &'static str;
    fn describe(&self) -> CaptureBackendDescriptor;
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
    #[error("capture backend is not implemented yet: {0}")]
    NotImplemented(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_interleaved_frames_to_mono() {
        let mono = normalize_interleaved_i16_to_mono(&[10_000, -10_000, 20_000, 20_000], 2);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.0).abs() < f32::EPSILON);
        assert!(mono[1] > 0.6);
    }
}
