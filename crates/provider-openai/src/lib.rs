use meeting_domain::{
    CredentialReference, ProviderKind, ProviderProfile, ProviderSelection, SummaryTemplate,
    VerificationStatus,
};

pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-4o-transcribe";
pub const DEFAULT_SUMMARY_MODEL: &str = "gpt-4.1-mini";

pub fn default_profile(template: SummaryTemplate) -> ProviderProfile {
    ProviderProfile {
        name: "openai-default".into(),
        transcription: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
        },
        diarization: None,
        summarization: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: DEFAULT_SUMMARY_MODEL.into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
        },
        template,
        verification: VerificationStatus::Unchecked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_profile_uses_expected_defaults() {
        let profile = default_profile(SummaryTemplate {
            id: "default".into(),
            name: "Default".into(),
            system_prompt: "Summarize faithfully.".into(),
            output_instructions: "Return summary.".into(),
        });

        assert_eq!(profile.transcription.model, DEFAULT_TRANSCRIPTION_MODEL);
        assert_eq!(profile.summarization.model, DEFAULT_SUMMARY_MODEL);
    }
}
