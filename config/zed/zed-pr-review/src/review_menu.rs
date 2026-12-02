//! Choose a review action without changing the draft, GitHub, or the checkout.

use std::io::{self, BufRead, IsTerminal, Write};
use std::ops::ControlFlow;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};

use crate::log_view::{Screen, plain_status};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewAction {
    /// Archive and clear the local draft for this PR, staying on the review stack.
    Cancel,
    /// Submit a COMMENT review. When `with_message` is false, submit with an empty body
    /// without opening an editor (only offered when inline comments are pending).
    Comment { with_message: bool },
    /// Submit an APPROVE review. When `with_message` is false, submit with an empty body
    /// without opening an editor.
    Approve { with_message: bool },
    /// Submit a REQUEST_CHANGES review. When `with_message` is false, submit with an empty body
    /// without opening an editor (only offered when inline comments are pending).
    RequestChanges { with_message: bool },
    /// Abandon all local review/pr-* revisions and return to previous @.
    CloseStack,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConfirmKind {
    Comment,
    Approve,
    RequestChanges,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ConfirmState {
    kind: ConfirmKind,
    selected: Option<usize>,
}

impl ConfirmState {
    fn new(kind: ConfirmKind) -> Self {
        Self {
            kind,
            selected: None,
        }
    }
}

impl ConfirmKind {
    fn from_action(action: ReviewAction, pending_comments: usize) -> Option<Self> {
        match action {
            ReviewAction::Approve { .. } => Some(Self::Approve),
            ReviewAction::Comment { .. } if pending_comments > 0 => Some(Self::Comment),
            ReviewAction::RequestChanges { .. } if pending_comments > 0 => {
                Some(Self::RequestChanges)
            }
            _ => None,
        }
    }

    fn into_action(self, with_message: bool) -> ReviewAction {
        match self {
            Self::Comment => ReviewAction::Comment { with_message },
            Self::Approve => ReviewAction::Approve { with_message },
            Self::RequestChanges => ReviewAction::RequestChanges { with_message },
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Comment => " Comment on PR ",
            Self::Approve => " Approve PR ",
            Self::RequestChanges => " Request changes ",
        }
    }

    fn choices(self) -> [(ReviewAction, &'static str, &'static str); 2] {
        match self {
            Self::Approve => [
                (
                    self.into_action(true),
                    "1  Approve with comment",
                    "Open the editor to write a summary comment before approving.",
                ),
                (
                    self.into_action(false),
                    "2  Approve without comment",
                    "Submit an APPROVE review immediately with no summary body.",
                ),
            ],
            Self::Comment => [
                (
                    self.into_action(true),
                    "1  Comment with summary",
                    "Open the editor to write an overall summary before submitting.",
                ),
                (
                    self.into_action(false),
                    "2  Comment without summary",
                    "Submit a COMMENT review immediately with only inline comments.",
                ),
            ],
            Self::RequestChanges => [
                (
                    self.into_action(true),
                    "1  Request changes with comment",
                    "Open the editor to write a summary comment before requesting changes.",
                ),
                (
                    self.into_action(false),
                    "2  Request changes without comment",
                    "Submit a REQUEST_CHANGES review immediately with only inline comments.",
                ),
            ],
        }
    }
}

const CHOICES: [(ReviewAction, &str, &str); 5] = [
    (
        ReviewAction::Cancel,
        "1  Abandon draft",
        "Archive and clear local draft for this PR; stay on stack.",
    ),
    (
        ReviewAction::Comment { with_message: true },
        "2  Comment",
        "Submit a COMMENT-only review; stay on stack.",
    ),
    (
        ReviewAction::Approve {
            with_message: false,
        },
        "3  Approve",
        "Submit an APPROVE review (with or without a summary); stay on stack.",
    ),
    (
        ReviewAction::RequestChanges { with_message: true },
        "4  Request changes",
        "Submit a REQUEST_CHANGES review; stay on stack.",
    ),
    (
        ReviewAction::CloseStack,
        "5  Close review stack",
        "Abandon all review/pr-* commits and return to previous @.",
    ),
];

/// `None` dismisses the menu without abandoning anything. Only an explicit choice
/// returns an action. The terminal is restored before the caller receives it.
pub fn choose(
    pr_label: &str,
    pending_comments: usize,
    last_submitted: Option<&str>,
) -> Result<Option<ReviewAction>> {
    let label = plain_status(pr_label);
    let last_submitted = last_submitted.map(plain_status);
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        choose_terminal(&label, pending_comments, last_submitted.as_deref())
    } else {
        // Use stdin's shared buffer, not a separate BufReader that could discard
        // input needed by the action after this one-line choice.
        choose_plain(
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
            &label,
            pending_comments,
            last_submitted.as_deref(),
        )
    }
}

fn choose_plain(
    input: &mut impl BufRead,
    output: &mut impl Write,
    label: &str,
    pending_comments: usize,
    last_submitted: Option<&str>,
) -> Result<Option<ReviewAction>> {
    writeln!(output, "Finish PR review — {label}")?;
    writeln!(
        output,
        "{}\n",
        pending_label(pending_comments, last_submitted)
    )?;
    for (_, title, description) in CHOICES {
        writeln!(output, "{title}\n   {description}")?;
    }
    write!(output, "Choice [1–5] (blank/q cancels and keeps draft): ")?;
    output.flush()?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("Cannot read the review choice; no action selected")?;
    match line.trim() {
        "" | "q" | "\u{1b}" | "\u{3}" => Ok(None),
        "1" => Ok(Some(ReviewAction::Cancel)),
        "2" => {
            if pending_comments > 0 {
                confirm_plain(input, output, ConfirmKind::Comment)
            } else {
                Ok(Some(ReviewAction::Comment { with_message: true }))
            }
        }
        "3" => confirm_plain(input, output, ConfirmKind::Approve),
        "4" => {
            if pending_comments > 0 {
                confirm_plain(input, output, ConfirmKind::RequestChanges)
            } else {
                Ok(Some(ReviewAction::RequestChanges { with_message: true }))
            }
        }
        "5" => Ok(Some(ReviewAction::CloseStack)),
        _ => bail!("Invalid review choice: enter 1–5 or leave blank; no action selected"),
    }
}

fn confirm_plain(
    input: &mut impl BufRead,
    output: &mut impl Write,
    kind: ConfirmKind,
) -> Result<Option<ReviewAction>> {
    writeln!(output)?;
    for (_, title, description) in kind.choices() {
        writeln!(output, "{title}\n   {description}")?;
    }
    write!(output, "Choice [1–2] (blank/q cancels and keeps draft): ")?;
    output.flush()?;
    let mut line = String::new();
    let bytes = input
        .read_line(&mut line)
        .context("Cannot read submission choice; no action selected")?;
    if bytes == 0 {
        return Ok(None);
    }
    match line.trim() {
        "" | "q" | "Q" | "\u{1b}" | "\u{3}" => Ok(None),
        "1" => Ok(Some(kind.into_action(true))),
        "2" => Ok(Some(kind.into_action(false))),
        _ => bail!("Invalid choice: enter 1–2 or leave blank; no action selected"),
    }
}

fn choose_terminal(
    label: &str,
    pending_comments: usize,
    last_submitted: Option<&str>,
) -> Result<Option<ReviewAction>> {
    let screen = Screen::enter().context("Cannot enter the review menu")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = run(
        &mut terminal,
        &screen,
        label,
        pending_comments,
        last_submitted,
    );
    let result = if screen.stopped.load(Ordering::Relaxed) {
        Ok(None)
    } else {
        result
    };
    drop(terminal);
    drop(screen);
    result
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    screen: &Screen,
    label: &str,
    pending_comments: usize,
    last_submitted: Option<&str>,
) -> Result<Option<ReviewAction>> {
    terminal.clear()?;
    let mut menu = Menu::new(pending_comments);
    let mut dirty = true;
    loop {
        if screen.stopped.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if dirty {
            terminal.draw(|frame| {
                draw(
                    frame,
                    label,
                    pending_comments,
                    last_submitted,
                    menu.selected,
                    menu.confirming,
                )
            })?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Resize(_, _) => dirty = true,
            Event::Key(key) => {
                if let ControlFlow::Break(action) = menu.key(key) {
                    return Ok(action);
                }
                dirty = true;
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Menu {
    selected: Option<usize>,
    confirming: Option<ConfirmState>,
    pending_comments: usize,
}

impl Menu {
    fn new(pending_comments: usize) -> Self {
        Self {
            selected: None,
            confirming: None,
            pending_comments,
        }
    }

    fn key(&mut self, key: KeyEvent) -> ControlFlow<Option<ReviewAction>> {
        if key.kind == KeyEventKind::Release {
            return ControlFlow::Continue(());
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return ControlFlow::Break(None),
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return ControlFlow::Break(None);
            }
            _ => {}
        }
        if key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER,
        ) {
            return ControlFlow::Continue(());
        }
        if let Some(confirm) = &mut self.confirming {
            let choices = confirm.kind.choices();
            match key.code {
                KeyCode::Up | KeyCode::Left => {
                    confirm.selected = Some(confirm.selected.map_or(choices.len() - 1, |index| {
                        (index + choices.len() - 1) % choices.len()
                    }));
                }
                KeyCode::Down | KeyCode::Right => {
                    confirm.selected = Some(
                        confirm
                            .selected
                            .map_or(0, |index| (index + 1) % choices.len()),
                    );
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    return match confirm.selected.map(|index| choices[index].0) {
                        Some(action) => ControlFlow::Break(Some(action)),
                        None => ControlFlow::Break(None),
                    };
                }
                KeyCode::Char(number @ '1'..='2') if key.kind == KeyEventKind::Press => {
                    return ControlFlow::Break(Some(choices[number as usize - '1' as usize].0));
                }
                KeyCode::Backspace if key.kind == KeyEventKind::Press => {
                    self.confirming = None;
                }
                _ => {}
            }
            return ControlFlow::Continue(());
        }
        match key.code {
            KeyCode::Up | KeyCode::Left => {
                self.selected = Some(self.selected.map_or(CHOICES.len() - 1, |index| {
                    (index + CHOICES.len() - 1) % CHOICES.len()
                }));
            }
            KeyCode::Down | KeyCode::Right => {
                self.selected = Some(self.selected.map_or(0, |index| (index + 1) % CHOICES.len()));
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                return match self.selected.map(|index| CHOICES[index].0) {
                    Some(action) => {
                        if let Some(kind) = ConfirmKind::from_action(action, self.pending_comments)
                        {
                            self.confirming = Some(ConfirmState::new(kind));
                            ControlFlow::Continue(())
                        } else {
                            ControlFlow::Break(Some(action))
                        }
                    }
                    None => ControlFlow::Break(None),
                };
            }
            KeyCode::Char(number @ '1'..='5') if key.kind == KeyEventKind::Press => {
                let action = CHOICES[number as usize - '1' as usize].0;
                if let Some(kind) = ConfirmKind::from_action(action, self.pending_comments) {
                    self.confirming = Some(ConfirmState::new(kind));
                    return ControlFlow::Continue(());
                }
                return ControlFlow::Break(Some(action));
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

fn pending_label(count: usize, last_submitted: Option<&str>) -> String {
    let base = format!(
        "{count} pending comment{}",
        if count == 1 { "" } else { "s" }
    );
    match last_submitted {
        Some(state) if !state.is_empty() => format!("{base} · last submitted: {state}"),
        _ => base,
    }
}

fn centered(area: Rect) -> Rect {
    let width = area.width.min(80);
    let height = area.height.min(20);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn draw(
    frame: &mut Frame,
    label: &str,
    pending_comments: usize,
    last_submitted: Option<&str>,
    selected: Option<usize>,
    confirming: Option<ConfirmState>,
) {
    let dialog = centered(frame.area());
    frame.render_widget(Clear, dialog);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(confirming.map_or(" Finish PR review ", |c| c.kind.title()))
        .title_alignment(Alignment::Center);
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);
    let [heading, pending, _, choices, help, dismissal] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(
        Paragraph::new(label)
            .alignment(Alignment::Center)
            .style(Style::default().add_modifier(Modifier::BOLD)),
        heading,
    );
    frame.render_widget(
        Paragraph::new(pending_label(pending_comments, last_submitted))
            .alignment(Alignment::Center),
        pending,
    );
    if let Some(confirm) = confirming {
        let confirm_choices = confirm.kind.choices();
        let detailed = choices.height >= 4 && choices.width >= 60;
        let items = confirm_choices.iter().map(|(_, title, description)| {
            let mut lines = vec![Line::styled(
                *title,
                Style::default().add_modifier(Modifier::BOLD),
            )];
            if detailed {
                lines.push(Line::from(format!("   {description}")));
            }
            ListItem::new(lines)
        });
        frame.render_stateful_widget(
            List::new(items)
                .highlight_symbol("› ")
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
            choices,
            &mut ListState::default().with_selected(confirm.selected),
        );
        frame.render_widget(
            Paragraph::new("1–2: choose · ↑/↓: select · Enter: confirm")
                .alignment(Alignment::Center),
            help,
        );
        frame.render_widget(
            Paragraph::new(if confirm.selected.is_none() {
                "Backspace: back · Enter / Esc / q / Ctrl-C: cancel; keep draft"
            } else {
                "Backspace: back · Esc / q / Ctrl-C: cancel; keep draft"
            })
            .alignment(Alignment::Center),
            dismissal,
        );
        return;
    }
    let detailed = choices.height >= 10 && choices.width >= 60;
    let items = CHOICES.iter().map(|(_, title, description)| {
        let mut lines = vec![Line::styled(
            *title,
            Style::default().add_modifier(Modifier::BOLD),
        )];
        if detailed {
            lines.push(Line::from(format!("   {description}")));
        }
        ListItem::new(lines)
    });
    frame.render_stateful_widget(
        List::new(items)
            .highlight_symbol("› ")
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        choices,
        &mut ListState::default().with_selected(selected),
    );
    frame.render_widget(
        Paragraph::new("1–5: choose · ↑/↓: select · Enter: confirm").alignment(Alignment::Center),
        help,
    );
    frame.render_widget(
        Paragraph::new(if selected.is_none() {
            "Enter / Esc / q / Ctrl-C: dismiss; keep draft"
        } else {
            "Esc / q / Ctrl-C: dismiss; keep draft"
        })
        .alignment(Alignment::Center),
        dismissal,
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedbackFinishAction {
    Publish,
    Discard,
    Recover,
}

const FEEDBACK_CHOICES_NORMAL: [(FeedbackFinishAction, &str, &str); 2] = [
    (
        FeedbackFinishAction::Publish,
        "1  Reply & publish feedback",
        "Post staged replies and resolve marked threads on GitHub.",
    ),
    (
        FeedbackFinishAction::Discard,
        "2  Discard staged feedback",
        "Archive and clear local feedback drafts; GitHub stays unchanged.",
    ),
];

const FEEDBACK_CHOICES_WITH_RECOVER: [(FeedbackFinishAction, &str, &str); 3] = [
    (
        FeedbackFinishAction::Publish,
        "1  Reply & publish feedback",
        "Post staged replies and resolve marked threads on GitHub.",
    ),
    (
        FeedbackFinishAction::Discard,
        "2  Discard staged feedback",
        "Archive and clear local feedback drafts; GitHub stays unchanged.",
    ),
    (
        FeedbackFinishAction::Recover,
        "3  Recover uncertain publish",
        "Reconcile previous uncertain feedback publish attempts against GitHub.",
    ),
];

/// Feedback-only finish menu for your own stack (`ctrl-shift-x`).
/// Never shows Approve or Request changes.
pub fn choose_feedback(
    stack_label: &str,
    staged_replies: usize,
    staged_resolves: usize,
    uncertain_attempts: usize,
) -> Result<Option<FeedbackFinishAction>> {
    let label = plain_status(stack_label);
    let summary = feedback_summary_label(staged_replies, staged_resolves, uncertain_attempts);
    let choices: &[(FeedbackFinishAction, &str, &str)] = if uncertain_attempts > 0 {
        &FEEDBACK_CHOICES_WITH_RECOVER
    } else {
        &FEEDBACK_CHOICES_NORMAL
    };
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        choose_feedback_terminal(&label, &summary, choices)
    } else {
        choose_feedback_plain(
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
            &label,
            &summary,
            choices,
        )
    }
}

fn feedback_summary_label(
    staged_replies: usize,
    staged_resolves: usize,
    uncertain_attempts: usize,
) -> String {
    let mut parts = vec![
        format!(
            "{staged_replies} staged repl{}",
            if staged_replies == 1 { "y" } else { "ies" }
        ),
        format!(
            "{staged_resolves} resolve{}",
            if staged_resolves == 1 { "" } else { "s" }
        ),
    ];
    if uncertain_attempts > 0 {
        parts.push(format!("{uncertain_attempts} uncertain"));
    }
    parts.join(" · ")
}

fn choose_feedback_plain(
    input: &mut impl BufRead,
    output: &mut impl Write,
    label: &str,
    summary: &str,
    choices: &[(FeedbackFinishAction, &str, &str)],
) -> Result<Option<FeedbackFinishAction>> {
    writeln!(output, "Finish stack feedback — {label}")?;
    writeln!(output, "{summary}\n")?;
    for (_, title, description) in choices {
        writeln!(output, "{title}\n   {description}")?;
    }
    let max = choices.len();
    write!(
        output,
        "Choice [1–{max}] (blank/q cancels and keeps drafts): "
    )?;
    output.flush()?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("Cannot read the feedback choice; no action selected")?;
    match line.trim() {
        "" | "q" | "\u{1b}" | "\u{3}" => Ok(None),
        "1" => Ok(Some(choices[0].0)),
        "2" => Ok(Some(choices[1].0)),
        "3" if choices.len() >= 3 => Ok(Some(choices[2].0)),
        _ => bail!("Invalid choice: enter 1–{max} or leave blank; no action selected"),
    }
}

fn choose_feedback_terminal(
    label: &str,
    summary: &str,
    choices: &[(FeedbackFinishAction, &str, &str)],
) -> Result<Option<FeedbackFinishAction>> {
    let screen = Screen::enter().context("Cannot enter the feedback finish menu")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let result = run_feedback_menu(&mut terminal, &screen, label, summary, choices);
    let result = if screen.stopped.load(Ordering::Relaxed) {
        Ok(None)
    } else {
        result
    };
    drop(terminal);
    drop(screen);
    result
}

fn run_feedback_menu(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    screen: &Screen,
    label: &str,
    summary: &str,
    choices: &[(FeedbackFinishAction, &str, &str)],
) -> Result<Option<FeedbackFinishAction>> {
    terminal.clear()?;
    let mut selected: Option<usize> = None;
    let mut dirty = true;
    loop {
        if screen.stopped.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if dirty {
            terminal.draw(|frame| draw_feedback(frame, label, summary, choices, selected))?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        match event::read()? {
            Event::Resize(_, _) => dirty = true,
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
                    KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(None);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = Some(selected.map_or(choices.len() - 1, |i| {
                            (i + choices.len() - 1) % choices.len()
                        }));
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = Some(selected.map_or(0, |i| (i + 1) % choices.len()));
                    }
                    KeyCode::Enter | KeyCode::Char(' ') if key.kind == KeyEventKind::Press => {
                        return Ok(selected.map(|i| choices[i].0));
                    }
                    KeyCode::Char(ch)
                        if key.kind == KeyEventKind::Press
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        if let Some(digit) = ch.to_digit(10) {
                            let idx = digit as usize;
                            if idx >= 1 && idx <= choices.len() {
                                return Ok(Some(choices[idx - 1].0));
                            }
                        }
                    }
                    _ => {}
                }
                dirty = true;
            }
            _ => {}
        }
    }
}

fn draw_feedback(
    frame: &mut Frame,
    label: &str,
    summary: &str,
    choices: &[(FeedbackFinishAction, &str, &str)],
    selected: Option<usize>,
) {
    let dialog = centered(frame.area());
    frame.render_widget(Clear, dialog);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Finish stack feedback ")
        .title_alignment(Alignment::Center);
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);
    let [heading, pending, _, list_area, help, dismissal] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(
        Paragraph::new(label)
            .alignment(Alignment::Center)
            .style(Style::default().add_modifier(Modifier::BOLD)),
        heading,
    );
    frame.render_widget(
        Paragraph::new(summary).alignment(Alignment::Center),
        pending,
    );
    let detailed = list_area.height >= 6 && list_area.width >= 50;
    let items = choices.iter().map(|(_, title, description)| {
        let mut lines = vec![Line::styled(
            *title,
            Style::default().add_modifier(Modifier::BOLD),
        )];
        if detailed {
            lines.push(Line::from(format!("   {description}")));
        }
        ListItem::new(lines)
    });
    frame.render_stateful_widget(
        List::new(items)
            .highlight_symbol("› ")
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        list_area,
        &mut ListState::default().with_selected(selected),
    );
    frame.render_widget(
        Paragraph::new(format!(
            "1–{}: choose · j/k/↑/↓: select · Space/Enter: confirm",
            choices.len()
        ))
        .alignment(Alignment::Center),
        help,
    );
    frame.render_widget(
        Paragraph::new("Esc / q / Ctrl-C: dismiss; keep drafts").alignment(Alignment::Center),
        dismissal,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use std::io::{Cursor, Read};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn no_default_action_and_dismissal_preserves_the_draft() {
        let mut menu = Menu::default();
        assert_eq!(menu.selected, None);
        assert_eq!(menu.key(key(KeyCode::Enter)), ControlFlow::Break(None));
        for event in [
            key(KeyCode::Esc),
            key(KeyCode::Char('q')),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            menu.selected = Some(0);
            assert_eq!(menu.key(event), ControlFlow::Break(None));
        }
    }

    #[test]
    fn numbers_return_all_five_explicit_actions() {
        for (number, (action, _, _)) in ('1'..='5').zip(CHOICES) {
            let mut menu = Menu::default();
            if matches!(action, ReviewAction::Approve { .. }) {
                assert_eq!(
                    menu.key(key(KeyCode::Char(number))),
                    ControlFlow::Continue(())
                );
                assert_eq!(
                    menu.confirming,
                    Some(ConfirmState::new(ConfirmKind::Approve))
                );
                assert_eq!(
                    menu.key(key(KeyCode::Char('2'))),
                    ControlFlow::Break(Some(ReviewAction::Approve {
                        with_message: false
                    }))
                );
            } else {
                assert_eq!(
                    menu.key(key(KeyCode::Char(number))),
                    ControlFlow::Break(Some(action))
                );
            }
        }
    }

    #[test]
    fn confirmation_supports_numbered_options_arrows_back_and_cancel_for_approve_comment_and_rc() {
        let cases = [
            (
                '2',
                1,
                ConfirmKind::Comment,
                ReviewAction::Comment { with_message: true },
                ReviewAction::Comment {
                    with_message: false,
                },
            ),
            (
                '3',
                0,
                ConfirmKind::Approve,
                ReviewAction::Approve { with_message: true },
                ReviewAction::Approve {
                    with_message: false,
                },
            ),
            (
                '4',
                2,
                ConfirmKind::RequestChanges,
                ReviewAction::RequestChanges { with_message: true },
                ReviewAction::RequestChanges {
                    with_message: false,
                },
            ),
        ];

        for (number, pending, kind, with_comment_action, without_comment_action) in cases {
            // Option 1: with comment / summary.
            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(menu.confirming, Some(ConfirmState::new(kind)));
            assert_eq!(
                menu.key(key(KeyCode::Char('1'))),
                ControlFlow::Break(Some(with_comment_action))
            );

            // Option 2: without comment / summary.
            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(
                menu.key(key(KeyCode::Char('2'))),
                ControlFlow::Break(Some(without_comment_action))
            );

            // Arrow navigation + Enter selects option 1 and option 2.
            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(menu.key(key(KeyCode::Down)), ControlFlow::Continue(()));
            assert_eq!(menu.confirming.unwrap().selected, Some(0));
            assert_eq!(
                menu.key(key(KeyCode::Enter)),
                ControlFlow::Break(Some(with_comment_action))
            );

            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(menu.key(key(KeyCode::Up)), ControlFlow::Continue(()));
            assert_eq!(menu.confirming.unwrap().selected, Some(1));
            assert_eq!(
                menu.key(key(KeyCode::Enter)),
                ControlFlow::Break(Some(without_comment_action))
            );

            // Enter with nothing selected cancels and keeps draft.
            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(menu.key(key(KeyCode::Enter)), ControlFlow::Break(None));

            // Backspace returns to main menu.
            let mut menu = Menu::new(pending);
            assert_eq!(
                menu.key(key(KeyCode::Char(number))),
                ControlFlow::Continue(())
            );
            assert_eq!(menu.confirming, Some(ConfirmState::new(kind)));
            assert_eq!(menu.key(key(KeyCode::Backspace)), ControlFlow::Continue(()));
            assert_eq!(menu.confirming, None);

            // Esc / q / Ctrl-C cancel.
            for cancel_event in [
                key(KeyCode::Esc),
                key(KeyCode::Char('q')),
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ] {
                let mut menu = Menu::new(pending);
                assert_eq!(
                    menu.key(key(KeyCode::Char(number))),
                    ControlFlow::Continue(())
                );
                assert_eq!(menu.key(cancel_event), ControlFlow::Break(None));
            }
        }

        // Comment and RequestChanges with 0 pending comments go straight to editor.
        assert_eq!(
            Menu::new(0).key(key(KeyCode::Char('2'))),
            ControlFlow::Break(Some(ReviewAction::Comment { with_message: true }))
        );
        assert_eq!(
            Menu::new(0).key(key(KeyCode::Char('4'))),
            ControlFlow::Break(Some(ReviewAction::RequestChanges { with_message: true }))
        );

        // Releases, repeats, modified keys, and out-of-range keys do not confirm submission.
        for ignored in [
            KeyEvent::new_with_kind(
                KeyCode::Char('1'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            KeyEvent::new_with_kind(KeyCode::Char('2'), KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT),
            key(KeyCode::Char('3')),
            key(KeyCode::Char('y')),
            key(KeyCode::Char('e')),
            key(KeyCode::Char('x')),
        ] {
            let mut menu = Menu {
                selected: Some(2),
                confirming: Some(ConfirmState::new(ConfirmKind::Approve)),
                pending_comments: 0,
            };
            assert_eq!(menu.key(ignored), ControlFlow::Continue(()));
            assert_eq!(
                menu.confirming,
                Some(ConfirmState::new(ConfirmKind::Approve))
            );
        }
    }

    #[test]
    fn arrows_select_and_wrap_but_do_not_act_until_enter() {
        let mut menu = Menu::default();
        for index in [0, 1, 2, 3, 4, 0] {
            assert_eq!(menu.key(key(KeyCode::Down)), ControlFlow::Continue(()));
            assert_eq!(menu.selected, Some(index));
            if matches!(CHOICES[index].0, ReviewAction::Approve { .. }) {
                assert_eq!(menu.key(key(KeyCode::Enter)), ControlFlow::Continue(()));
                assert_eq!(
                    menu.confirming,
                    Some(ConfirmState::new(ConfirmKind::Approve))
                );
                assert_eq!(menu.key(key(KeyCode::Up)), ControlFlow::Continue(()));
                assert_eq!(
                    menu.key(key(KeyCode::Enter)),
                    ControlFlow::Break(Some(ReviewAction::Approve {
                        with_message: false
                    }))
                );
                menu.confirming = None;
            } else {
                assert_eq!(
                    menu.key(key(KeyCode::Enter)),
                    ControlFlow::Break(Some(CHOICES[index].0))
                );
            }
        }
        for index in [4, 3, 2, 1, 0, 4] {
            assert_eq!(menu.key(key(KeyCode::Up)), ControlFlow::Continue(()));
            assert_eq!(menu.selected, Some(index));
        }
        let mut menu = Menu::default();
        assert_eq!(menu.key(key(KeyCode::Up)), ControlFlow::Continue(()));
        assert_eq!(menu.selected, Some(4));
    }

    #[test]
    fn releases_repeats_and_modified_numbers_do_not_choose() {
        for event in [
            KeyEvent::new_with_kind(
                KeyCode::Char('1'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            KeyEvent::new_with_kind(KeyCode::Char('3'), KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL),
            key(KeyCode::Char('x')),
        ] {
            let mut menu = Menu {
                selected: Some(0),
                confirming: None,
                pending_comments: 0,
            };
            assert_eq!(menu.key(event), ControlFlow::Continue(()));
            assert_eq!(menu.selected, Some(0));
            assert_eq!(menu.confirming, None);
        }
    }

    #[test]
    fn plain_menu_reads_only_needed_lines_for_every_choice() {
        for (number, (action, _, _)) in ('1'..='5').zip(CHOICES) {
            let (prompt_input, expected) = match action {
                ReviewAction::Comment { .. } => (
                    format!(" {number} \r\n2\nReview body\nAnother line\n"),
                    ReviewAction::Comment {
                        with_message: false,
                    },
                ),
                ReviewAction::Approve { .. } => (
                    format!(" {number} \r\n2\nReview body\nAnother line\n"),
                    ReviewAction::Approve {
                        with_message: false,
                    },
                ),
                ReviewAction::RequestChanges { .. } => (
                    format!(" {number} \r\n2\nReview body\nAnother line\n"),
                    ReviewAction::RequestChanges {
                        with_message: false,
                    },
                ),
                other => (format!(" {number} \r\nReview body\nAnother line\n"), other),
            };
            let mut input = Cursor::new(prompt_input);
            let mut output = Vec::new();
            assert_eq!(
                choose_plain(&mut input, &mut output, "PR #42", 2, None).unwrap(),
                Some(expected)
            );
            let mut remaining = String::new();
            input.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, "Review body\nAnother line\n");
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains("2 pending comments"));
            for (_, title, description) in CHOICES {
                assert!(output.contains(title));
                assert!(output.contains(description));
            }
        }
        // With 0 pending comments, Comment and RequestChanges read only one line and open the editor.
        for (number, expected) in [
            ("2", ReviewAction::Comment { with_message: true }),
            ("4", ReviewAction::RequestChanges { with_message: true }),
        ] {
            let mut input = Cursor::new(format!("{number}\nRest\n"));
            assert_eq!(
                choose_plain(&mut input, &mut Vec::new(), "PR #42", 0, None).unwrap(),
                Some(expected)
            );
            let mut remaining = String::new();
            input.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, "Rest\n");
        }
        // Follow-up numbered menu variants in plain mode.
        for (choice, pending, reply, expected) in [
            (
                "3",
                0,
                "1\n",
                Some(ReviewAction::Approve { with_message: true }),
            ),
            (
                "3",
                0,
                "2\n",
                Some(ReviewAction::Approve {
                    with_message: false,
                }),
            ),
            ("3", 0, "\n", None),
            ("3", 0, "q\n", None),
            ("3", 0, "", None),
            (
                "2",
                1,
                "1\n",
                Some(ReviewAction::Comment { with_message: true }),
            ),
            (
                "2",
                1,
                "2\n",
                Some(ReviewAction::Comment {
                    with_message: false,
                }),
            ),
            (
                "4",
                1,
                "1\n",
                Some(ReviewAction::RequestChanges { with_message: true }),
            ),
            (
                "4",
                1,
                "2\n",
                Some(ReviewAction::RequestChanges {
                    with_message: false,
                }),
            ),
        ] {
            let mut input = Cursor::new(format!("{choice}\n{reply}"));
            assert_eq!(
                choose_plain(&mut input, &mut Vec::new(), "PR #42", pending, None).unwrap(),
                expected
            );
        }
        let mut bad = Cursor::new("3\nmaybe\n");
        assert!(choose_plain(&mut bad, &mut Vec::new(), "PR #42", 0, None).is_err());
    }

    #[test]
    fn plain_blank_eof_and_escape_cancel_without_reading_further() {
        for first in ["", "\n", " \t\r\n", "q\n", "\u{1b}\n", "\u{3}\n"] {
            let following = if first.is_empty() {
                ""
            } else {
                "Do not consume\n"
            };
            let mut input = Cursor::new(format!("{first}{following}"));
            assert_eq!(
                choose_plain(&mut input, &mut Vec::new(), "PR", 0, None).unwrap(),
                None
            );
            let mut remaining = String::new();
            input.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, following);
        }
    }

    #[test]
    fn plain_invalid_choice_errors_without_retrying_or_echoing_input() {
        for first in ["0", "6", "approve", "1 2", "\u{1b}[31m"] {
            let mut input = Cursor::new(format!("{first}\n3\n"));
            let error = choose_plain(&mut input, &mut Vec::new(), "PR", 1, None).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Invalid review choice: enter 1–5 or leave blank; no action selected"
            );
            let mut remaining = String::new();
            input.read_to_string(&mut remaining).unwrap();
            assert_eq!(remaining, "3\n");
        }
    }

    #[test]
    fn rendering_is_centered_sanitized_and_safe_in_small_terminals() {
        let label = plain_status("PR #42: untrusted\n\r\t\u{1b}[31m title");
        assert!(!label.chars().any(char::is_control));
        assert_eq!(pending_label(1, None), "1 pending comment");
        assert_eq!(
            pending_label(0, Some("CHANGES_REQUESTED")),
            "0 pending comments · last submitted: CHANGES_REQUESTED"
        );
        assert_eq!(
            centered(Rect::new(2, 4, 120, 40)),
            Rect::new(22, 14, 80, 20)
        );
        for (width, height) in [(120, 40), (80, 20), (40, 12), (10, 4), (1, 1), (0, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| draw(frame, &label, 2, None, None, None))
                .unwrap();
            terminal
                .draw(|frame| draw(frame, &label, 2, Some("COMMENTED"), Some(3), None))
                .unwrap();
            if width >= 80 && height >= 20 {
                let buffer = terminal.backend().buffer();
                let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(text.contains(&label));
                assert!(text.contains("2 pending comments"));
                for (_, title, description) in CHOICES {
                    assert!(text.contains(title));
                    assert!(text.contains(description));
                }
            }
            for kind in [
                ConfirmKind::Comment,
                ConfirmKind::Approve,
                ConfirmKind::RequestChanges,
            ] {
                terminal
                    .draw(|frame| {
                        draw(
                            frame,
                            &label,
                            1,
                            None,
                            Some(2),
                            Some(ConfirmState::new(kind)),
                        )
                    })
                    .unwrap();
                if width >= 80 && height >= 20 {
                    let buffer = terminal.backend().buffer();
                    let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                    for (_, title, description) in kind.choices() {
                        assert!(text.contains(title));
                        assert!(text.contains(description));
                    }
                }
            }
        }
    }

    #[test]
    fn feedback_menu_excludes_approve_and_request_changes() {
        let mut input = Cursor::new("1\n");
        let mut output = Vec::new();
        let choice = choose_feedback_plain(
            &mut input,
            &mut output,
            "org/repo",
            "2 staged replies · 1 resolve",
            &FEEDBACK_CHOICES_NORMAL,
        )
        .unwrap();
        assert_eq!(choice, Some(FeedbackFinishAction::Publish));
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains("Reply & publish feedback"));
        assert!(!rendered.contains("Approve"));
        assert!(!rendered.contains("Request changes"));
    }
}
