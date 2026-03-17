use ratatui::{
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

#[derive(Debug, Clone)]
pub struct DashboardState {
    pub config_path: String,
    pub socket_path: String,
    pub busy: bool,
    pub active_profile: String,
    pub recent_sessions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ImportSessionViewState {
    pub title: String,
    pub slug: String,
    pub transcript_path: String,
    pub audio_path: String,
    pub profile_name: String,
    pub template_id: String,
}

#[derive(Debug, Clone)]
pub struct SessionsViewState {
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SessionDetailViewState {
    pub title: String,
    pub status: String,
    pub source: String,
    pub note_path: String,
    pub transcript_path: String,
    pub transcript_preview: Vec<String>,
}

pub fn render_dashboard(frame: &mut Frame, state: &DashboardState) {
    let layout = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(5),
        Constraint::Min(3),
    ])
    .split(frame.area());

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "oss-meeting-tui",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  files first, app second"),
    ]))
    .block(Block::default().borders(Borders::ALL).title("Dashboard"));

    let details = Paragraph::new(vec![
        Line::from(format!("Config: {}", state.config_path)),
        Line::from(format!("Socket: {}", state.socket_path)),
        Line::from(format!("Busy: {}", state.busy)),
        Line::from(format!("Active profile: {}", state.active_profile)),
    ])
    .block(Block::default().borders(Borders::ALL).title("Status"));

    let sessions = List::new(
        state
            .recent_sessions
            .iter()
            .map(|session| ListItem::new(session.clone()))
            .collect::<Vec<_>>(),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Recent Sessions"),
    );

    frame.render_widget(header, layout[0]);
    frame.render_widget(details, layout[1]);
    frame.render_widget(sessions, layout[2]);
}

pub fn render_import_session(frame: &mut Frame, state: &ImportSessionViewState) {
    let body = Paragraph::new(vec![
        Line::from(format!("Title: {}", state.title)),
        Line::from(format!("Slug: {}", state.slug)),
        Line::from(format!("Transcript: {}", state.transcript_path)),
        Line::from(format!("Audio: {}", state.audio_path)),
        Line::from(format!("Profile: {}", state.profile_name)),
        Line::from(format!("Template: {}", state.template_id)),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Import Session"),
    );
    frame.render_widget(body, frame.area());
}

pub fn render_sessions(frame: &mut Frame, state: &SessionsViewState) {
    let sessions = List::new(
        state
            .sessions
            .iter()
            .map(|session| ListItem::new(session.clone()))
            .collect::<Vec<_>>(),
    )
    .block(Block::default().borders(Borders::ALL).title("Sessions"));
    frame.render_widget(sessions, frame.area());
}

pub fn render_session_detail(frame: &mut Frame, state: &SessionDetailViewState) {
    let layout = Layout::vertical([Constraint::Length(6), Constraint::Min(4)]).split(frame.area());
    let summary = Paragraph::new(vec![
        Line::from(format!("Title: {}", state.title)),
        Line::from(format!("Status: {}", state.status)),
        Line::from(format!("Source: {}", state.source)),
        Line::from(format!("Note: {}", state.note_path)),
        Line::from(format!("Transcript: {}", state.transcript_path)),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Session Detail"),
    );
    let transcript = List::new(
        state
            .transcript_preview
            .iter()
            .map(|line| ListItem::new(line.clone()))
            .collect::<Vec<_>>(),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Transcript Preview"),
    );

    frame.render_widget(summary, layout[0]);
    frame.render_widget(transcript, layout[1]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn dashboard_renders_foundation_state() {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = DashboardState {
            config_path: "/tmp/config.toml".into(),
            socket_path: "/tmp/daemon.sock".into(),
            busy: false,
            active_profile: "default".into(),
            recent_sessions: vec!["2026-03-16 Weekly Sync".into()],
        };

        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .expect("draw succeeds");
    }

    #[test]
    fn import_view_renders() {
        let backend = TestBackend::new(100, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = ImportSessionViewState {
            title: "Weekly Sync".into(),
            slug: "weekly-sync".into(),
            transcript_path: "/tmp/sample.srt".into(),
            audio_path: "/tmp/audio.wav".into(),
            profile_name: "default".into(),
            template_id: "default".into(),
        };

        terminal
            .draw(|frame| render_import_session(frame, &state))
            .expect("draw succeeds");
    }

    #[test]
    fn sessions_view_renders() {
        let backend = TestBackend::new(100, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = SessionsViewState {
            sessions: vec!["Weekly Sync".into(), "Design Review".into()],
        };

        terminal
            .draw(|frame| render_sessions(frame, &state))
            .expect("draw succeeds");
    }

    #[test]
    fn session_detail_view_renders() {
        let backend = TestBackend::new(100, 16);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = SessionDetailViewState {
            title: "Weekly Sync".into(),
            status: "finalized".into(),
            source: "imported-transcript".into(),
            note_path: "/tmp/note.md".into(),
            transcript_path: "/tmp/transcript.jsonl".into(),
            transcript_preview: vec!["Alex: We should keep notes in markdown.".into()],
        };

        terminal
            .draw(|frame| render_session_detail(frame, &state))
            .expect("draw succeeds");
    }
}
