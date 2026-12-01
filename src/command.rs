use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
}

impl CommandSpec {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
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
}

#[derive(Debug)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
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

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        let output = command.output()?;
        Ok(CommandOutput {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    fn run_streamed(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        let mut child = command.spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stdout_thread = thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let stderr_thread = thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                let count = stderr.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                io::stderr().write_all(&buffer[..count])?;
                io::stderr().flush()?;
                bytes.extend_from_slice(&buffer[..count]);
            }
            Ok::<_, io::Error>(bytes)
        });
        let status = child.wait()?;
        let stdout = stdout_thread
            .join()
            .map_err(|_| io::Error::other("stdout reader panicked"))??;
        let stderr = stderr_thread
            .join()
            .map_err(|_| io::Error::other("stderr reader panicked"))??;
        Ok(CommandOutput {
            code: status.code(),
            stdout,
            stderr,
        })
    }

    fn run_interactive(&self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        let status = command.status()?;
        Ok(CommandOutput {
            code: status.code(),
            stdout: vec![],
            stderr: vec![],
        })
    }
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
}
