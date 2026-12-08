use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::MediaError;

/// Clone a token to cancel a blocking media operation from another thread.
/// A cancelled token stays cancelled.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub(crate) fn check(&self) -> Result<(), MediaError> {
        if self.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        Ok(())
    }
}

pub(crate) fn run<T: Send + 'static>(
    mut command: Command,
    cancel: &CancellationToken,
    timeout: Duration,
    read_stdout: impl FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
    mut report_progress: impl FnMut(),
) -> Result<T, MediaError> {
    cancel.check()?;
    let tool = PathBuf::from(command.get_program());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Command would implicitly run batch files through cmd.exe.
        if tool
            .extension()
            .is_some_and(|ext| !ext.eq_ignore_ascii_case("exe"))
        {
            return Err(MediaError::InvalidTool(tool));
        }
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = RunningChild(
        command
            .env_remove("FFREPORT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| MediaError::StartTool {
                tool: tool.clone(),
                source,
            })?,
    );
    let stdout = child.0.stdout.take().expect("piped stdout");
    let stderr = child.0.stderr.take().expect("piped stderr");
    // Drain both pipes concurrently so a full pipe cannot stall the child or cancellation.
    let output = thread::Builder::new().spawn(move || read_stdout(stdout))?;
    let diagnostics = thread::Builder::new().spawn(move || read_stderr(stderr))?;
    let started = Instant::now();
    let status = loop {
        report_progress();
        cancel.check()?;
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        if started.elapsed() >= timeout {
            return Err(MediaError::TimedOut(tool));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let output = output
        .join()
        .map_err(|_| io::Error::other("Media stdout reader panicked"))?;
    let stderr = diagnostics
        .join()
        .map_err(|_| io::Error::other("Media stderr reader panicked"))??;
    report_progress();
    cancel.check()?;
    if !status.success() {
        return Err(MediaError::ToolFailed {
            tool,
            status,
            stderr,
        });
    }
    Ok(output?)
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub(crate) fn read_probe(stdout: ChildStdout) -> io::Result<Vec<u8>> {
    read_probe_bounded(stdout, 2 * 1024 * 1024)
}

pub(crate) fn read_probe_bounded(stdout: ChildStdout, limit: u64) -> io::Result<Vec<u8>> {
    let mut metadata = Vec::new();
    if stdout.take(limit + 1).read_to_end(&mut metadata)? as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FFprobe metadata exceeded its size limit",
        ));
    }
    Ok(metadata)
}

pub(crate) fn read_progress(stdout: ChildStdout, position: &AtomicI64) -> io::Result<()> {
    for line in BufReader::new(stdout).lines() {
        if let Some(microseconds) = line?
            .strip_prefix("out_time_us=")
            .and_then(|time| time.parse::<i64>().ok())
        {
            position.fetch_max(microseconds, Ordering::Relaxed);
        }
    }
    Ok(())
}

fn read_stderr(mut stderr: impl Read) -> io::Result<String> {
    const LIMIT: usize = 16 * 1024;
    let mut diagnostic = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let count = stderr.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        diagnostic.extend_from_slice(&buffer[..count.min(LIMIT - diagnostic.len())]);
    }
    Ok(String::from_utf8_lossy(&diagnostic).trim().to_owned())
}
