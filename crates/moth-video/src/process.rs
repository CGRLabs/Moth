//! The process boundary.
//!
//! yt-dlp, FFmpeg and `tar` are all spawned through [`ProcessRunner`]. Tests
//! inject a scripted runner, so no test ever needs a live binary, a network or
//! a real subprocess.
//!
//! Requests never carry secrets into error messages: only the program path is
//! named, never the argv (which can contain forwarded cookies).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use moth_core::{EngineError, ErrorCode};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

/// Default cap on captured stdout (matches the TypeScript resolver cap).
pub const DEFAULT_OUTPUT_CAP_BYTES: usize = 24 * 1024 * 1024;
/// How much stderr tail is kept for diagnostics.
pub const STDERR_TAIL_BYTES: usize = 16 * 1024;

/// Receives each line of stdout/stderr as it is produced.
pub type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// One subprocess invocation.
#[derive(Clone)]
pub struct ProcessRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Called for every stdout and stderr line. Used for MOTH_PROGRESS.
    pub on_line: Option<LineSink>,
    pub timeout: Option<Duration>,
    /// Cap on captured stdout. 0 means [`DEFAULT_OUTPUT_CAP_BYTES`].
    pub output_cap: usize,
}

impl ProcessRequest {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            on_line: None,
            timeout: None,
            output_cap: DEFAULT_OUTPUT_CAP_BYTES,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn on_line(mut self, sink: LineSink) -> Self {
        self.on_line = Some(sink);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn output_cap(mut self, cap: usize) -> Self {
        self.output_cap = cap;
        self
    }
}

impl std::fmt::Debug for ProcessRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Deliberately omits args: they can carry forwarded credentials.
        f.debug_struct("ProcessRequest")
            .field("program", &self.program)
            .field("cwd", &self.cwd)
            .field("timeout", &self.timeout)
            .field("output_cap", &self.output_cap)
            .finish_non_exhaustive()
    }
}

/// What a finished process produced. A non-zero exit is still an `Ok` value;
/// the caller decides whether it is an error and which code it maps to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl ProcessOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Last non-empty stderr line, for a one-line diagnostic.
    pub fn stderr_tail(&self) -> Option<&str> {
        self.stderr
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
    }
}

/// Injectable subprocess boundary.
pub trait ProcessRunner: Send + Sync {
    fn run(
        &self,
        request: ProcessRequest,
    ) -> impl std::future::Future<Output = Result<ProcessOutput, EngineError>> + Send;
}

/// The real runner: spawns a process, streams its lines, enforces a timeout.
#[derive(Debug, Clone, Copy, Default)]
pub struct StdProcessRunner;

impl StdProcessRunner {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessRunner for StdProcessRunner {
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutput, EngineError> {
        let mut command = tokio::process::Command::new(&request.program);
        command
            .args(&request.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: a media helper must never flash a console.
            command.creation_flags(0x0800_0000);
        }

        let mut child = command.spawn().map_err(|error| {
            EngineError::new(
                ErrorCode::Internal,
                format!("Could not start {}", request.program.display()),
            )
            .with_source(error)
        })?;

        let stdout = child.stdout.take().ok_or_else(|| {
            EngineError::new(ErrorCode::Internal, "Could not capture process output")
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            EngineError::new(ErrorCode::Internal, "Could not capture process output")
        })?;

        let cap = if request.output_cap == 0 {
            DEFAULT_OUTPUT_CAP_BYTES
        } else {
            request.output_cap
        };
        let stdout_sink = request.on_line.clone();
        let stderr_sink = request.on_line;
        let stdout_task = tokio::spawn(read_capped_lines(stdout, stdout_sink, cap));
        let stderr_task = tokio::spawn(read_tail_lines(stderr, stderr_sink));

        let status = match request.timeout {
            Some(timeout) => match tokio::time::timeout(timeout, child.wait()).await {
                Ok(status) => status.map_err(EngineError::from)?,
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    return Err(EngineError::new(
                        ErrorCode::Timeout,
                        "The media helper took too long to respond",
                    )
                    .retryable(true));
                }
            },
            None => child.wait().await.map_err(EngineError::from)?,
        };

        let stdout = stdout_task.await.map_err(join_error)??;
        let stderr = stderr_task.await.map_err(join_error)??;
        Ok(ProcessOutput {
            code: status.code(),
            stdout,
            stderr,
        })
    }
}

fn join_error(error: tokio::task::JoinError) -> EngineError {
    EngineError::new(
        ErrorCode::Internal,
        format!("The media helper task failed: {error}"),
    )
    .with_source(error)
}

async fn read_capped_lines<R: AsyncRead + Unpin>(
    reader: R,
    sink: Option<LineSink>,
    cap: usize,
) -> Result<String, EngineError> {
    let mut lines = BufReader::new(reader).lines();
    let mut output = String::new();
    let mut overflowed = false;
    while let Some(line) = lines.next_line().await.map_err(EngineError::from)? {
        if let Some(sink) = &sink {
            sink(&line);
        }
        if overflowed {
            continue;
        }
        if output.len() + line.len() + 1 > cap {
            // Keep draining so the child never blocks on a full pipe, but stop
            // growing memory. The caller gets a clear error after exit.
            overflowed = true;
            output.clear();
            continue;
        }
        output.push_str(&line);
        output.push('\n');
    }
    if overflowed {
        return Err(EngineError::new(
            ErrorCode::Internal,
            "The media helper response was too large to parse",
        ));
    }
    Ok(output)
}

async fn read_tail_lines<R: AsyncRead + Unpin>(
    reader: R,
    sink: Option<LineSink>,
) -> Result<String, EngineError> {
    let mut lines = BufReader::new(reader).lines();
    let mut tail = String::new();
    while let Some(line) = lines.next_line().await.map_err(EngineError::from)? {
        if let Some(sink) = &sink {
            sink(&line);
        }
        tail.push_str(&line);
        tail.push('\n');
        if tail.len() > STDERR_TAIL_BYTES {
            let excess = tail.len() - STDERR_TAIL_BYTES;
            let cut = tail
                .char_indices()
                .find(|(index, _)| *index >= excess)
                .map(|(index, _)| index)
                .unwrap_or(excess);
            tail.drain(..cut);
        }
    }
    Ok(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_debug_never_prints_argv() {
        let request = ProcessRequest::new("yt-dlp").args([
            "--add-header",
            "Cookie: SID=secret",
            "https://example.test/",
        ]);
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("SID=secret"));
        assert!(!rendered.contains("example.test"));
    }

    #[test]
    fn output_success_and_tail() {
        let output = ProcessOutput {
            code: Some(0),
            stdout: String::new(),
            stderr: "first\nlast line\n".into(),
        };
        assert!(output.success());
        assert_eq!(output.stderr_tail(), Some("last line"));
    }
}
