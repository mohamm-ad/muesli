use meeting_domain::{CredentialReference, ProviderKind, ProviderSelection};

pub const DEFAULT_SUMMARY_MODEL: &str = "llama3.2";

pub fn summary_selection() -> ProviderSelection {
    ProviderSelection {
        provider: ProviderKind::Ollama,
        model: DEFAULT_SUMMARY_MODEL.into(),
        credential: CredentialReference::NotRequired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_summary_requires_no_secret_reference() {
        assert!(matches!(
            summary_selection().credential,
            CredentialReference::NotRequired
        ));
    }
}
