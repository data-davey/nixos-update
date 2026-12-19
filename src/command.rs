use std::{
    ffi::OsString,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, AtomicI32, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    isolated_git: bool,
    environment: Vec<(OsString, OsString)>,
}

impl CommandSpec {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            isolated_git: false,
            environment: Vec::new(),
        }
    }
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }
    pub fn cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.cwd = Some(path.into());
        self
    }
    pub fn isolated_git(mut self) -> Self {
        self.isolated_git = true;
        self
    }

    #[cfg(test)]
    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.environment.iter().cloned());
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        if self.isolated_git || (cfg!(test) && self.program == "git") {
            command
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_ALLOW_PROTOCOL", "file")
                .env(
                    "GIT_CEILING_DIRECTORIES",
                    self.cwd
                        .as_deref()
                        .and_then(|cwd| cwd.parent())
                        .unwrap_or(std::path::Path::new("/")),
                );
        }
        command
    }
}

#[derive(Debug)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn termination(&self) -> String {
        match (self.code, self.signal) {
            (Some(code), _) => format!("exit status {code}"),
            (_, Some(signal)) => format!("signal {signal}"),
            _ => "unknown termination".to_owned(),
        }
    }
}

pub fn describe_outcome(outcome: &io::Result<CommandOutput>) -> String {
    match outcome {
        Ok(output) => output.termination(),
        Err(error) => error.to_string(),
    }
}

pub trait CommandRunner {
    fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput>;

    fn run_streamed(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        self.run(spec)
    }

    fn run_interactive(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        self.run(spec)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

static CANCELLATION: AtomicI32 = AtomicI32::new(0);
static SUBREAPER: AtomicBool = AtomicBool::new(false);
static PROCESS_OWNERSHIP_UNKNOWN: AtomicBool = AtomicBool::new(false);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);
const CANCELLATION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
#[error("command outcome uncertain: {0}")]
pub struct UncertainCommand(String);

impl UncertainCommand {
    pub fn error(reason: impl Into<String>) -> io::Error {
        io::Error::other(Self(reason.into()))
    }

    pub fn from_error(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|cause| cause.is::<Self>())
    }
}

fn unresolved(reason: impl Into<String>) -> io::Error {
    PROCESS_OWNERSHIP_UNKNOWN.store(true, Ordering::Relaxed);
    UncertainCommand::error(reason)
}

extern "C" fn request_cancellation(signal: libc::c_int) {
    CANCELLATION.store(signal, Ordering::Relaxed);
}

pub fn install_process_supervision() -> io::Result<()> {
    // The CLI runs one command at a time. Orphaned descendants are adopted
    // here even if they created a new session or closed the capture pipes.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    SUBREAPER.store(true, Ordering::Relaxed);
    // The handler only stores the signal number in a lock-free atomic.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = request_cancellation as *const () as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn adopted_children_are_running() -> io::Result<bool> {
    if !SUBREAPER.load(Ordering::Relaxed) {
        return Ok(false);
    }
    // The direct child has already been reaped and this CLI starts no other
    // commands in parallel. Reap exited adoptees before checking live ones.
    loop {
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            0 => return Ok(true),
            pid if pid > 0 => continue,
            _ => {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ECHILD) => return Ok(false),
                    Some(libc::EINTR) => continue,
                    _ => return Err(error),
                }
            }
        }
    }
}

struct Capture<R> {
    reader: Option<R>,
    bytes: Vec<u8>,
    limit: usize,
}

impl<R: Read + AsRawFd> Capture<R> {
    fn new(reader: R, limit: usize) -> io::Result<Self> {
        let fd = reader.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            reader: Some(reader),
            bytes: Vec::new(),
            limit,
        })
    }

    fn drain(&mut self) -> io::Result<bool> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(false);
        };
        let mut buffer = [0; 8192];
        // Bound the work per turn so output cannot starve exit and signal checks.
        for _ in 0..8 {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    self.reader = None;
                    break;
                }
                Ok(length) => {
                    let retained = length.min(self.limit.saturating_sub(self.bytes.len()));
                    self.bytes.extend_from_slice(&buffer[..retained]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(self.reader.is_some())
    }
}

impl SystemRunner {
    fn captured(&self, spec: &CommandSpec, stdin: Stdio) -> io::Result<CommandOutput> {
        if PROCESS_OWNERSHIP_UNKNOWN.load(Ordering::Relaxed) {
            return Err(UncertainCommand::error(
                "an earlier command may still have running processes",
            ));
        }
        if CANCELLATION.load(Ordering::Relaxed) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "command cancelled before dispatch",
            ));
        }
        let mut child = spec
            .command()
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let monitor_error = |error| unresolved(format!("could not supervise subprocess: {error}"));
        let mut stdout = Capture::new(child.stdout.take().expect("piped stdout"), usize::MAX)
            .map_err(monitor_error)?;
        let mut stderr = Capture::new(child.stderr.take().expect("piped stderr"), 8192)
            .map_err(monitor_error)?;
        let mut cancellation = None;
        let mut exited = None;
        loop {
            crate::progress::heartbeat(Instant::now());
            let stdout_open = stdout.drain().map_err(monitor_error)?;
            let stderr_open = stderr.drain().map_err(monitor_error)?;
            if exited.is_none() {
                let signal = CANCELLATION.load(Ordering::Relaxed);
                if signal != 0 && cancellation.is_none() {
                    // Keep the foreground group for terminal prompts and
                    // target only the direct child while its PID is owned.
                    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
                    cancellation = Some((signal, Instant::now()));
                }
                if let Some(status) = child.try_wait().map_err(monitor_error)? {
                    exited = Some((status, Instant::now()));
                } else if cancellation
                    .is_some_and(|(_, since)| since.elapsed() >= CANCELLATION_TIMEOUT)
                {
                    return Err(unresolved(
                        "the direct child did not exit after cancellation",
                    ));
                }
            }
            if let Some((status, since)) = exited {
                let descendants = adopted_children_are_running().map_err(monitor_error)?;
                if !stdout_open && !stderr_open && !descendants {
                    if let Some((signal, _)) = cancellation {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            format!(
                                "cancellation signal {signal} received; command effects require verification"
                            ),
                        ));
                    }
                    return Ok(CommandOutput {
                        code: status.code(),
                        signal: status.signal(),
                        stdout: stdout.bytes,
                        stderr: stderr.bytes,
                    });
                }
                if since.elapsed() >= SETTLE_TIMEOUT {
                    return Err(unresolved(
                        "the direct child exited but descendants are still running or output pipes remain open",
                    ));
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        self.captured(spec, Stdio::null())
    }

    fn run_streamed(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        self.captured(spec, Stdio::inherit())
    }

    fn run_interactive(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        // Children can use the controlling terminal for native prompts.
        self.captured(spec, Stdio::inherit())
    }
}
pub fn redacted_diagnostics(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        String::from("no subprocess diagnostics")
    } else {
        String::from("subprocess diagnostics withheld because they may contain credentials")
    }
}

#[cfg(test)]
pub fn test_git_command() -> Command {
    CommandSpec::new("git").isolated_git().command()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeRunner(RefCell<Vec<CommandSpec>>);
    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
            self.0.borrow_mut().push(spec.clone());
            Ok(CommandOutput {
                code: Some(0),
                signal: None,
                stdout: b"ok".to_vec(),
                stderr: vec![],
            })
        }
    }

    #[test]
    fn runner_receives_argv_as_distinct_values() {
        let runner = FakeRunner::default();
        let spec = CommandSpec::new("git").args(["-C", "/path with spaces", "status"]);
        let output = runner.run(&spec).unwrap();
        assert_eq!(output.stdout, b"ok");
        assert_eq!(
            runner.0.borrow()[0].args,
            ["-C", "/path with spaces", "status"].map(OsString::from)
        );
    }
    #[test]
    fn subprocess_signal_is_reported_separately_from_exit_status() {
        let result = SystemRunner
            .run(&CommandSpec::new("sh").args(["-c", "kill -TERM $$"]))
            .unwrap();
        assert_eq!(result.code, None);
        assert_eq!(result.signal, Some(libc::SIGTERM));
        assert_eq!(result.termination(), format!("signal {}", libc::SIGTERM));
    }
}
