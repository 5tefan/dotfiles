//! Shared terminal session lifecycle, signal handling, and status sanitization
//! for the interactive TUI views (`log_view`, `feedback_view`, `review_menu`).

use std::io::{self, Stdout, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail, ensure};
use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = execute!(
                    io::stdout(),
                    DisableMouseCapture,
                    LeaveAlternateScreen,
                    Show
                );
                let _ = disable_raw_mode();
            }
            previous(info);
        }));
    });
}

pub(crate) struct Screen {
    pub(crate) stopped: Arc<AtomicBool>,
    signals: Vec<signal_hook::SigId>,
    default_signals: Arc<AtomicBool>,
}

impl Screen {
    pub(crate) fn enter() -> Result<Self> {
        install_panic_hook();

        // Unregistering callbacks does not restore default signal handling. Keep
        // these callbacks for the process lifetime, enabled outside a Screen.
        // Install them while enabled so partial setup cannot swallow signals.
        static DEFAULT_SIGNALS: OnceLock<io::Result<Arc<AtomicBool>>> = OnceLock::new();
        let default_signals = match DEFAULT_SIGNALS.get_or_init(|| {
            let enabled = Arc::new(AtomicBool::new(true));
            for signal in [SIGINT, SIGTERM, SIGHUP] {
                signal_hook::flag::register_conditional_default(signal, enabled.clone())?;
            }
            Ok(enabled)
        }) {
            Ok(enabled) => enabled.clone(),
            Err(error) => bail!("Cannot install default signal handlers: {error}"),
        };
        let mut screen = Self {
            stopped: Arc::new(AtomicBool::new(false)),
            signals: Vec::new(),
            default_signals,
        };
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            screen
                .signals
                .push(signal_hook::flag::register(signal, screen.stopped.clone())?);
        }
        screen.default_signals.store(false, Ordering::SeqCst);
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(screen)
    }

    /// Re-enable default SIGINT/SIGTERM/SIGHUP handling so a second signal
    /// terminates the process if an in-flight operation hangs.
    pub(crate) fn allow_force_quit_signal(&self) {
        self.default_signals.store(true, Ordering::SeqCst);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
        self.default_signals.store(true, Ordering::SeqCst);
        for signal in self.signals.drain(..) {
            signal_hook::low_level::unregister(signal);
        }
    }
}

/// RAII wrapper owning `Terminal` above `Screen` so drop order is guaranteed.
pub(crate) struct TuiSession {
    pub(crate) terminal: Terminal<CrosstermBackend<Stdout>>,
    pub(crate) screen: Screen,
}

impl TuiSession {
    pub(crate) fn enter() -> Result<Self> {
        let screen = Screen::enter()?;
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        Ok(Self { terminal, screen })
    }
}

pub(crate) fn plain_status(value: &str) -> String {
    value
        .chars()
        .take(500)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) fn copy_to_clipboard(text: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    #[cfg(windows)]
    let candidates: &[(&str, &[&str])] = &[("clip", &[])];

    let mut last_error = None;
    for &(program, args) in candidates {
        match Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin
                        .write_all(text.as_bytes())
                        .with_context(|| format!("Failed to write to {program}"))?;
                }
                let status = child
                    .wait()
                    .with_context(|| format!("Failed waiting for {program}"))?;
                ensure!(status.success(), "{program} exited with {status}");
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to launch {program}"));
            }
        }
    }
    match last_error {
        Some(error) => Err(error).context("No clipboard command found"),
        None => bail!("No clipboard command available"),
    }
}
