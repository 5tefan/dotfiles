//! Pager wrapper that avoids invoking `less` when output fits on one screen.
//!
//! Unlike `less -F`, this never opens `/dev/tty` or calls `tcsetattr(TCSAFLUSH)`
//! for short output, so typeahead entered while the command finishes is kept.

use std::env;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::process::{Command, ExitCode, Stdio};
use std::thread;

#[cfg(unix)]
mod sys {
    use std::ffi::{c_int, c_ulong};
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    const TIOCGWINSZ: c_ulong = 0x4008_7468;

    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: c_ulong = 0x5413;

    const SIGINT: c_int = 2;
    const SIG_IGN: usize = 1;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
    }

    pub fn terminal_size(stdout: &std::io::Stdout) -> Option<(usize, usize)> {
        let mut ws = Winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `ws` is a valid `Winsize` pointer for `TIOCGWINSZ`.
        let rc = unsafe { ioctl(stdout.as_raw_fd(), TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
            Some((usize::from(ws.ws_row), usize::from(ws.ws_col)))
        } else {
            None
        }
    }

    pub fn ignore_sigint() {
        // SAFETY: Setting `SIGINT` to `SIG_IGN` is async-signal-safe and standard POSIX.
        unsafe {
            signal(SIGINT, SIG_IGN);
        }
    }
}

#[cfg(not(unix))]
mod sys {
    pub fn terminal_size(_stdout: &std::io::Stdout) -> Option<(usize, usize)> {
        None
    }

    pub fn ignore_sigint() {}
}

fn env_usize(name: &str) -> Option<usize> {
    env::var(name)
        .ok()?
        .parse::<usize>()
        .ok()
        .filter(|&v| v > 0)
}

fn has_zed_agent_marker(val: &str) -> bool {
    val.contains("zed-agent-terminal-")
}

fn in_zed_agent() -> bool {
    ["TEMP", "TMP", "TMPDIR"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .any(|val| has_zed_agent_marker(&val))
}

fn get_dimensions(stdout: &io::Stdout) -> (usize, usize) {
    if let Some((rows, cols)) = sys::terminal_size(stdout) {
        return (rows, cols);
    }
    let rows = env_usize("LINES").unwrap_or(24);
    let cols = env_usize("COLUMNS").unwrap_or(80);
    (rows, cols)
}

/// Computes the visual column width of a line after stripping ANSI escape
/// sequences and expanding tabs to 8-column stops.
fn visual_width(line: &[u8]) -> usize {
    let text = String::from_utf8_lossy(line);
    let mut chars = text.chars().peekable();
    let mut width = 0usize;

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                // CSI: ESC [ ... final byte 0x40..=0x7e
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Other 2-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' | '\n' => {}
            '\t' => {
                width += 8 - (width % 8);
            }
            c if c.is_control() => {}
            _ => {
                width += 1;
            }
        }
    }

    width
}

fn visual_rows(line: &[u8], cols: usize) -> usize {
    let width = visual_width(line);
    if width == 0 {
        1
    } else {
        width.div_ceil(cols.max(1))
    }
}

fn write_all_ignore_broken_pipe(w: &mut impl Write, data: &[u8]) -> io::Result<bool> {
    match w.write_all(data) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

fn copy_ignore_broken_pipe(r: &mut impl Read, w: &mut impl Write) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        if !write_all_ignore_broken_pipe(w, &buf[..n])? {
            return Ok(());
        }
    }
}

fn run() -> io::Result<ExitCode> {
    let stdout = io::stdout();
    let stdin = io::stdin();

    if !stdout.is_terminal() || in_zed_agent() {
        let mut reader = stdin.lock();
        let mut out = stdout.lock();
        copy_ignore_broken_pipe(&mut reader, &mut out)?;
        return Ok(ExitCode::SUCCESS);
    }

    let (rows, cols) = get_dimensions(&stdout);
    // Leave one row for the shell prompt, matching `less -F`.
    let max_rows = rows.saturating_sub(1).max(1);
    // Cap how many bytes we buffer for a single line without `\n` (e.g. minified files).
    let max_buf_bytes = max_rows.saturating_mul(cols).saturating_mul(8).max(4096);

    let mut reader = BufReader::new(stdin);
    let mut buffered: Vec<u8> = Vec::new();
    let mut line: Vec<u8> = Vec::new();
    let mut used_rows = 0usize;
    let mut overflow = false;

    loop {
        line.clear();
        let budget = max_buf_bytes.saturating_sub(buffered.len()).max(1) as u64;
        let n = reader.by_ref().take(budget).read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        buffered.extend_from_slice(&line);
        used_rows += visual_rows(&line, cols);
        if used_rows > max_rows || buffered.len() >= max_buf_bytes {
            overflow = true;
            break;
        }
    }

    if !overflow {
        let mut out = stdout.lock();
        let _ = write_all_ignore_broken_pipe(&mut out, &buffered)?;
        let _ = out.flush();
        return Ok(ExitCode::SUCCESS);
    }

    sys::ignore_sigint();
    let mut child = match Command::new("less")
        .arg("-RX")
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            // Fallback: write directly to stdout if `less` cannot be started.
            let mut out = stdout.lock();
            if write_all_ignore_broken_pipe(&mut out, &buffered)? {
                copy_ignore_broken_pipe(&mut reader, &mut out)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
    };

    if let Some(mut less_stdin) = child.stdin.take() {
        // Stream to `less` on a background thread so `child.wait()` returns
        // immediately when the user quits `less`, even if stdin is still blocked.
        thread::spawn(move || {
            if let Ok(true) = write_all_ignore_broken_pipe(&mut less_stdin, &buffered) {
                let _ = copy_ignore_broken_pipe(&mut reader, &mut less_stdin);
            }
        });
    }

    let status = child.wait()?;
    let code = status.code().unwrap_or(0).clamp(0, 255) as u8;
    Ok(ExitCode::from(code))
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "smart-pager: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_ascii_width() {
        assert_eq!(visual_width(b"hello\n"), 5);
        assert_eq!(visual_width(b"\n"), 0);
        assert_eq!(visual_width(b"hello\r\n"), 5);
    }

    #[test]
    fn strips_csi_and_osc_escapes() {
        assert_eq!(visual_width(b"\x1b[31mmodified:\x1b[m file.rs\n"), 17);
        assert_eq!(
            visual_width(b"\x1b]8;;https://example.com\x07link\x1b]8;;\x07\n"),
            4
        );
        assert_eq!(
            visual_width(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n"),
            4
        );
    }

    #[test]
    fn expands_tabs() {
        assert_eq!(visual_width(b"\tfoo\n"), 11);
        assert_eq!(visual_width(b"ab\tfoo\n"), 11);
        assert_eq!(visual_width(b"12345678\tx\n"), 17);
    }

    #[test]
    fn counts_wrapped_rows() {
        assert_eq!(visual_rows(b"\n", 80), 1);
        assert_eq!(visual_rows(&vec![b'a'; 80], 80), 1);
        assert_eq!(visual_rows(&vec![b'a'; 81], 80), 2);
        assert_eq!(visual_rows(&vec![b'a'; 160], 80), 2);
        assert_eq!(visual_rows(&vec![b'a'; 161], 80), 3);
    }

    #[test]
    fn detects_zed_agent_temp_dir() {
        assert!(has_zed_agent_marker(
            "/private/var/folders/xn/abc/T/zed-agent-terminal-RQiVMr"
        ));
        assert!(!has_zed_agent_marker("/tmp"));
        assert!(!has_zed_agent_marker("/var/folders/xn/abc/T/"));
    }
}
