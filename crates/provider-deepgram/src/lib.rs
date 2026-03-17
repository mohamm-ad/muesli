use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "nova-3";
pub const DEFAULT_DIARIZATION_MODEL: &str = "nova-3";

pub fn transcription_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Deepgram,
        model: DEFAULT_TRANSCRIPTION_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "DEEPGRAM_API_KEY".into(),
        },
    }
}

pub fn diarization_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Deepgram,
        model: DEFAULT_DIARIZATION_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "DEEPGRAM_API_KEY".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepgram_defaults_share_the_same_model_today() {
        assert_eq!(transcription_selection().model, "nova-3");
        assert_eq!(diarization_selection().model, "nova-3");
    }
}
