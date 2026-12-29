use std::io::{self, Stdout};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::runner::{
    format_duration_short, strip_ansi, truncate_chars, ContenderResult, ContenderSlot, DuelOutcome,
    TestStatus,
};

const MAX_DISPLAY_LINES: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserDecision {
    ApplyA,
    ApplyB,
    Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Diff,
    TestOutput,
    AgentLog,
}

impl ViewMode {
    fn label(self) -> &'static str {
        match self {
            Self::Diff => "DIFF",
            Self::TestOutput => "TEST OUTPUT",
            Self::AgentLog => "AGENT LOG",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub accent_a: Color,
    pub accent_b: Color,
    pub border_muted: Color,
    pub text_primary: Color,
    pub text_muted: Color,
    pub pass: Color,
    pub fail: Color,
    pub hunk: Color,
}

impl Theme {
    pub fn detect(no_color: bool) -> Self {
        if no_color {
            return Self {
                accent_a: Color::Reset,
                accent_b: Color::Reset,
                border_muted: Color::Reset,
                text_primary: Color::Reset,
                text_muted: Color::Reset,
                pass: Color::Reset,
                fail: Color::Reset,
                hunk: Color::Reset,
            };
        }

        let truecolor = std::env::var("COLORTERM")
            .map(|v| {
                let lower = v.to_ascii_lowercase();
                lower.contains("truecolor") || lower.contains("24bit")
            })
            .unwrap_or(false);

        if truecolor {
            Self {
                accent_a: Color::Rgb(122, 162, 247), // subtle steel blue
                accent_b: Color::Rgb(218, 176, 98),  // subtle warm gold
                border_muted: Color::Rgb(74, 78, 92),
                text_primary: Color::Rgb(232, 234, 240),
                text_muted: Color::Rgb(144, 150, 166),
                pass: Color::Rgb(134, 193, 122),
                fail: Color::Rgb(215, 119, 119),
                hunk: Color::Rgb(122, 162, 247),
            }
        } else {
            Self {
                accent_a: Color::Blue,
                accent_b: Color::Yellow,
                border_muted: Color::DarkGray,
                text_primary: Color::White,
                text_muted: Color::Gray,
                pass: Color::Green,
                fail: Color::Red,
                hunk: Color::Blue,
            }
        }
    }
}

pub struct TuiApp<'a> {
    outcome: &'a DuelOutcome,
    theme: Theme,
    pub active_pane: ActivePane,
    pub view_mode: ViewMode,
    pub sync_scroll: bool,
    pub wrap_lines: bool,
    pub scroll_a: u16,
    pub scroll_b: u16,
    pub hscroll_a: u16,
    pub hscroll_b: u16,
    pub confirm_modal: Option<ContenderSlot>,
    diff_lines_a: Vec<Line<'static>>,
    diff_lines_b: Vec<Line<'static>>,
    test_lines_a: Vec<Line<'static>>,
    test_lines_b: Vec<Line<'static>>,
    agent_lines_a: Vec<Line<'static>>,
    agent_lines_b: Vec<Line<'static>>,
}

impl<'a> TuiApp<'a> {
    pub fn new(outcome: &'a DuelOutcome, no_color: bool) -> Self {
        let theme = Theme::detect(no_color);
        let diff_lines_a = build_diff_lines(&outcome.contender_a, theme);
        let diff_lines_b = build_diff_lines(&outcome.contender_b, theme);
        let test_lines_a = build_plain_lines(
            &outcome.contender_a.test_output,
            "No test output captured.",
            theme,
        );
        let test_lines_b = build_plain_lines(
            &outcome.contender_b.test_output,
            "No test output captured.",
            theme,
        );
        let agent_lines_a = build_plain_lines(
            &outcome.contender_a.agent_output,
            "No agent stdout/stderr output captured.",
            theme,
        );
        let agent_lines_b = build_plain_lines(
            &outcome.contender_b.agent_output,
            "No agent stdout/stderr output captured.",
            theme,
        );

        Self {
            outcome,
            theme,
            active_pane: ActivePane::Left,
            view_mode: ViewMode::Diff,
            sync_scroll: false,
            wrap_lines: false,
            scroll_a: 0,
            scroll_b: 0,
            hscroll_a: 0,
            hscroll_b: 0,
            confirm_modal: None,
            diff_lines_a,
            diff_lines_b,
            test_lines_a,
            test_lines_b,
            agent_lines_a,
            agent_lines_b,
        }
    }

    fn current_lines(&self, slot: ContenderSlot) -> &[Line<'static>] {
        match (self.view_mode, slot) {
            (ViewMode::Diff, ContenderSlot::A) => &self.diff_lines_a,
            (ViewMode::Diff, ContenderSlot::B) => &self.diff_lines_b,
            (ViewMode::TestOutput, ContenderSlot::A) => &self.test_lines_a,
            (ViewMode::TestOutput, ContenderSlot::B) => &self.test_lines_b,
            (ViewMode::AgentLog, ContenderSlot::A) => &self.agent_lines_a,
            (ViewMode::AgentLog, ContenderSlot::B) => &self.agent_lines_b,
        }
    }

    fn max_scroll(&self, slot: ContenderSlot, viewport_height: u16) -> u16 {
        let total = self.current_lines(slot).len();
        let visible = viewport_height.max(1) as usize;
        total.saturating_sub(visible).min(u16::MAX as usize) as u16
    }

    pub fn handle_key(&mut self, key: KeyEvent, viewport_height: u16) -> Option<UserDecision> {
        if key.kind == KeyEventKind::Release {
            return None;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(UserDecision::Discard);
        }

        // Modal keybindings take precedence when confirmation dialog is open.
        if let Some(slot) = self.confirm_modal {
            match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    return Some(match slot {
                        ContenderSlot::A => UserDecision::ApplyA,
                        ContenderSlot::B => UserDecision::ApplyB,
                    });
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    self.confirm_modal = None;
                }
                _ => {}
            }
            return None;
        }

        let page_step = viewport_height.saturating_sub(2).max(1);

        match key.code {
            KeyCode::Tab => {
                self.active_pane = match self.active_pane {
                    ActivePane::Left => ActivePane::Right,
                    ActivePane::Right => ActivePane::Left,
                };
            }
            KeyCode::Left | KeyCode::Char('h') => self.active_pane = ActivePane::Left,
            KeyCode::Right | KeyCode::Char('l') => self.active_pane = ActivePane::Right,
            KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1, viewport_height),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1, viewport_height),
            KeyCode::PageDown | KeyCode::Char('d') => {
                self.scroll_by(page_step as i32, viewport_height);
            }
            KeyCode::PageUp | KeyCode::Char('u') => {
                self.scroll_by(-(page_step as i32), viewport_height);
            }
            KeyCode::Home | KeyCode::Char('g') => self.scroll_to_top(),
            KeyCode::End | KeyCode::Char('G') => self.scroll_to_bottom(viewport_height),
            KeyCode::Char('s') => {
                self.sync_scroll = !self.sync_scroll;
                if self.sync_scroll {
                    let target = match self.active_pane {
                        ActivePane::Left => self.scroll_a,
                        ActivePane::Right => self.scroll_b,
                    };
                    self.scroll_a = target.min(self.max_scroll(ContenderSlot::A, viewport_height));
                    self.scroll_b = target.min(self.max_scroll(ContenderSlot::B, viewport_height));
                    let htarget = match self.active_pane {
                        ActivePane::Left => self.hscroll_a,
                        ActivePane::Right => self.hscroll_b,
                    };
                    self.hscroll_a = htarget;
                    self.hscroll_b = htarget;
                }
            }
            KeyCode::Char('w') => {
                self.wrap_lines = !self.wrap_lines;
                if self.wrap_lines {
                    self.hscroll_a = 0;
                    self.hscroll_b = 0;
                }
            }
            KeyCode::Char('[') => self.hscroll_by(-8),
            KeyCode::Char(']') => self.hscroll_by(8),
            KeyCode::Char('t') => {
                self.view_mode = match self.view_mode {
                    ViewMode::Diff | ViewMode::AgentLog => ViewMode::TestOutput,
                    ViewMode::TestOutput => ViewMode::Diff,
                };
                self.scroll_a = 0;
                self.scroll_b = 0;
                self.hscroll_a = 0;
                self.hscroll_b = 0;
            }
            KeyCode::Char('o') => {
                self.view_mode = match self.view_mode {
                    ViewMode::AgentLog => ViewMode::Diff,
                    ViewMode::Diff | ViewMode::TestOutput => ViewMode::AgentLog,
                };
                self.scroll_a = 0;
                self.scroll_b = 0;
                self.hscroll_a = 0;
                self.hscroll_b = 0;
            }
            KeyCode::Char('1') => {
                self.confirm_modal = Some(ContenderSlot::A);
            }
            KeyCode::Char('2') => {
                self.confirm_modal = Some(ContenderSlot::B);
            }
            KeyCode::Char('0') | KeyCode::Char('q') | KeyCode::Esc => {
                return Some(UserDecision::Discard);
            }
            _ => {}
        }

        None
    }

    fn scroll_by(&mut self, delta: i32, viewport_height: u16) {
        let apply = |current: u16, max: u16| -> u16 {
            let next = (current as i32 + delta).clamp(0, max as i32);
            next as u16
        };

        let max_a = self.max_scroll(ContenderSlot::A, viewport_height);
        let max_b = self.max_scroll(ContenderSlot::B, viewport_height);

        if self.sync_scroll {
            self.scroll_a = apply(self.scroll_a, max_a);
            self.scroll_b = apply(self.scroll_b, max_b);
        } else {
            match self.active_pane {
                ActivePane::Left => self.scroll_a = apply(self.scroll_a, max_a),
                ActivePane::Right => self.scroll_b = apply(self.scroll_b, max_b),
            }
        }
    }

    fn hscroll_by(&mut self, delta: i32) {
        if self.wrap_lines {
            return;
        }
        let apply = |current: u16| -> u16 { (current as i32 + delta).clamp(0, 512) as u16 };
        if self.sync_scroll {
            self.hscroll_a = apply(self.hscroll_a);
            self.hscroll_b = apply(self.hscroll_b);
        } else {
            match self.active_pane {
                ActivePane::Left => self.hscroll_a = apply(self.hscroll_a),
                ActivePane::Right => self.hscroll_b = apply(self.hscroll_b),
            }
        }
    }

    fn scroll_to_top(&mut self) {
        if self.sync_scroll {
            self.scroll_a = 0;
            self.scroll_b = 0;
            self.hscroll_a = 0;
            self.hscroll_b = 0;
        } else {
            match self.active_pane {
                ActivePane::Left => {
                    self.scroll_a = 0;
                    self.hscroll_a = 0;
                }
                ActivePane::Right => {
                    self.scroll_b = 0;
                    self.hscroll_b = 0;
                }
            }
        }
    }

    fn scroll_to_bottom(&mut self, viewport_height: u16) {
        let max_a = self.max_scroll(ContenderSlot::A, viewport_height);
        let max_b = self.max_scroll(ContenderSlot::B, viewport_height);
        if self.sync_scroll {
            self.scroll_a = max_a;
            self.scroll_b = max_b;
        } else {
            match self.active_pane {
                ActivePane::Left => self.scroll_a = max_a,
                ActivePane::Right => self.scroll_b = max_b,
            }
        }
    }

    pub fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // Header bar
                Constraint::Length(5), // Top scorecard
                Constraint::Min(6),    // Split diff/output panes
                Constraint::Length(1), // Footer keybindings
            ])
            .split(area);

        self.render_header(frame, vertical[0]);
        self.render_scorecard(frame, vertical[1]);
        self.render_split_panes(frame, vertical[2]);
        self.render_footer(frame, vertical[3]);

        if let Some(slot) = self.confirm_modal {
            self.render_confirm_modal(frame, area, slot);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        let max_prompt = (area.width as usize).saturating_sub(42).max(16);
        let prompt_clean = self.outcome.prompt.replace(['\r', '\n'], " ");
        let prompt_short = truncate_chars(prompt_clean.trim(), max_prompt);

        let mut left_spans = vec![
            Span::styled(
                " DUEL ",
                Style::default()
                    .fg(t.accent_a)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw("  "),
            Span::styled(
                prompt_short,
                Style::default()
                    .fg(t.text_primary)
                    .add_modifier(Modifier::BOLD),
            ),
        ];

        if self.outcome.blind {
            left_spans.push(Span::raw("  "));
            left_spans.push(Span::styled(
                "[BLIND]",
                Style::default().fg(t.accent_b).add_modifier(Modifier::BOLD),
            ));
        }

        let mode_label = format!("[{}]", self.view_mode.label());
        let mut right_spans = vec![Span::styled(
            mode_label,
            Style::default().fg(t.accent_a).add_modifier(Modifier::BOLD),
        )];
        if self.sync_scroll {
            right_spans.push(Span::raw(" "));
            right_spans.push(Span::styled(
                "[SYNC]",
                Style::default().fg(t.accent_b).add_modifier(Modifier::BOLD),
            ));
        }
        if self.wrap_lines {
            right_spans.push(Span::raw(" "));
            right_spans.push(Span::styled(
                "[WRAP]",
                Style::default()
                    .fg(t.text_muted)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(10), Constraint::Length(32)])
            .split(area);

        let left_p = Paragraph::new(Line::from(left_spans));
        let right_p = Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right);

        frame.render_widget(left_p, cols[0]);
        frame.render_widget(right_p, cols[1]);
    }

    fn render_scorecard(&self, frame: &mut Frame, area: Rect) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(area);

        self.render_contender_card(
            frame,
            cols[0],
            &self.outcome.contender_a,
            "1",
            self.active_pane == ActivePane::Left,
            self.theme.accent_a,
        );
        self.render_contender_card(
            frame,
            cols[1],
            &self.outcome.contender_b,
            "2",
            self.active_pane == ActivePane::Right,
            self.theme.accent_b,
        );
    }

    fn render_contender_card(
        &self,
        frame: &mut Frame,
        area: Rect,
        res: &ContenderResult,
        key_hint: &str,
        is_active: bool,
        accent: Color,
    ) {
        let t = self.theme;
        let border_style = if is_active {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.border_muted)
        };

        let title = format!(" [{key_hint}] {} ", res.display_name);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(Span::styled(
                title,
                Style::default()
                    .fg(if is_active { accent } else { t.text_primary })
                    .add_modifier(Modifier::BOLD),
            ));

        let (badge_text, badge_color) = match res.test_status {
            TestStatus::Passed => (" PASS ", t.pass),
            TestStatus::Failed => (" FAIL ", t.fail),
            TestStatus::TimedOut => (" TIMEOUT ", t.fail),
            TestStatus::Skipped => (" SKIP ", t.text_muted),
        };

        let mut line1 = vec![
            Span::styled(
                badge_text,
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw("  "),
        ];

        if res.test_status == TestStatus::Failed {
            if let Some(code) = res.test_exit_code {
                line1.push(Span::styled(
                    format!("test exit {code}"),
                    Style::default().fg(t.fail),
                ));
                line1.push(Span::raw("  "));
            }
        }
        if res.agent_error.is_some() {
            line1.push(Span::styled(
                "SPAWN ERR",
                Style::default().fg(t.fail).add_modifier(Modifier::BOLD),
            ));
            line1.push(Span::raw("  "));
        } else if let Some(code) = res.agent_exit_code {
            if code != 0 {
                line1.push(Span::styled(
                    format!("exit {code}"),
                    Style::default().fg(t.fail),
                ));
                line1.push(Span::raw("  "));
            }
        }

        let total_time = format_duration_short(res.total_duration).trim().to_string();
        let agent_time = format_duration_short(res.agent_duration).trim().to_string();
        let test_time = format_duration_short(res.test_duration).trim().to_string();
        line1.push(Span::styled(
            format!("{total_time} (agent {agent_time} · test {test_time})"),
            Style::default().fg(t.text_muted),
        ));

        let line2 = vec![
            Span::styled(
                format!("+{}", res.diff.insertions),
                Style::default().fg(t.pass).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!("-{}", res.diff.deletions),
                Style::default().fg(t.fail).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  ·  {} file{} touched",
                    res.diff.files_changed,
                    if res.diff.files_changed == 1 { "" } else { "s" }
                ),
                Style::default().fg(t.text_primary),
            ),
        ];

        let files_preview = if res.diff.files.is_empty() {
            "no file changes".to_string()
        } else {
            let shown: Vec<&str> = res
                .diff
                .files
                .iter()
                .take(3)
                .map(|f| f.path.as_str())
                .collect();
            let extra = res.diff.files.len().saturating_sub(3);
            if extra > 0 {
                format!("{} (+{extra} more)", shown.join(", "))
            } else {
                shown.join(", ")
            }
        };

        let line3 = vec![Span::styled(
            truncate_chars(&files_preview, area.width.saturating_sub(4) as usize),
            Style::default().fg(t.text_muted),
        )];

        let paragraph = Paragraph::new(vec![
            Line::from(line1),
            Line::from(line2),
            Line::from(line3),
        ])
        .block(block);

        frame.render_widget(paragraph, area);
    }

    fn render_split_panes(&self, frame: &mut Frame, area: Rect) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(area);

        self.render_content_pane(
            frame,
            cols[0],
            ContenderSlot::A,
            &self.outcome.contender_a.display_name,
            self.scroll_a,
            self.hscroll_a,
            self.active_pane == ActivePane::Left,
            self.theme.accent_a,
        );
        self.render_content_pane(
            frame,
            cols[1],
            ContenderSlot::B,
            &self.outcome.contender_b.display_name,
            self.scroll_b,
            self.hscroll_b,
            self.active_pane == ActivePane::Right,
            self.theme.accent_b,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_content_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        slot: ContenderSlot,
        display_name: &str,
        scroll: u16,
        hscroll: u16,
        is_active: bool,
        accent: Color,
    ) {
        let t = self.theme;
        let lines = self.current_lines(slot);
        let total_lines = lines.len();
        let current_line = if total_lines == 0 {
            0
        } else {
            (scroll as usize + 1).min(total_lines)
        };

        let border_style = if is_active {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.border_muted)
        };

        let title = format!(
            " {} — {} ({}/{}) ",
            display_name,
            self.view_mode.label(),
            current_line,
            total_lines
        );

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(Span::styled(
                title,
                Style::default()
                    .fg(if is_active { accent } else { t.text_muted })
                    .add_modifier(if is_active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ));

        let mut paragraph = Paragraph::new(lines.to_vec())
            .block(block)
            .scroll((scroll, if self.wrap_lines { 0 } else { hscroll }));
        if self.wrap_lines {
            paragraph = paragraph.wrap(Wrap { trim: false });
        }

        frame.render_widget(paragraph, area);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let t = self.theme;
        let key_style = Style::default().fg(t.accent_a).add_modifier(Modifier::BOLD);
        let pick_style = Style::default().fg(t.accent_b).add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(t.text_muted);

        let spans = vec![
            Span::styled(" Tab", key_style),
            Span::styled(" pane  ", dim),
            Span::styled("j/k", key_style),
            Span::styled(" scroll  ", dim),
            Span::styled("s", key_style),
            Span::styled(" sync  ", dim),
            Span::styled("w", key_style),
            Span::styled(" wrap  ", dim),
            Span::styled("[/]", key_style),
            Span::styled(" hscroll  ", dim),
            Span::styled("t", key_style),
            Span::styled(" diff/test  ", dim),
            Span::styled("o", key_style),
            Span::styled(" log  ", dim),
            Span::styled("1", pick_style),
            Span::styled(" apply A  ", dim),
            Span::styled("2", pick_style),
            Span::styled(" apply B  ", dim),
            Span::styled("0/q", key_style),
            Span::styled(" discard", dim),
        ];

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_confirm_modal(&self, frame: &mut Frame, area: Rect, slot: ContenderSlot) {
        let t = self.theme;
        let (res, accent, num) = match slot {
            ContenderSlot::A => (&self.outcome.contender_a, t.accent_a, "1"),
            ContenderSlot::B => (&self.outcome.contender_b, t.accent_b, "2"),
        };

        let modal_area = centered_rect(66, 60, area);
        frame.render_widget(Clear, modal_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(accent).add_modifier(Modifier::BOLD))
            .title(Span::styled(
                format!(" Apply Winner — [{num}] {} ", res.display_name),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ));

        let mut lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("  Test Status: ", Style::default().fg(t.text_muted)),
                Span::styled(
                    res.test_status.label(),
                    Style::default()
                        .fg(match res.test_status {
                            TestStatus::Passed => t.pass,
                            TestStatus::Failed | TestStatus::TimedOut => t.fail,
                            TestStatus::Skipped => t.text_muted,
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("   Diff: ", Style::default().fg(t.text_muted)),
                Span::styled(
                    format!("+{}", res.diff.insertions),
                    Style::default().fg(t.pass).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("-{}", res.diff.deletions),
                    Style::default().fg(t.fail).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" ({} files)", res.diff.files_changed),
                    Style::default().fg(t.text_primary),
                ),
            ]),
            Line::from(""),
        ];

        if res.diff.files.is_empty() {
            lines.push(Line::from(Span::styled(
                "  This contender produced no file changes; nothing will be patched.",
                Style::default().fg(t.accent_b),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "  Files to apply cleanly via `git apply`:",
                Style::default()
                    .fg(t.text_primary)
                    .add_modifier(Modifier::BOLD),
            )));
            for f in res.diff.files.iter().take(10) {
                let stat = if f.binary {
                    "binary".to_string()
                } else {
                    format!("+{} -{}", f.insertions, f.deletions)
                };
                lines.push(Line::from(vec![
                    Span::styled("    • ", Style::default().fg(accent)),
                    Span::styled(f.path.clone(), Style::default().fg(t.text_primary)),
                    Span::styled(format!("  ({stat})"), Style::default().fg(t.text_muted)),
                ]));
            }
            if res.diff.files.len() > 10 {
                lines.push(Line::from(Span::styled(
                    format!("    … and {} more file(s)", res.diff.files.len() - 10),
                    Style::default().fg(t.text_muted),
                )));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  Both temporary git worktrees will be removed cleanly after completion.",
            Style::default().fg(t.text_muted),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                " [Enter / y] Apply Winner ",
                Style::default()
                    .fg(accent)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw("    "),
            Span::styled(
                " [Esc / n] Cancel ",
                Style::default()
                    .fg(t.text_muted)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        let p = Paragraph::new(lines).block(block);
        frame.render_widget(p, modal_area);
    }
}

fn build_diff_lines(res: &ContenderResult, t: Theme) -> Vec<Line<'static>> {
    if res.diff.unified_diff.trim().is_empty() {
        let msg = if res.agent_timed_out {
            "Agent timed out before producing any diff."
        } else if let Some(ref err) = res.agent_error {
            return vec![
                Line::from(Span::styled(
                    "Agent failed to start:",
                    Style::default().fg(t.fail).add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(err.clone(), Style::default().fg(t.text_muted))),
            ];
        } else {
            "No file changes produced by this contender."
        };
        return vec![Line::from(Span::styled(
            msg.to_string(),
            Style::default().fg(t.text_muted),
        ))];
    }

    let mut lines = Vec::new();
    for (idx, raw) in res.diff.unified_diff.lines().enumerate() {
        if idx >= MAX_DISPLAY_LINES {
            lines.push(Line::from(Span::styled(
                format!("… diff display truncated at {MAX_DISPLAY_LINES} lines (full patch still preserved for git apply) …"),
                Style::default().fg(t.accent_b),
            )));
            break;
        }
        let clean = strip_ansi(raw).replace('\t', "    ");
        let style = if clean.starts_with("diff --git")
            || clean.starts_with("--- ")
            || clean.starts_with("+++ ")
            || clean.starts_with("index ")
            || clean.starts_with("new file mode")
            || clean.starts_with("deleted file mode")
        {
            Style::default()
                .fg(t.text_primary)
                .add_modifier(Modifier::BOLD)
        } else if clean.starts_with("@@") {
            Style::default().fg(t.hunk).add_modifier(Modifier::BOLD)
        } else if clean.starts_with('+') {
            Style::default().fg(t.pass)
        } else if clean.starts_with('-') {
            Style::default().fg(t.fail)
        } else {
            Style::default().fg(t.text_muted)
        };
        lines.push(Line::from(Span::styled(clean, style)));
    }
    lines
}

fn build_plain_lines(text: &str, empty_msg: &str, t: Theme) -> Vec<Line<'static>> {
    if text.trim().is_empty() {
        return vec![Line::from(Span::styled(
            empty_msg.to_string(),
            Style::default().fg(t.text_muted),
        ))];
    }

    let mut lines = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        if idx >= MAX_DISPLAY_LINES {
            lines.push(Line::from(Span::styled(
                format!("… output truncated at {MAX_DISPLAY_LINES} lines …"),
                Style::default().fg(t.accent_b),
            )));
            break;
        }
        let clean = strip_ansi(raw).replace('\t', "    ").replace('\r', "");
        lines.push(Line::from(Span::styled(
            clean,
            Style::default().fg(t.text_primary),
        )));
    }
    lines
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

pub fn run_tui(outcome: &DuelOutcome, no_color: bool) -> Result<UserDecision> {
    let mut guard = TerminalGuard::enter()?;
    let mut app = TuiApp::new(outcome, no_color);

    loop {
        let mut viewport_height = 20u16;
        guard.terminal.draw(|frame| {
            viewport_height = frame.area().height.saturating_sub(10).max(1);
            app.render(frame);
        })?;

        if event::poll(Duration::from_millis(120))? {
            if let Event::Key(key) = event::read()? {
                if let Some(decision) = app.handle_key(key, viewport_height) {
                    return Ok(decision);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{DiffSummary, FileStat};
    use ratatui::backend::TestBackend;

    fn mock_outcome(blind: bool) -> DuelOutcome {
        let make_res =
            |slot: ContenderSlot, name: &str, pass: TestStatus, diff_text: &str| ContenderResult {
                agent_name: name.to_string(),
                display_name: if blind {
                    slot.blind_label().to_string()
                } else {
                    name.to_string()
                },
                command_template: format!("{name} {{prompt}}"),
                agent_exit_code: Some(0),
                agent_timed_out: false,
                agent_error: None,
                agent_output: format!("{name} log output\n"),
                agent_duration: Duration::from_millis(4200),
                test_status: pass,
                test_exit_code: Some(if pass == TestStatus::Passed { 0 } else { 1 }),
                test_output: format!("{name} test output line 1\nline 2\n"),
                test_duration: Duration::from_millis(1100),
                total_duration: Duration::from_millis(5300),
                diff: DiffSummary {
                    files: vec![FileStat {
                        path: "src/lib.rs".to_string(),
                        insertions: 4,
                        deletions: 1,
                        binary: false,
                    }],
                    files_changed: 1,
                    insertions: 4,
                    deletions: 1,
                    unified_diff: diff_text.to_string(),
                    raw_patch: diff_text.as_bytes().to_vec(),
                },
            };

        let sample_diff = "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,2 +1,5 @@\n-old\n+new1\n+new2\n+new3\n+new4\n";
        DuelOutcome {
            run_id: "20261229-140000-abcdef".to_string(),
            prompt: "refactor parser".to_string(),
            base_commit: "1234567890abcdef".to_string(),
            blind,
            test_command: Some("cargo test".to_string()),
            contender_a: make_res(ContenderSlot::A, "claude", TestStatus::Passed, sample_diff),
            contender_b: make_res(ContenderSlot::B, "codex", TestStatus::Failed, sample_diff),
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn tui_keybindings_pane_switch_view_toggle_and_confirm_modal() {
        let outcome = mock_outcome(true);
        let mut app = TuiApp::new(&outcome, true);

        assert_eq!(app.active_pane, ActivePane::Left);
        assert_eq!(app.view_mode, ViewMode::Diff);

        // Tab switches pane
        assert_eq!(app.handle_key(key(KeyCode::Tab), 20), None);
        assert_eq!(app.active_pane, ActivePane::Right);

        // 't' toggles Diff <-> TestOutput
        assert_eq!(app.handle_key(key(KeyCode::Char('t')), 20), None);
        assert_eq!(app.view_mode, ViewMode::TestOutput);
        assert_eq!(app.handle_key(key(KeyCode::Char('t')), 20), None);
        assert_eq!(app.view_mode, ViewMode::Diff);

        // '1' opens modal; 'n' cancels; '2' + Enter confirms ApplyB
        assert_eq!(app.handle_key(key(KeyCode::Char('1')), 20), None);
        assert_eq!(app.confirm_modal, Some(ContenderSlot::A));
        assert_eq!(app.handle_key(key(KeyCode::Char('n')), 20), None);
        assert_eq!(app.confirm_modal, None);

        assert_eq!(app.handle_key(key(KeyCode::Char('2')), 20), None);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter), 20),
            Some(UserDecision::ApplyB)
        );
    }

    #[test]
    fn tui_renders_cleanly_in_blind_mode_without_revealing_agent_names() {
        let outcome = mock_outcome(true);
        let app = TuiApp::new(&outcome, true);
        let backend = TestBackend::new(120, 32);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let rendered: String = buffer.content().iter().map(|c| c.symbol()).collect();

        assert!(rendered.contains("Contender A"));
        assert!(rendered.contains("Contender B"));
        assert!(rendered.contains("[BLIND]"));
        assert!(!rendered.contains("claude"));
        assert!(!rendered.contains("codex"));
    }

    #[test]
    fn tui_wrap_toggle_and_horizontal_scroll() {
        let outcome = mock_outcome(false);
        let mut app = TuiApp::new(&outcome, true);

        assert!(!app.wrap_lines);
        assert_eq!(app.hscroll_a, 0);

        app.handle_key(key(KeyCode::Char(']')), 20);
        assert_eq!(app.hscroll_a, 8);
        assert_eq!(app.hscroll_b, 0);

        app.handle_key(key(KeyCode::Char('s')), 20);
        assert!(app.sync_scroll);
        assert_eq!(app.hscroll_b, 8);

        app.handle_key(key(KeyCode::Char('w')), 20);
        assert!(app.wrap_lines);
        assert_eq!(app.hscroll_a, 0);
        assert_eq!(app.hscroll_b, 0);
    }
}
