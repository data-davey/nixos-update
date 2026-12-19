//! Best-effort presentation. Scope lifetimes follow the synchronous workflow.
use std::{
    cell::RefCell,
    fmt,
    io::{self, Write},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Level {
    Quiet,
    Normal,
    Verbose,
}
thread_local! {
    static LEVEL: std::cell::Cell<Level> = const { std::cell::Cell::new(Level::Quiet) };
    static ACTIVE: RefCell<Vec<Stage>> = const { RefCell::new(Vec::new()) };
}
pub fn configure(level: Level) {
    LEVEL.set(level);
}
pub fn visible() -> bool {
    LEVEL.get() != Level::Quiet
}
pub fn verbose() -> bool {
    LEVEL.get() == Level::Verbose
}
pub fn line(message: fmt::Arguments<'_>) {
    if visible() {
        progress_line(&rendered_line(message), false);
    }
}
struct Stage {
    label: String,
    start: Instant,
    last: Instant,
}
pub struct Operation {
    active: bool,
}
pub fn begin(label: impl Into<String>) -> Operation {
    if visible() {
        let label = label.into();
        line(format_args!("{label}..."));
        let start = Instant::now();
        ACTIVE.with_borrow_mut(|stack| {
            stack.push(Stage {
                label,
                start,
                last: start,
            })
        });
    }
    Operation { active: visible() }
}
impl Operation {
    fn end(&mut self, outcome: &str) {
        if self.active {
            let stage = ACTIVE.with_borrow_mut(|stack| stack.pop().unwrap());
            line(format_args!(
                "{} {outcome} ({})",
                stage.label,
                elapsed(stage.start.elapsed())
            ));
            self.active = false;
        }
    }
    pub fn done(mut self) {
        self.end("completed");
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.end("failed");
    }
}
pub fn operation<T, E>(
    label: impl Into<String>,
    action: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let stage = begin(label);
    let result = action()?;
    stage.done();
    Ok(result)
}
pub fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}
pub fn heartbeat(now: Instant) {
    ACTIVE.with_borrow_mut(|stack| {
        if let Some(stage) = stack.last_mut() {
            if now.duration_since(stage.last) >= Duration::from_secs(20) {
                stage.last = now;
                let message = format!(
                    "Waiting for {} — elapsed {}",
                    stage.label,
                    elapsed(now.duration_since(stage.start))
                );
                progress_line(&rendered_line(format_args!("{message}")), true);
            }
        }
    });
}

// Open a separate nonblocking file description for pipes and terminals. Changing
// flags on fd 2 itself would also affect the parent's descriptor and children.
fn progress_line(message: &str, supervising_child: bool) {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let path = "/proc/self/fd/2";
    let kind = std::fs::metadata(path).ok().map(|m| m.file_type());
    if kind.is_some_and(|k| k.is_file()) {
        let _ = io::stderr().lock().write_all(message.as_bytes());
    } else if let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        let _ = file.write(message.as_bytes());
    } else if kind.is_some_and(|k| k.is_fifo()) {
        // splice can write nonblocking to an inherited pipe even when only
        // the parent is allowed to reopen its procfs entry.
        use rustix::pipe::{PipeFlags, SpliceFlags, pipe_with, splice};
        if let Ok((reader, writer)) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK) {
            if rustix::io::write(&writer, message.as_bytes()) == Ok(message.len()) {
                let _ = splice(
                    reader,
                    None,
                    io::stderr(),
                    None,
                    message.len(),
                    SpliceFlags::NONBLOCK,
                );
            }
        }
    } else {
        // systemd may connect stderr to a Unix stream socket.
        let bytes = message.as_bytes();
        let sent = unsafe {
            libc::send(
                2,
                bytes.as_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if sent < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTSOCK) {
            // A parent can pass a writable descriptor that this user cannot
            // reopen (e.g. the VM driver's root-owned serial console).
            // Keep blocking writes out of the subprocess supervision loop.
            if supervising_child {
                return;
            }
            let mut fd = libc::pollfd {
                fd: 2,
                events: libc::POLLOUT,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, 0) } == 1 && fd.revents & libc::POLLOUT != 0 {
                let _ = io::stderr().lock().write(message.as_bytes());
            }
        }
    }
}
pub fn result_line(mut writer: impl Write, message: fmt::Arguments<'_>) {
    let _ = writer.write_all(rendered_line(message).as_bytes());
}
fn rendered_line(message: fmt::Arguments<'_>) -> String {
    let mut line = String::new();
    for word in message.to_string().split_inclusive(char::is_whitespace) {
        let text = word.trim_end_matches(char::is_whitespace);
        if text.contains("://") && text.contains('@')
            || ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"]
                .iter()
                .any(|prefix| text.contains(prefix))
        {
            line.push_str("[withheld]");
            if word.len() > text.len() {
                line.push(' ');
            }
            continue;
        }
        for c in word.chars() {
            if c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
                line.extend(c.escape_default());
            } else {
                line.push(c);
            }
        }
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn waiting_is_periodic_and_scoped() {
        configure(Level::Normal);
        let _ = operation("fixture", || {
            let start = ACTIVE.with_borrow(|s| s[0].start);
            heartbeat(start + Duration::from_secs(19));
            assert_eq!(ACTIVE.with_borrow(|s| s[0].last), start);
            heartbeat(start + Duration::from_secs(20));
            assert_eq!(
                ACTIVE.with_borrow(|s| s[0].last),
                start + Duration::from_secs(20)
            );
            Err::<(), _>(())
        });
        assert!(ACTIVE.with_borrow(|s| s.is_empty()));
        assert_eq!(elapsed(Duration::from_secs(61)), "1m 01s");
        configure(Level::Quiet);
    }
    #[test]
    fn result_stream_failure_and_control_characters() {
        let mut out = Vec::new();
        result_line(&mut out, format_args!("a\n\x1bb"));
        assert_eq!(out, b"a\\n\\u{1b}b\n");
        let mut full = &mut [0u8; 0][..];
        result_line(&mut full, format_args!("dropped"));
    }
}
