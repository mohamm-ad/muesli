use meeting_domain::{ActionItem, MeetingInsights, MeetingSession, TranscriptEvent};
use regex::Regex;

const MANAGED_SECTIONS: [&str; 4] = ["summary", "decisions", "action-items", "transcript"];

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

    format!(
        "{frontmatter}\n# {title}\n\n## Summary\n{summary}\n\n## Decisions\n{decisions}\n\n## Action Items\n{action_items}\n\n## Transcript\n{transcript}\n",
        frontmatter = render_frontmatter(session),
        title = session.title,
        summary = managed_block("summary", &insights.summary),
        decisions = managed_block("decisions", &render_decisions(&insights.decisions)),
        action_items = managed_block("action-items", &render_action_items(&insights.action_items)),
        transcript = managed_block("transcript", &transcript_body),
    )
}

pub fn regenerate_note(
    existing: &str,
    session: &MeetingSession,
    insights: &MeetingInsights,
    transcript: &[TranscriptEvent],
) -> String {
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

    updated =
        replace_block(&updated, "summary", &insights.summary).unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        "decisions",
        &render_decisions(&insights.decisions),
    )
    .unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        "action-items",
        &render_action_items(&insights.action_items),
    )
    .unwrap_or_else(|| fresh.clone());
    updated = replace_block(
        &updated,
        "transcript",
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
        .map(|provider| provider.provider.clone());
    let diarization_model = session
        .provider_profile
        .diarization
        .as_ref()
        .map(|provider| provider.model.clone());

    format!(
        "---\nsession_id: {session_id}\ntitle: {title}\nslug: {slug}\nstarted_at: {started_at}\nended_at: {ended_at}\nstatus: {status}\nparticipants: {participants}\ntranscription_provider: {transcription_provider}\ntranscription_model: {transcription_model}\ndiarization_provider: {diarization_provider}\ndiarization_model: {diarization_model}\nsummarization_provider: {summarization_provider}\nsummarization_model: {summarization_model}\nartifact_dir: {artifact_dir}\n---",
        session_id = yaml_value(&session.id.to_string()),
        title = yaml_value(&session.title),
        slug = yaml_value(&session.slug),
        started_at = yaml_value(&session.started_at.to_rfc3339()),
        ended_at = yaml_value(&session.ended_at.map(|value| value.to_rfc3339())),
        status = yaml_value(&session.status),
        participants = yaml_value(&session.participants),
        transcription_provider = yaml_value(&session.provider_profile.transcription.provider),
        transcription_model = yaml_value(&session.provider_profile.transcription.model),
        diarization_provider = yaml_value(&diarization_provider),
        diarization_model = yaml_value(&diarization_model),
        summarization_provider = yaml_value(&session.provider_profile.summarization.provider),
        summarization_model = yaml_value(&session.provider_profile.summarization.model),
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
    Some(regex.replace(existing, replacement).into_owned())
}

fn yaml_value<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("yaml-safe serialization")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use insta::assert_snapshot;
    use meeting_domain::{
        CredentialReference, ProviderKind, ProviderProfile, ProviderSelection, SessionStatus,
        SummaryTemplate, TranscriptSource, TranscriptState, VerificationStatus,
    };
    use std::path::PathBuf;

    fn sample_session() -> MeetingSession {
        MeetingSession {
            id: uuid::Uuid::parse_str("78c0cb6f-7383-4caf-b5f4-2d26a1796f67").expect("uuid"),
            title: "Weekly Sync".into(),
            slug: "weekly-sync".into(),
            started_at: Utc
                .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                .single()
                .expect("timestamp"),
            ended_at: Some(
                Utc.with_ymd_and_hms(2026, 3, 16, 21, 30, 0)
                    .single()
                    .expect("timestamp"),
            ),
            participants: vec!["Alex".into(), "Sam".into()],
            capture: meeting_domain::CapturePlan::default(),
            provider_profile: ProviderProfile {
                name: "default".into(),
                transcription: ProviderSelection {
                    provider: ProviderKind::OpenAi,
                    model: "gpt-4o-transcribe".into(),
                    credential: CredentialReference::Environment {
                        variable: "OPENAI_API_KEY".into(),
                    },
                },
                diarization: Some(ProviderSelection {
                    provider: ProviderKind::Deepgram,
                    model: "nova-3".into(),
                    credential: CredentialReference::Environment {
                        variable: "DEEPGRAM_API_KEY".into(),
                    },
                }),
                summarization: ProviderSelection {
                    provider: ProviderKind::Anthropic,
                    model: "claude-3-7-sonnet-latest".into(),
                    credential: CredentialReference::Environment {
                        variable: "ANTHROPIC_API_KEY".into(),
                    },
                },
                template: SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary, decisions, and action items.".into(),
                },
                verification: VerificationStatus::Unchecked,
            },
            artifact_dir: PathBuf::from("/tmp/repo/Meetings/2026/03/16/weekly-sync"),
            status: SessionStatus::Finalized,
            retention: meeting_domain::RetentionPolicy::default(),
        }
    }

    fn sample_insights() -> MeetingInsights {
        MeetingInsights {
            summary: "The team agreed to ship the transcript regeneration flow in the next sprint."
                .into(),
            decisions: vec![
                "Keep markdown files as the source of truth.".into(),
                "Treat diarization as a post-call quality step.".into(),
            ],
            action_items: vec![ActionItem {
                owner: Some("Alex".into()),
                text: "Draft the provider verification UI.".into(),
                due: Some("2026-03-20".into()),
            }],
        }
    }

    fn sample_transcript() -> Vec<TranscriptEvent> {
        vec![
            TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 2_200,
                text: "Let's keep the note as a markdown file.".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.99),
                source: TranscriptSource::PostProcessed,
                state: TranscriptState::Final,
            },
            TranscriptEvent {
                utterance_id: "utt-2".into(),
                start_ms: 2_300,
                end_ms: 5_100,
                text: "That makes reruns and automation a lot easier.".into(),
                speaker_label: Some("Sam".into()),
                confidence: Some(0.98),
                source: TranscriptSource::PostProcessed,
                state: TranscriptState::Final,
            },
        ]
    }

    #[test]
    fn render_note_snapshot_is_stable() {
        let rendered = render_note(&sample_session(), &sample_insights(), &sample_transcript());

        assert_snapshot!(
            rendered,
            @r###"
            ---
            session_id: "78c0cb6f-7383-4caf-b5f4-2d26a1796f67"
            title: "Weekly Sync"
            slug: "weekly-sync"
            started_at: "2026-03-16T21:00:00+00:00"
            ended_at: "2026-03-16T21:30:00+00:00"
            status: "finalized"
            participants: ["Alex","Sam"]
            transcription_provider: "open-ai"
            transcription_model: "gpt-4o-transcribe"
            diarization_provider: "deepgram"
            diarization_model: "nova-3"
            summarization_provider: "anthropic"
            summarization_model: "claude-3-7-sonnet-latest"
            artifact_dir: "/tmp/repo/Meetings/2026/03/16/weekly-sync"
            ---
            # Weekly Sync

            ## Summary
            <!-- managed:summary:start -->
            The team agreed to ship the transcript regeneration flow in the next sprint.
            <!-- managed:summary:end -->

            ## Decisions
            <!-- managed:decisions:start -->
            - Keep markdown files as the source of truth.
            - Treat diarization as a post-call quality step.
            <!-- managed:decisions:end -->

            ## Action Items
            <!-- managed:action-items:start -->
            - [ ] Alex: Draft the provider verification UI. (due: 2026-03-20)
            <!-- managed:action-items:end -->

            ## Transcript
            <!-- managed:transcript:start -->
            - [00:00.000 - 00:02.200] Alex: Let's keep the note as a markdown file.
            - [00:02.300 - 00:05.100] Sam: That makes reruns and automation a lot easier.
            <!-- managed:transcript:end -->
            "###
        );
    }

    #[test]
    fn regenerate_preserves_user_authored_sections() {
        let existing = format!(
            "{}\n## Links\n- keep this external link\n",
            render_note(&sample_session(), &sample_insights(), &sample_transcript())
        );

        let updated = regenerate_note(
            &existing,
            &sample_session(),
            &MeetingInsights {
                summary: "Updated summary".into(),
                ..sample_insights()
            },
            &sample_transcript(),
        );

        assert!(updated.contains("## Links\n- keep this external link"));
        assert!(updated.contains("Updated summary"));
    }
}
