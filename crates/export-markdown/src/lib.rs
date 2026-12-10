use meeting_domain::{ActionItem, MeetingInsights, MeetingSession, TranscriptEvent};
use regex::Regex;

pub const SUMMARY_SECTION: &str = "summary";
pub const DECISIONS_SECTION: &str = "decisions";
pub const ACTION_ITEMS_SECTION: &str = "action-items";
pub const TRANSCRIPT_SECTION: &str = "transcript";
pub const MANAGED_SECTIONS: [&str; 4] = [
    SUMMARY_SECTION,
    DECISIONS_SECTION,
    ACTION_ITEMS_SECTION,
    TRANSCRIPT_SECTION,
];

pub fn render_note(
    session: &MeetingSession,
    insights: &MeetingInsights,
    transcript: &[TranscriptEvent],
) -> String {
    let transcript_body = transcript
        .iter()
        .map(render_transcript_line)
        .collect::<Vec<_>>()
        .join("\n");

    if session.provider_profile.summarization.is_some() {
        format!(
            "{frontmatter}\n# {title}\n\n## Summary\n{summary}\n\n## Decisions\n{decisions}\n\n## Action Items\n{action_items}\n\n## Transcript\n{transcript}\n",
            frontmatter = render_frontmatter(session),
            title = session.title,
            summary = managed_block(SUMMARY_SECTION, &insights.summary),
            decisions = managed_block(DECISIONS_SECTION, &render_decisions(&insights.decisions)),
            action_items = managed_block(
                ACTION_ITEMS_SECTION,
                &render_action_items(&insights.action_items)
            ),
            transcript = managed_block(TRANSCRIPT_SECTION, &transcript_body),
        )
    } else {
        format!(
            "{frontmatter}\n# {title}\n\n## Transcript\n{transcript}\n",
            frontmatter = render_frontmatter(session),
            title = session.title,
            transcript = managed_block(TRANSCRIPT_SECTION, &transcript_body),
        )
    }
}

pub fn regenerate_note(
    existing: &str,
    session: &MeetingSession,
    insights: &MeetingInsights,
    transcript: &[TranscriptEvent],
) -> String {
    if session.provider_profile.summarization.is_none() {
        return render_note(session, insights, transcript);
    }

    let fresh = render_note(session, insights, transcript);
    if !MANAGED_SECTIONS
        .iter()
        .all(|section| has_block(existing, section))
    {
        return fresh;
    }

    let mut updated = match replace_frontmatter(existing, &render_frontmatter(session)) {
        Some(content) => content,
        None => return fresh,
    };

    updated = replace_block(&updated, SUMMARY_SECTION, &insights.summary)
        .unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        DECISIONS_SECTION,
        &render_decisions(&insights.decisions),
    )
    .unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        ACTION_ITEMS_SECTION,
        &render_action_items(&insights.action_items),
    )
    .unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        TRANSCRIPT_SECTION,
        &transcript
            .iter()
            .map(render_transcript_line)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap_or(fresh.clone());

    updated
}

fn render_frontmatter(session: &MeetingSession) -> String {
    let diarization_provider = session
        .provider_profile
        .diarization
        .as_ref()
        .map(|provider| provider.provider);
    let diarization_model = session
        .provider_profile
        .diarization
        .as_ref()
        .map(|provider| provider.model.clone());
    let import_format = session
        .import
        .as_ref()
        .map(|metadata| metadata.transcript_format.clone());
    let imported_transcript = session
        .import
        .as_ref()
        .map(|metadata| metadata.original_transcript_file_name.clone());
    let imported_audio = session
        .import
        .as_ref()
        .and_then(|metadata| metadata.original_audio_file_name.clone());

    let preset_id = session
        .selection_provenance
        .as_ref()
        .and_then(|provenance| provenance.preset_id.clone());
    let transcription_profile_id = session
        .selection_provenance
        .as_ref()
        .and_then(|provenance| provenance.transcription_profile_id.clone());
    let summarization_profile_id = session
        .selection_provenance
        .as_ref()
        .and_then(|provenance| provenance.summarization_profile_id.clone());
    let diarization_profile_id = session
        .selection_provenance
        .as_ref()
        .and_then(|provenance| provenance.diarization_profile_id.clone());
    let template_id = session
        .selection_provenance
        .as_ref()
        .map(|provenance| provenance.template_id.clone())
        .unwrap_or_else(|| session.provider_profile.template.id.clone());

    format!(
        "---\nformat_version: {format_version}\nsession_id: {session_id}\ntitle: {title}\nslug: {slug}\nstarted_at: {started_at}\nended_at: {ended_at}\nstatus: {status}\nsource: {source}\nparticipants: {participants}\nprofile_name: {profile_name}\nsource_preset_id: {source_preset_id}\ntranscription_profile_id: {transcription_profile_id}\nsummarization_profile_id: {summarization_profile_id}\ndiarization_profile_id: {diarization_profile_id}\ntemplate_id: {template_id}\ntranscription_provider: {transcription_provider}\ntranscription_model: {transcription_model}\ndiarization_provider: {diarization_provider}\ndiarization_model: {diarization_model}\nsummarization_provider: {summarization_provider}\nsummarization_model: {summarization_model}\ntranscript_format: {transcript_format}\noriginal_transcript_file_name: {original_transcript_file_name}\noriginal_audio_file_name: {original_audio_file_name}\nartifact_dir: {artifact_dir}\n---",
        format_version = yaml_value(&session.format_version),
        session_id = yaml_value(&session.id.to_string()),
        title = yaml_value(&session.title),
        slug = yaml_value(&session.slug),
        started_at = yaml_value(&session.started_at.to_rfc3339()),
        ended_at = yaml_value(&session.ended_at.as_ref().map(|value| value.to_rfc3339())),
        status = yaml_value(&session.status),
        source = yaml_value(&session.source),
        participants = yaml_value(&session.participants),
        profile_name = yaml_value(&session.provider_profile.name),
        source_preset_id = yaml_value(&preset_id),
        transcription_profile_id = yaml_value(&transcription_profile_id),
        summarization_profile_id = yaml_value(&summarization_profile_id),
        diarization_profile_id = yaml_value(&diarization_profile_id),
        template_id = yaml_value(&template_id),
        transcription_provider = yaml_value(&session.provider_profile.transcription.provider),
        transcription_model = yaml_value(&session.provider_profile.transcription.model),
        diarization_provider = yaml_value(&diarization_provider),
        diarization_model = yaml_value(&diarization_model),
        summarization_provider = yaml_value(
            &session
                .provider_profile
                .summarization
                .as_ref()
                .map(|selection| selection.provider)
        ),
        summarization_model = yaml_value(
            &session
                .provider_profile
                .summarization
                .as_ref()
                .map(|selection| selection.model.as_str())
        ),
        transcript_format = yaml_value(&import_format),
        original_transcript_file_name = yaml_value(&imported_transcript),
        original_audio_file_name = yaml_value(&imported_audio),
        artifact_dir = yaml_value(&session.artifact_dir.display().to_string()),
    )
}

fn render_decisions(decisions: &[String]) -> String {
    if decisions.is_empty() {
        return "- None captured.".into();
    }

    decisions
        .iter()
        .map(|decision| format!("- {decision}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_action_items(items: &[ActionItem]) -> String {
    if items.is_empty() {
        return "- [ ] None captured.".into();
    }

    items
        .iter()
        .map(|item| {
            let owner = item.owner.as_deref().unwrap_or("Unassigned");
            let due = item
                .due
                .as_ref()
                .map(|date| format!(" (due: {date})"))
                .unwrap_or_default();
            format!("- [ ] {owner}: {}{due}", item.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_transcript_line(event: &TranscriptEvent) -> String {
    let speaker = event.speaker_label.as_deref().unwrap_or("Unknown Speaker");
    format!(
        "- [{} - {}] {}: {}",
        format_timestamp(event.start_ms),
        format_timestamp(event.end_ms),
        speaker,
        event.text
    )
}

fn format_timestamp(ms: u64) -> String {
    let total_seconds = ms / 1_000;
    let milliseconds = ms % 1_000;
    let seconds = total_seconds % 60;
    let minutes = (total_seconds / 60) % 60;
    let hours = total_seconds / 3_600;

    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}.{milliseconds:03}")
    } else {
        format!("{minutes:02}:{seconds:02}.{milliseconds:03}")
    }
}

fn managed_block(name: &str, body: &str) -> String {
    format!("<!-- managed:{name}:start -->\n{body}\n<!-- managed:{name}:end -->")
}

fn has_block(content: &str, name: &str) -> bool {
    content.contains(&format!("<!-- managed:{name}:start -->"))
        && content.contains(&format!("<!-- managed:{name}:end -->"))
}

fn replace_frontmatter(existing: &str, frontmatter: &str) -> Option<String> {
    if !existing.starts_with("---\n") {
        return None;
    }

    let stripped = existing.strip_prefix("---\n")?;
    let end = stripped.find("\n---\n")?;
    let tail = &stripped[end + 5..];
    Some(format!("{frontmatter}\n{tail}"))
}

fn replace_block(existing: &str, name: &str, body: &str) -> Option<String> {
    let pattern = format!("(?s)<!-- managed:{name}:start -->.*?<!-- managed:{name}:end -->");
    let regex = Regex::new(&pattern).ok()?;
    let replacement = managed_block(name, body);
    Some(
        regex
            .replace(existing, regex::NoExpand(&replacement))
            .into_owned(),
    )
}

fn yaml_value<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("yaml-safe serialization")
}

#[cfg(test)]
mod tests {
    use super::*;
    use insta::assert_snapshot;
    use meeting_test_support::{
        read_fixture, sample_diarized_transcript, sample_finalized_session,
        sample_imported_session, sample_insights,
    };
    use std::fs;

    #[test]
    fn render_note_snapshot_is_stable() {
        let rendered = render_note(
            &sample_finalized_session(),
            &sample_insights(),
            &sample_diarized_transcript(),
        );

        assert_snapshot!(
            rendered,
            @r###"
            ---
            format_version: 4
            session_id: "78c0cb6f-7383-4caf-b5f4-2d26a1796f67"
            title: "Weekly Sync"
            slug: "weekly-sync"
            started_at: "2026-03-16T21:00:00+00:00"
            ended_at: "2026-03-16T21:30:00+00:00"
            status: "finalized"
            source: "live-capture"
            participants: []
            profile_name: "default"
            source_preset_id: null
            transcription_profile_id: null
            summarization_profile_id: null
            diarization_profile_id: null
            template_id: "default"
            transcription_provider: "open-ai"
            transcription_model: "gpt-4o-transcribe"
            diarization_provider: "deepgram"
            diarization_model: "nova-3"
            summarization_provider: "anthropic"
            summarization_model: "claude-3-7-sonnet-latest"
            transcript_format: null
            original_transcript_file_name: null
            original_audio_file_name: null
            artifact_dir: "/tmp/repo/Meetings/2026-03-16/weekly-sync"
            ---
            # Weekly Sync

            ## Summary
            <!-- managed:summary:start -->
            The team aligned on filesystem-first meeting notes.
            <!-- managed:summary:end -->

            ## Decisions
            <!-- managed:decisions:start -->
            - Ship a daemon plus TUI architecture.
            - Favor post-call diarization for final quality.
            <!-- managed:decisions:end -->

            ## Action Items
            <!-- managed:action-items:start -->
            - [ ] Alex: Prototype provider verification flows. (due: 2026-03-20)
            <!-- managed:action-items:end -->

            ## Transcript
            <!-- managed:transcript:start -->
            - [00:00.000 - 00:01.800] Alex: We should keep notes in markdown.
            - [00:01.900 - 00:03.700] Sam: That lets people run their own automations.
            <!-- managed:transcript:end -->
            "###
        );
    }

    #[test]
    fn render_note_matches_canonical_fixture() {
        let rendered = render_note(
            &sample_finalized_session(),
            &sample_insights(),
            &sample_diarized_transcript(),
        );

        assert_eq!(rendered, read_fixture("contracts/bundle/note.md"));
    }

    #[test]
    fn regenerate_preserves_user_authored_sections() {
        let existing = format!(
            "{}\n## Links\n- keep this external link\n",
            render_note(
                &sample_finalized_session(),
                &sample_insights(),
                &sample_diarized_transcript()
            )
        );

        let updated = regenerate_note(
            &existing,
            &sample_finalized_session(),
            &MeetingInsights {
                summary: "Updated summary".into(),
                ..sample_insights()
            },
            &sample_diarized_transcript(),
        );

        assert!(updated.contains("## Links\n- keep this external link"));
        assert!(updated.contains("Updated summary"));
    }

    #[test]
    fn render_note_makes_empty_sections_explicit() {
        let rendered = render_note(
            &sample_finalized_session(),
            &MeetingInsights {
                summary: "No structured outcomes yet.".into(),
                decisions: Vec::new(),
                action_items: Vec::new(),
            },
            &[],
        );

        assert!(rendered.contains("format_version: 4"));
        assert!(rendered.contains("- None captured."));
        assert!(rendered.contains("- [ ] None captured."));
        assert!(rendered
            .contains("<!-- managed:transcript:start -->\n\n<!-- managed:transcript:end -->"));
    }

    #[test]
    fn render_note_omits_summary_sections_when_summarization_is_disabled() {
        let mut session = sample_finalized_session();
        session.provider_profile.summarization = None;

        let rendered = render_note(&session, &sample_insights(), &sample_diarized_transcript());

        assert!(rendered.contains("## Transcript"));
        assert!(!rendered.contains("## Summary"));
        assert!(!rendered.contains("## Decisions"));
        assert!(!rendered.contains("## Action Items"));
        assert!(rendered.contains("summarization_provider: null"));
        assert!(rendered.contains("summarization_model: null"));
    }

    #[test]
    fn imported_note_frontmatter_contains_import_metadata() {
        let rendered = render_note(
            &sample_imported_session(),
            &sample_insights(),
            &sample_diarized_transcript(),
        );

        assert!(rendered.contains("source: \"imported-transcript-with-audio\""));
        assert!(rendered.contains("transcript_format: \"srt\""));
        assert!(rendered.contains("original_transcript_file_name: \"sample.srt\""));
        assert!(rendered.contains("original_audio_file_name: \"audio.wav\""));
    }

    #[test]
    fn regenerate_note_preserves_literal_dollar_signs() {
        let initial = render_note(
            &sample_finalized_session(),
            &sample_insights(),
            &sample_diarized_transcript(),
        );
        let updated = regenerate_note(
            &initial,
            &sample_finalized_session(),
            &MeetingInsights {
                summary: "Approved a $100k budget and $50/seat pricing ($1M target).".into(),
                decisions: vec!["Cap vendor spend at $25,000.".into()],
                action_items: vec![ActionItem {
                    owner: Some("Alex".into()),
                    text: "Reconcile the $0.50 variance with $finance.".into(),
                    due: None,
                }],
            },
            &sample_diarized_transcript(),
        );

        assert!(updated.contains("Approved a $100k budget and $50/seat pricing ($1M target)."));
        assert!(updated.contains("- Cap vendor spend at $25,000."));
        assert!(updated.contains("Reconcile the $0.50 variance with $finance."));
    }

    #[test]
    fn canonical_note_fixture_is_checked_in() {
        let fixture = meeting_test_support::fixture_path("contracts/bundle/note.md");
        assert!(fs::metadata(fixture).is_ok());
    }
}
