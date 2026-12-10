use ratatui::{
    layout::{Alignment, Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerItem {
    pub label: String,
    pub detail: String,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawerState {
    pub title: String,
    pub subtitle: String,
    pub cursor_offset: Option<u16>,
    pub items: Vec<DrawerItem>,
    pub footer_hint: String,
    pub open_step: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DashboardState {
    pub config_label: String,
    pub status_line: String,
    pub recording_badge: String,
    pub recording_badge_color: Color,
    pub left_title: String,
    pub preset_lines: Vec<String>,
    pub recent_session_lines: Vec<String>,
    pub panel_title: String,
    pub panel_lines: Vec<String>,
    pub setup_title: String,
    pub setup_lines: Vec<String>,
    pub verification_lines: Vec<String>,
    pub system_peak: f32,
    pub microphone_peak: f32,
    pub footer_hint: String,
    pub drawer: Option<DrawerState>,
}

pub fn render_dashboard(frame: &mut Frame, state: &DashboardState) {
    let area = frame.area();
    let header_height = if area.width < 110 { 4 } else { 3 };
    let footer_height = if area.width < 110 { 4 } else { 3 };
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(10),
            Constraint::Length(footer_height),
        ])
        .split(area);

    render_header(frame, root[0], state);
    render_body(frame, root[1], state);
    render_footer(frame, root[2], state);

    if let Some(drawer) = state.drawer.as_ref() {
        render_drawer(frame, area, drawer);
    }
}

pub fn render_startup_welcome(
    frame: &mut Frame,
    reveal_chars: usize,
    loader_step: usize,
    show_hint: bool,
) {
    const WIDE_WORDMARK: &[&str] = &[
        " __  __                  _  _ ",
        "|  \\/  |_   _  ___  ___ | |(_)",
        "| |\\/| | | | |/ _ \\/ __|| || |",
        "| |  | | |_| |  __/\\__ \\| || |",
        "|_|  |_|\\__,_|\\___||___/|_||_|",
    ];
    const NARROW_WORDMARK: &[&str] = &[
        " __  __",
        "|  \\/  |",
        "| |\\/| |  Muesli",
        "| |  | |",
        "|_|  |_|",
    ];
    let area = frame.area();
    let wordmark = if area.width < 72 {
        NARROW_WORDMARK
    } else {
        WIDE_WORDMARK
    };
    let subtitle = "artifact-first meeting capture";
    let loader = format!("opening control plane{}", ".".repeat(loader_step % 4));
    let hint = "Press any key to continue";
    let popup_width = if area.width < 72 {
        area.width.saturating_sub(4).max(30)
    } else {
        area.width.saturating_sub(8).clamp(52, 78)
    };
    let popup_height = 13_u16.min(area.height.saturating_sub(2)).max(10);

    let popup = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(popup_width),
            Constraint::Fill(1),
        ])
        .flex(Flex::Center)
        .split(area)[1];
    let popup = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(popup_height),
            Constraint::Fill(1),
        ])
        .flex(Flex::Center)
        .split(popup)[1];

    frame.render_widget(Clear, popup);

    let mut remaining = reveal_chars;
    let mut lines = wordmark
        .iter()
        .map(|line| reveal_wordmark_line(line, &mut remaining))
        .collect::<Vec<_>>();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        reveal_prefix(subtitle, &mut remaining),
        Style::default().fg(Color::Yellow),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        loader,
        Style::default().fg(Color::White),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if show_hint { hint } else { "" },
        Style::default().fg(Color::DarkGray),
    )));

    let widget = Paragraph::new(lines).alignment(Alignment::Center).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Welcome")
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(widget, popup);
}

fn render_header(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let max_width = area.width.saturating_sub(4) as usize;
    let lines = vec![
        Line::from(vec![
            Span::styled(
                state.recording_badge.clone(),
                Style::default()
                    .fg(state.recording_badge_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                fit_tail(&state.status_line, max_width.saturating_sub(8)),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled("Config: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                fit_tail(&state.config_label, max_width.saturating_sub(8)),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
    ];

    let widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Muesli")
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(widget, area);
}

fn render_body(frame: &mut Frame, area: Rect, state: &DashboardState) {
    if area.width >= 145 {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(26),
                Constraint::Percentage(46),
                Constraint::Percentage(28),
            ])
            .split(area);

        render_left_rail(frame, columns[0], state);
        render_center_panel(frame, columns[1], state);
        render_right_rail(frame, columns[2], state);
    } else if area.width >= 110 {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
            .split(area);
        let right = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(columns[1]);

        render_left_rail(frame, columns[0], state);
        render_center_panel(frame, right[0], state);
        render_right_rail(frame, right[1], state);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(44),
                Constraint::Percentage(32),
                Constraint::Percentage(24),
            ])
            .split(area);

        render_center_panel(frame, rows[0], state);
        render_right_rail(frame, rows[1], state);
        render_left_rail(frame, rows[2], state);
    }
}

fn render_left_rail(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(area);

    let presets = Paragraph::new(
        state
            .preset_lines
            .iter()
            .map(|line| Line::from(line.clone()))
            .collect::<Vec<_>>(),
    )
    .wrap(Wrap { trim: false })
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(state.left_title.clone())
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(presets, sections[0]);

    let sessions = Paragraph::new(
        state
            .recent_session_lines
            .iter()
            .map(|line| Line::from(line.clone()))
            .collect::<Vec<_>>(),
    )
    .wrap(Wrap { trim: false })
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Recent Sessions")
            .border_style(Style::default().fg(Color::Blue)),
    );
    frame.render_widget(sessions, sections[1]);
}

fn render_center_panel(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let max_width = area.width.saturating_sub(4) as usize;
    let lines = if state.panel_lines.is_empty() {
        vec![Line::from(Span::styled(
            "No session data yet. Press `r` to start, `h` for history, or `?` for keys.",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        state
            .panel_lines
            .iter()
            .map(|line| {
                let style = if line.starts_with('!') {
                    Style::default().fg(Color::LightRed)
                } else if line.starts_with('~') {
                    Style::default().fg(Color::Yellow)
                } else if line.starts_with('>') {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                Line::from(Span::styled(fit_tail(line, max_width), style))
            })
            .collect::<Vec<_>>()
    };

    let transcript = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(state.panel_title.clone())
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(transcript, area);
}

fn render_right_rail(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let telemetry_height = if area.height < 15 { 5 } else { 6 };
    let readiness_height = if area.height < 15 { 5 } else { 7 };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(telemetry_height),
            Constraint::Min(6),
            Constraint::Length(readiness_height),
        ])
        .split(area);

    let telemetry = Paragraph::new(vec![
        Line::from(format!(
            "System      {} {:>3}%",
            meter_bar(state.system_peak),
            percentage(state.system_peak)
        )),
        Line::from(format!(
            "Microphone  {} {:>3}%",
            meter_bar(state.microphone_peak),
            percentage(state.microphone_peak)
        )),
        Line::from(""),
        Line::from(
            if state.system_peak == 0.0 && state.microphone_peak == 0.0 {
                "Levels appear here during live capture."
            } else {
                "Levels update live while Muesli is recording."
            },
        ),
    ])
    .wrap(Wrap { trim: false })
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Audio Levels")
            .border_style(Style::default().fg(Color::LightRed)),
    );
    frame.render_widget(telemetry, sections[0]);

    let setup_lines = if state.setup_lines.is_empty() {
        vec![Line::from("No setup loaded")]
    } else {
        state
            .setup_lines
            .iter()
            .map(|line| Line::from(line.clone()))
            .collect::<Vec<_>>()
    };
    let setup = Paragraph::new(setup_lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(state.setup_title.clone())
                .border_style(Style::default().fg(Color::Green)),
        );
    frame.render_widget(setup, sections[1]);

    let verification_lines = if state.verification_lines.is_empty() {
        vec![Line::from(Span::styled(
            "No verification data",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        state
            .verification_lines
            .iter()
            .map(|line| {
                let style = if line.contains("OK") {
                    Style::default().fg(Color::Green)
                } else if line.contains("WARN") {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::White)
                };
                Line::from(Span::styled(line.clone(), style))
            })
            .collect::<Vec<_>>()
    };
    let verification = Paragraph::new(verification_lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Checks")
                .border_style(Style::default().fg(Color::Magenta)),
        );
    frame.render_widget(verification, sections[2]);
}

fn render_footer(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let footer = Paragraph::new(state.footer_hint.clone())
        .wrap(Wrap { trim: false })
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Keys")
                .border_style(Style::default().fg(Color::Cyan)),
        );
    frame.render_widget(footer, area);
}

fn render_drawer(frame: &mut Frame, area: Rect, drawer: &DrawerState) {
    let step = drawer.open_step.min(3);
    let width = match step {
        0 | 1 => Constraint::Percentage(44),
        2 => Constraint::Percentage(52),
        _ => Constraint::Percentage(60),
    };
    let height = match step {
        0 | 1 => Constraint::Percentage(54),
        2 => Constraint::Percentage(62),
        _ => Constraint::Percentage(70),
    };

    let popup = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Fill(1), width, Constraint::Fill(1)])
        .flex(Flex::Center)
        .split(area)[1];
    let popup = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Fill(1), height, Constraint::Fill(1)])
        .flex(Flex::Center)
        .split(popup)[1];

    frame.render_widget(Clear, popup);

    let title_width = popup.width.saturating_sub(6) as usize;
    let items = if drawer.items.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "No entries",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        drawer
            .items
            .iter()
            .map(|item| {
                let label_style = if item.selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                ListItem::new(vec![
                    Line::from(Span::styled(
                        fit_tail(&item.label, title_width),
                        label_style,
                    )),
                    Line::from(Span::styled(
                        fit_tail(&item.detail, title_width),
                        Style::default().fg(Color::DarkGray),
                    )),
                ])
            })
            .collect::<Vec<_>>()
    };

    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(popup);

    let title = Paragraph::new(vec![
        Line::from(Span::styled(
            fit_tail(&drawer.title, title_width),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            fit_tail(&drawer.subtitle, title_width),
            Style::default().fg(Color::White),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow)),
    );
    frame.render_widget(title, inner[0]);
    if let Some(offset) = drawer.cursor_offset {
        let max_offset = inner[0].width.saturating_sub(3);
        frame.set_cursor_position((inner[0].x + 1 + offset.min(max_offset), inner[0].y + 2));
    }

    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .title("Selection")
            .border_style(Style::default().fg(Color::Yellow)),
    );
    let mut list_state = ListState::default();
    if let Some(selected_index) = drawer.items.iter().position(|item| item.selected) {
        list_state.select(Some(selected_index));
    }
    frame.render_stateful_widget(list, inner[1], &mut list_state);

    let footer = Paragraph::new(drawer.footer_hint.clone())
        .wrap(Wrap { trim: false })
        .style(Style::default().fg(Color::Yellow))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Keys")
                .border_style(Style::default().fg(Color::Yellow)),
        );
    frame.render_widget(footer, inner[2]);
}

fn fit_tail(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars = value.chars().collect::<Vec<_>>();
    if chars.len() <= max_chars {
        return value.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let keep = max_chars - 3;
    chars[..keep].iter().collect::<String>() + "..."
}

fn reveal_prefix(line: &str, remaining: &mut usize) -> String {
    let width = line.chars().count();
    let reveal = (*remaining).min(width);
    *remaining = (*remaining).saturating_sub(width);
    line.chars().take(reveal).collect()
}

fn reveal_wordmark_line(line: &str, remaining: &mut usize) -> Line<'static> {
    let revealed = reveal_prefix(line, remaining);
    let width = revealed.chars().count().max(1);
    let palette = [
        Color::Rgb(40, 200, 255),
        Color::Rgb(28, 224, 198),
        Color::Rgb(118, 232, 113),
        Color::Rgb(255, 214, 102),
        Color::Rgb(255, 156, 96),
    ];
    let spans = revealed
        .chars()
        .enumerate()
        .map(|(index, ch)| {
            if ch == ' ' {
                Span::raw(" ")
            } else {
                let palette_index = (index * palette.len()) / width;
                let color = palette[palette_index.min(palette.len() - 1)];
                Span::styled(
                    ch.to_string(),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )
            }
        })
        .collect::<Vec<_>>();

    Line::from(spans)
}

fn meter_bar(value: f32) -> String {
    let clamped = value.clamp(0.0, 1.0);
    let filled = (clamped * 10.0).round() as usize;
    let mut bar = String::new();
    for index in 0..10 {
        bar.push(if index < filled { '█' } else { '·' });
    }
    bar
}

fn percentage(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 100.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, style::Color, Terminal};

    fn sample_state() -> DashboardState {
        DashboardState {
            config_label: "config.toml".into(),
            status_line: "Idle, last-used setup armed".into(),
            recording_badge: "READY".into(),
            recording_badge_color: Color::Cyan,
            left_title: "Presets".into(),
            preset_lines: vec!["* daily-default".into(), "  hq-review".into()],
            recent_session_lines: vec![
                "2026-03-16 Weekly Sync".into(),
                "2026-03-15 Design Review".into(),
            ],
            panel_title: "Session Activity".into(),
            panel_lines: vec![
                "> Alex: Files first means notes stay useful.".into(),
                "~ Sam: And model selection stays local by default.".into(),
            ],
            setup_title: "Ready for Next Recording".into(),
            setup_lines: vec![
                "Armed for the next recording.".into(),
                "Preset: daily-default".into(),
                "Transcription: local-whisper".into(),
                "Summary: openai-summary".into(),
                "Speaker labels: deepgram-default".into(),
                "Template: default".into(),
            ],
            verification_lines: vec![
                "Tx  OK   whisper-cli + model path".into(),
                "Sum OK   API key available".into(),
            ],
            system_peak: 0.42,
            microphone_peak: 0.77,
            footer_hint:
                "r start or stop   p presets   t transcription   s summary   d speaker labels   m notes\nh history   / search   l live   Esc close   ? or F1 help   q quit"
                    .into(),
            drawer: None,
        }
    }

    fn backend_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut lines = Vec::new();
        for y in 0..area.height {
            let mut line = String::new();
            for x in 0..area.width {
                line.push_str(buffer[(x, y)].symbol());
            }
            lines.push(line);
        }
        lines.join("\n")
    }

    #[test]
    fn dashboard_renders_telemetry_layout() {
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");

        terminal
            .draw(|frame| render_dashboard(frame, &sample_state()))
            .expect("draw succeeds");

        let text = backend_text(&terminal);
        assert!(text.contains("Muesli"));
        assert!(!text.contains("cinematic telemetry dashboard"));
        assert!(text.contains("Keys"));
        assert!(text.contains("Session Activity"));
        assert!(!text.contains("Live Transcript"));
    }

    #[test]
    fn dashboard_uses_neutral_ready_badge_when_idle() {
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");

        terminal
            .draw(|frame| render_dashboard(frame, &sample_state()))
            .expect("draw succeeds");

        let text = backend_text(&terminal);
        assert!(text.contains("READY"));
        assert!(!text.contains("ARM"));
    }

    #[test]
    fn dashboard_renders_with_drawer_overlay() {
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let mut state = sample_state();
        state.drawer = Some(DrawerState {
            title: "Transcription Profiles".into(),
            subtitle: "Choose the live engine for the next session.".into(),
            cursor_offset: None,
            items: vec![
                DrawerItem {
                    label: "local-whisper".into(),
                    detail: "whisper.cpp / whisper-large-v3-turbo".into(),
                    selected: true,
                },
                DrawerItem {
                    label: "parakeet-nemo".into(),
                    detail: "NeMo / nvidia-parakeet-tdt-0.6b-v3".into(),
                    selected: false,
                },
            ],
            footer_hint: "Enter apply  Esc close  l live".into(),
            open_step: 3,
        });

        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .expect("draw succeeds");
    }

    #[test]
    fn startup_welcome_renders_standard_layout() {
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).expect("terminal");

        terminal
            .draw(|frame| render_startup_welcome(frame, 999, 2, true))
            .expect("draw succeeds");

        let text = backend_text(&terminal);
        assert!(text.contains("artifact-first meeting capture"));
        assert!(text.contains("Press any key to continue"));
        assert!(text.contains("Welcome"));
    }

    #[test]
    fn startup_welcome_uses_narrow_fallback() {
        let backend = TestBackend::new(40, 18);
        let mut terminal = Terminal::new(backend).expect("terminal");

        terminal
            .draw(|frame| render_startup_welcome(frame, 999, 1, true))
            .expect("draw succeeds");

        let text = backend_text(&terminal);
        assert!(text.contains("Muesli"));
        assert!(text.contains("Press any key to continue"));
    }

    #[test]
    fn startup_welcome_wordmark_uses_colored_fill() {
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).expect("terminal");

        terminal
            .draw(|frame| render_startup_welcome(frame, 999, 2, true))
            .expect("draw succeeds");

        let buffer = terminal.backend().buffer();
        let colored_cells = buffer
            .content
            .iter()
            .filter(|cell| !cell.symbol().trim().is_empty())
            .filter(|cell| cell.fg != Color::Reset)
            .count();

        assert!(colored_cells > 25);
    }
}
