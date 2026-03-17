use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};

pub const DEFAULT_SUMMARY_MODEL: &str = "claude-3-7-sonnet-latest";

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Anthropic,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::Environment {
            variable: "ANTHROPIC_API_KEY".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_summary_default_is_stable() {
        assert_eq!(summary_selection().model, DEFAULT_SUMMARY_MODEL);
    }
}
