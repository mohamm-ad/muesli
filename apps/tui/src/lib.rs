use ratatui::{
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

#[derive(Debug, Clone)]
pub struct DashboardState {
    pub active_profile: String,
    pub output_root: String,
    pub modes: Vec<String>,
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
    .block(Block::default().borders(Borders::ALL).title("Status"));

    let details = Paragraph::new(vec![
        Line::from(format!("Active profile: {}", state.active_profile)),
        Line::from(format!("Output root: {}", state.output_root)),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Configuration"),
    );

    let modes = List::new(
        state
            .modes
            .iter()
            .map(|mode| ListItem::new(mode.clone()))
            .collect::<Vec<_>>(),
    )
    .block(Block::default().borders(Borders::ALL).title("Modes"));

    frame.render_widget(header, layout[0]);
    frame.render_widget(details, layout[1]);
    frame.render_widget(modes, layout[2]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn dashboard_renders_foundation_state() {
        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = DashboardState {
            active_profile: "default".into(),
            output_root: "/tmp/meetings".into(),
            modes: vec![
                "Hybrid local-first".into(),
                "Post-call diarization".into(),
                "Markdown export".into(),
            ],
        };

        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .expect("draw succeeds");
    }
}
