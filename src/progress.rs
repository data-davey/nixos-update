//! Best-effort presentation. Scope lifetimes follow the synchronous workflow.
use std::{
    cell::RefCell,
    fmt,
    io::{self, IsTerminal, Write},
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
#[derive(Clone, Copy, Default)]
struct Display {
    live: bool,
    unicode: bool,
    stdout_rich: bool,
    stdout_color: bool,
    stderr_color: bool,
}

impl Display {
    fn detect(
        color: crate::cli::Color,
        stdout: bool,
        stderr: bool,
        simple: bool,
        no_color: bool,
    ) -> Self {
        let colors = |tty| match color {
            crate::cli::Color::Always => true,
            crate::cli::Color::Never => false,
            crate::cli::Color::Auto => tty && !simple && !no_color,
        };
        Self {
            live: stderr && !simple,
            unicode: false,
            stdout_rich: stdout && !simple,
            stdout_color: colors(stdout),
            stderr_color: colors(stderr),
        }
    }
}
thread_local! {
    static DISPLAY: std::cell::Cell<Display> = Default::default();
    static DRAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static JSON_SUPPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn init(color: crate::cli::Color) {
    use std::os::unix::fs::OpenOptionsExt;
    let simple = std::env::var_os("CI").is_some()
        || std::env::var_os("TERM").as_deref() == Some("dumb".as_ref());
    let mut display = Display::detect(
        color,
        io::stdout().is_terminal(),
        io::stderr().is_terminal(),
        simple,
        std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
    );
    if display.live {
        display.live = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open("/proc/self/fd/2")
            .is_ok()
            && terminal_width().is_some();
    }
    display.unicode = std::env::var_os("TERM").as_deref() != Some("linux".as_ref())
        && ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
            .is_some_and(|locale| {
                locale
                    .to_ascii_lowercase()
                    .replace('-', "")
                    .contains("utf8")
            });
    DISPLAY.set(display);
}

pub fn nix_log_capability(supported: bool) {
    JSON_SUPPORTED.set(supported);
}

pub fn observe_build() -> bool {
    visible() && DISPLAY.get().live && JSON_SUPPORTED.get()
}

pub fn clear() {
    if DRAWN.replace(false) {
        progress_line("\r\x1b[2K", true);
    }
}

#[derive(Clone, Copy)]
pub enum Style {
    Heading,
    Active,
    Success,
    Warning,
    Error,
    Muted,
}

fn styled(text: &str, style: Style, color: bool) -> String {
    if !color {
        return text.into();
    }
    let code = match style {
        Style::Active => "36",
        Style::Heading => "1;34",
        Style::Success => "32",
        Style::Warning => "33",
        Style::Error => "31",
        Style::Muted => "2",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

pub fn section(name: &'static str) {
    if visible() {
        clear();
        progress_line(
            &format!(
                "{}{}\n",
                if combined_terminal() { "\n" } else { "" },
                styled(name, Style::Heading, DISPLAY.get().stderr_color)
            ),
            false,
        );
    }
}

fn action(label: &str, style: Style, message: fmt::Arguments<'_>, color: bool) -> String {
    format!(
        "{} {}",
        styled(&format!("{label:>10}"), style, color),
        rendered_line(message)
    )
}

pub fn notice(label: &'static str, style: Style, message: fmt::Arguments<'_>) {
    clear();
    progress_line(
        &action(label, style, message, DISPLAY.get().stderr_color),
        false,
    );
}

pub fn status(label: &'static str, style: Style, message: fmt::Arguments<'_>) {
    clear();
    let line = action(label, style, message, DISPLAY.get().stderr_color);
    let _ = io::stderr().lock().write_all(line.as_bytes());
}

// Keep redirected stdout byte-compatible with scripts consuming mode results.
pub fn result(
    label: &'static str,
    style: Style,
    plain_prefix: &'static str,
    message: fmt::Arguments<'_>,
) {
    clear();
    let display = DISPLAY.get();
    if display.stdout_color || display.stdout_rich {
        let _ = io::stdout()
            .lock()
            .write_all(action(label, style, message, display.stdout_color).as_bytes());
    } else {
        result_line(io::stdout().lock(), format_args!("{plain_prefix}{message}"));
    }
}

pub fn line(message: fmt::Arguments<'_>) {
    if visible() {
        clear();
        let line = rendered_line(message);
        progress_line(
            &format!(
                "{}\n",
                styled(
                    line.trim_end_matches('\n'),
                    Style::Muted,
                    DISPLAY.get().stderr_color
                )
            ),
            false,
        );
    }
}
pub fn combined_terminal() -> bool {
    let display = DISPLAY.get();
    visible() && display.stdout_rich && display.live
}

pub fn header(
    host: Option<&str>,
    release: Option<&str>,
    branch: Option<&str>,
    generation: Option<u64>,
) {
    if !visible() {
        return;
    }
    let mut fields = Vec::new();
    if let Some(host) = host {
        fields.push(host.to_string());
    }
    if let Some(release) = release {
        let release = if combined_terminal() && !verbose() {
            release.split('.').take(2).collect::<Vec<_>>().join(".")
        } else {
            release.to_owned()
        };
        fields.push(format!("NixOS {release}"));
    }
    if let Some(branch) = branch {
        fields.push(format!("branch {branch}"));
    }
    if let Some(generation) = generation {
        fields.push(format!("generation {generation}"));
    }
    clear();
    let name = styled("nixos-update", Style::Heading, DISPLAY.get().stderr_color);
    let meta = rendered_line(format_args!("{}", fields.join("  |  ")));
    progress_line(&format!("{name}  {meta}"), false);
}

#[derive(Default)]
pub struct Summary {
    pub inputs: Option<String>,
    pub input_names: Vec<String>,
    pub completion: Option<&'static str>,
    pub system: Vec<String>,
    pub git: Option<String>,
    pub unchanged: bool,
    pub disposition: Option<String>,
}

thread_local! {
    static SUMMARY: RefCell<Summary> = RefCell::default();
}

pub fn record(update: impl FnOnce(&mut Summary)) {
    SUMMARY.with_borrow_mut(update);
}

fn summary_field(field: &str) -> (&str, String) {
    let (name, value) = if field == "inputs unchanged" {
        ("Inputs", "Unchanged")
    } else if field == "input refresh skipped (modified flake.lock)" {
        ("Inputs", "Refresh skipped (modified flake.lock)")
    } else if field == "local changes preserved" {
        ("Git", "Local changes preserved")
    } else if field == "commit skipped (local changes), flake.lock unstaged" {
        ("Git", "Commit skipped (local changes), flake.lock unstaged")
    } else if let Some(count) = field
        .strip_suffix(" inputs changed")
        .or_else(|| field.strip_suffix(" input changed"))
    {
        return ("Inputs", format!("{count} updated"));
    } else if field == "input graph changed" {
        ("Inputs", "Graph changed")
    } else if let Some(value) = field.strip_prefix("generation ") {
        ("Generation", value)
    } else if let Some(value) = field.strip_prefix("kernel ") {
        ("Kernel", value)
    } else if field == "No kernel reboot required (booted and configured kernel artefacts match)." {
        ("Kernel reboot", "Not required")
    } else if field == "Reboot required to run the configured kernel release." {
        ("Kernel reboot", "Required")
    } else if field
        == "Kernel release unchanged but kernel artefact changed. Reboot required to run the configured kernel."
    {
        ("Kernel reboot", "Required (kernel artefact changed)")
    } else if field == "Kernel reboot requirement unavailable." {
        ("Kernel reboot", "Unknown")
    } else if field == "existing commit retained" {
        ("Git", "Existing commit retained")
    } else if field == "existing commit verified upstream" {
        ("Git", "Existing commit verified upstream")
    } else if field == "committed locally" {
        ("Git", "Committed locally")
    } else if field == "pushed to upstream" {
        ("Git", "Pushed to upstream")
    } else if field == "flake.lock uncommitted; Git does not represent the updated configuration" {
        (
            "Git",
            "flake.lock uncommitted; Git does not represent the updated configuration",
        )
    } else {
        ("", field)
    };
    (name, value.to_owned())
}

fn append_summary_field(output: &mut String, field: &str, input_names: &[String], color: bool) {
    let (name, value) = summary_field(field);
    output.push_str("           ");
    if !name.is_empty() {
        output.push_str(&styled(&format!("{name:<14}"), Style::Muted, color));
    }
    output.push_str(&rendered_line(format_args!("{value}")));
    if name == "Inputs" && !input_names.is_empty() {
        for input in input_names {
            output.push_str("                         ");
            output.push_str(&rendered_line(format_args!("{input}")));
        }
    }
}

pub fn finish(mode: crate::cli::Mode, code: i32, duration: Duration) {
    let mut summary = SUMMARY.take();
    let elapsed = elapsed(duration);
    if code != 0 {
        status("Failed", Style::Error, format_args!("{mode:?} ({elapsed})"));
        return;
    }
    let label = if summary.unchanged {
        "Unchanged"
    } else {
        "Finished"
    };
    let style = if summary.unchanged {
        Style::Muted
    } else {
        Style::Success
    };
    let mut fields = Vec::new();
    if summary.unchanged {
        fields.push("system already deployed".to_owned());
    }
    if let Some(inputs) = summary.inputs {
        fields.push(inputs);
    }
    fields.append(&mut summary.system);
    if let Some(git) = &summary.git {
        fields.push(git.clone());
    }
    if let Some(message) = summary.disposition {
        if combined_terminal() && !verbose() {
            let display = DISPLAY.get();
            let mut output = String::from("\n");
            output.push_str(&action(
                "Finished",
                Style::Success,
                format_args!(
                    "{} ({elapsed})",
                    if summary.unchanged {
                        "System is up to date"
                    } else {
                        summary.completion.map_or(message.as_str(), |value| value)
                    }
                ),
                display.stdout_color,
            ));
            for field in fields {
                if field == "system already deployed" {
                    continue;
                }
                append_summary_field(
                    &mut output,
                    &field,
                    &summary.input_names,
                    display.stdout_color,
                );
            }
            clear();
            let _ = io::stdout().lock().write_all(output.as_bytes());
            return;
        }
        result(
            "Complete",
            Style::Success,
            "Complete: ",
            format_args!("{message}"),
        );
    }
    if fields.is_empty() {
        fields.push(format!("{mode:?}"));
    }
    status(
        label,
        style,
        format_args!("{} ({elapsed})", fields.join("  |  ")),
    );
}

struct Stage {
    internal: bool,
    success: &'static str,
    label: String,
    start: Instant,
    last: Instant,
    hosts: Option<(usize, usize)>,
}
pub struct Operation {
    active: bool,
}
pub fn begin(success: &'static str, label: impl Into<String>) -> Operation {
    scope(success, label, false)
}

pub fn begin_internal(success: &'static str, label: impl Into<String>) -> Operation {
    scope(success, label, true)
}

fn scope(success: &'static str, label: impl Into<String>, internal: bool) -> Operation {
    if visible() {
        let label = label.into();
        clear();
        if (!internal || verbose()) && !DISPLAY.get().live {
            line(format_args!("{label}..."));
        }
        let start = Instant::now();
        ACTIVE.with_borrow_mut(|stack| {
            stack.push(Stage {
                internal,
                success,
                label,
                start,
                last: start,
                hosts: None,
            })
        });
    }
    Operation { active: visible() }
}
impl Operation {
    fn end(&mut self, outcome: &str) {
        if self.active {
            let stage = ACTIVE.with_borrow_mut(|stack| stack.pop().unwrap());
            clear();
            let (label, style) = if outcome == "completed" {
                (stage.success, Style::Success)
            } else {
                ("Failed", Style::Error)
            };
            self.active = false;
            if outcome == "completed" && !verbose() && (stage.internal || DISPLAY.get().live) {
                return;
            }
            let elapsed = elapsed(stage.start.elapsed());
            let message = if DISPLAY.get().live {
                format!("{} ({elapsed})", stage.label)
            } else {
                format!("{} {outcome} ({elapsed})", stage.label)
            };
            progress_line(
                &action(
                    label,
                    style,
                    format_args!("{message}"),
                    DISPLAY.get().stderr_color,
                ),
                false,
            );
        }
    }
    fn run<T, E>(self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let result = action()?;
        self.done();
        Ok(result)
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
    success: &'static str,
    label: impl Into<String>,
    action: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    begin(success, label).run(action)
}

pub fn internal<T, E>(
    success: &'static str,
    label: impl Into<String>,
    action: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    scope(success, label, true).run(action)
}
pub fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}
pub fn hosts_verified(done: usize, total: usize) {
    ACTIVE.with_borrow_mut(|stack| {
        if let Some(stage) = stack.last_mut() {
            stage.hosts = Some((done, total));
        }
    });
}

fn bar(done: u64, total: u64) -> String {
    let filled = (u128::from(done) * 10 / u128::from(total)) as usize;
    format!("[{}{}]", "=".repeat(filled), "-".repeat(10 - filled))
}

fn terminal_width() -> Option<usize> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col >= 2)
        .then_some(usize::from(size.ws_col))
}

fn spinner_frame(tick: u128, unicode: bool) -> char {
    let frames: &[char] = if unicode {
        &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏']
    } else {
        &['|', '/', '-', '\\']
    };
    frames[(tick % frames.len() as u128) as usize]
}

pub fn heartbeat(
    now: Instant,
    transfer: Option<(u64, u64)>,
    builds: Option<(u64, u64)>,
    prompt: bool,
) {
    let live = DISPLAY.get().live && !prompt;
    ACTIVE.with_borrow_mut(|stack| {
        let hosts = stack.iter().rev().find_map(|stage| stage.hosts);
        let Some(stage) = stack
            .iter_mut()
            .rev()
            .find(|stage| verbose() || !stage.internal)
        else {
            return;
        };
        let interval = if live {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(20)
        };
        if now.duration_since(stage.last) < interval {
            return;
        }
        stage.last = now;
        let duration = now.duration_since(stage.start);
        let elapsed = elapsed(duration);
        if live {
            let spinner = spinner_frame(duration.as_millis() / 100, DISPLAY.get().unicode);
            let mut text = format!(" {elapsed} ");
            if let Some((done, total)) = transfer {
                text.push_str(&format!("{} {done}/{total} B ", bar(done, total)));
            } else if let Some((built, running)) = builds {
                text.push_str(&format!("{built} built, {running} building | "));
            } else if let Some((done, total)) = hosts {
                text.push_str(&format!(
                    "{} {done}/{total} hosts ",
                    bar(done as u64, total as u64)
                ));
            }
            // Clip the ASCII body before attaching the single-column spinner and styling.
            let label = rendered_line(format_args!("{}", stage.label));
            text.extend(
                label
                    .trim_end()
                    .chars()
                    .map(|c| if c.is_ascii() { c } else { '?' }),
            );
            let Some(width) = terminal_width() else {
                clear();
                return;
            };
            text.truncate(width - 2);
            let text = styled(
                &format!("{spinner}{text}"),
                Style::Active,
                DISPLAY.get().stderr_color,
            );
            progress_line(&format!("\r\x1b[2K{text}"), true);
            DRAWN.set(true);
        } else {
            let message = rendered_line(format_args!(
                "Waiting for {} — elapsed {elapsed}",
                stage.label
            ));
            progress_line(&message, true);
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
    clear();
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
    fn completion_summary_aligns_labels_and_input_names() {
        let mut output = String::new();
        append_summary_field(
            &mut output,
            "2 inputs changed",
            &["nixpkgs".into(), "umbriel".into()],
            false,
        );
        append_summary_field(&mut output, "generation 175 -> 176", &[], false);
        append_summary_field(&mut output, "pushed to upstream", &[], false);
        assert_eq!(
            output,
            concat!(
                "           Inputs        2 updated\n",
                "                         nixpkgs\n",
                "                         umbriel\n",
                "           Generation    175 -> 176\n",
                "           Git           Pushed to upstream\n",
            )
        );
    }

    #[test]
    fn completion_summary_labels_all_known_outcomes() {
        for (field, label, value) in [
            ("inputs unchanged", "Inputs", "Unchanged"),
            ("1 input changed", "Inputs", "1 updated"),
            ("input graph changed", "Inputs", "Graph changed"),
            (
                "existing commit retained",
                "Git",
                "Existing commit retained",
            ),
            (
                "existing commit verified upstream",
                "Git",
                "Existing commit verified upstream",
            ),
            ("committed locally", "Git", "Committed locally"),
            ("pushed to upstream", "Git", "Pushed to upstream"),
            (
                "flake.lock uncommitted; Git does not represent the updated configuration",
                "Git",
                "flake.lock uncommitted; Git does not represent the updated configuration",
            ),
            (
                "No kernel reboot required (booted and configured kernel artefacts match).",
                "Kernel reboot",
                "Not required",
            ),
            (
                "Reboot required to run the configured kernel release.",
                "Kernel reboot",
                "Required",
            ),
            (
                "Kernel release unchanged but kernel artefact changed. Reboot required to run the configured kernel.",
                "Kernel reboot",
                "Required (kernel artefact changed)",
            ),
            (
                "Kernel reboot requirement unavailable.",
                "Kernel reboot",
                "Unknown",
            ),
        ] {
            assert_eq!(summary_field(field), (label, value.to_owned()));
        }
    }

    #[test]
    fn waiting_is_periodic_and_scoped() {
        configure(Level::Normal);
        let _ = operation("Checked", "fixture", || {
            let start = ACTIVE.with_borrow(|s| s[0].start);
            heartbeat(start + Duration::from_secs(19), None, None, false);
            assert_eq!(ACTIVE.with_borrow(|s| s[0].last), start);
            heartbeat(start + Duration::from_secs(20), None, None, false);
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
    fn full_stderr_pipe_does_not_block_the_supervision_tick() {
        use rustix::pipe::{PipeFlags, pipe_with};
        use std::{
            os::fd::AsRawFd,
            process::{Command, Stdio},
            thread,
        };
        const PROBE: &str = "NIXOS_UPDATE_TEST_FULL_PROGRESS_PIPE";
        if std::env::var_os(PROBE).is_some() {
            configure(Level::Normal);
            let stage = begin("Checked", "probe");
            heartbeat(Instant::now() + Duration::from_secs(21), None, None, false);
            stage.done();
            return;
        }
        let (_reader, writer) = pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC).unwrap();
        while rustix::io::write(&writer, &[0; 4096]).is_ok() {}
        assert_eq!(
            unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, 0) },
            0
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "progress::tests::full_stderr_pipe_does_not_block_the_supervision_tick",
            ])
            .env(PROBE, "1")
            .stdout(Stdio::null())
            .stderr(writer)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("progress blocked on a full stderr pipe");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn capabilities_are_per_stream_and_animation_is_independent_of_colour() {
        use crate::cli::Color::*;
        let mixed = Display::detect(Auto, false, true, false, false);
        assert!(mixed.live && mixed.stderr_color && !mixed.stdout_color);
        let stdout = Display::detect(Auto, true, false, false, false);
        assert!(stdout.stdout_color && !stdout.live && !stdout.stderr_color);
        let plain = Display::detect(Auto, true, true, true, false);
        assert!(!plain.live && !plain.stderr_color && !plain.stdout_color);
        for (color, no_color) in [(Auto, true), (Never, false)] {
            let mono = Display::detect(color, true, true, false, no_color);
            assert!(mono.live && !mono.stderr_color && !mono.stdout_color);
        }
        let forced = Display::detect(Always, false, false, true, true);
        assert!(forced.stdout_color && forced.stderr_color && !forced.live);
    }

    #[test]
    fn labels_align_and_only_renderer_styles_are_trusted() {
        for (label, style) in [
            ("Resolved", Style::Success),
            ("Failed", Style::Error),
            ("Skipped", Style::Muted),
            ("Unchanged", Style::Muted),
            ("Published", Style::Success),
        ] {
            let plain = action(label, style, format_args!("fixture"), false);
            assert_eq!(plain.find("fixture"), Some(11));
        }
        let line = action(
            "Resolved",
            Style::Success,
            format_args!("ghp_private \x1b[2J"),
            true,
        );
        assert_eq!(line, "\x1b[32m  Resolved\x1b[0m [withheld] \\u{1b}[2J\n");
        assert_eq!(bar(u64::MAX, u64::MAX), "[==========]");
        assert_eq!(
            styled("working", Style::Active, true),
            "\x1b[36mworking\x1b[0m"
        );
        assert_eq!(spinner_frame(0, true), '⠋');
        assert_eq!(spinner_frame(7, true), '⠧');
        assert_eq!(spinner_frame(0, false), '|');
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
