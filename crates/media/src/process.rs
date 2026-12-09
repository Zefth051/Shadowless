use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::MediaError;

#[cfg(windows)]
#[path = "process_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::{RunningChild, ToolOutput};

#[cfg(not(windows))]
type ToolOutput = std::process::ChildStdout;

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
    command: Command,
    cancel: &CancellationToken,
    timeout: Duration,
    read_stdout: impl FnOnce(ToolOutput) -> io::Result<T> + Send + 'static,
    mut report_progress: impl FnMut(),
) -> Result<T, MediaError> {
    cancel.check()?;
    let tool = PathBuf::from(command.get_program());
    #[cfg(windows)]
    // Command would implicitly run batch files through cmd.exe.
    if tool
        .extension()
        .is_some_and(|ext| !ext.eq_ignore_ascii_case("exe"))
    {
        return Err(MediaError::InvalidTool(tool));
    }
    let (mut child, stdout, stderr) =
        RunningChild::spawn(command).map_err(|source| MediaError::StartTool {
            tool: tool.clone(),
            source,
        })?;
    // Drain both pipes concurrently so a full pipe cannot stall the child or cancellation.
    let output = thread::Builder::new().spawn(move || read_stdout(stdout))?;
    let diagnostics = thread::Builder::new().spawn(move || read_stderr(stderr))?;
    let started = Instant::now();
    let status = loop {
        report_progress();
        match cancel
            .check()
            .and_then(|()| child.try_wait().map_err(MediaError::from))
        {
            Ok(Some(status)) => break Ok(status),
            Err(error) => break Err(error),
            Ok(None) if started.elapsed() >= timeout => {
                break Err(MediaError::TimedOut(tool.clone()))
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
        }
    };
    // Kill and reap before the caller drops staged files. On error, avoid
    // waiting for pipe readers if a descendant on Unix still holds a writer.
    drop(child);
    let status = status?;
    let output = output.join();
    let diagnostics = diagnostics.join();
    let output = output.map_err(|_| io::Error::other("Media stdout reader panicked"))?;
    let stderr = diagnostics.map_err(|_| io::Error::other("Media stderr reader panicked"))??;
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

#[cfg(not(windows))]
struct RunningChild(std::process::Child);

#[cfg(not(windows))]
impl RunningChild {
    fn spawn(mut command: Command) -> io::Result<(Self, ToolOutput, std::process::ChildStderr)> {
        use std::process::Stdio;

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id() as libc::pid_t;
            // SAFETY: the post-fork hook uses only syscalls and constructs errors without
            // allocation. The worker that spawns the child lives until the child is reaped.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // The parent may have died between fork and prctl.
                    if libc::getppid() != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
        let mut child = command
            .env_remove("FFREPORT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        Ok((Self(child), stdout, stderr))
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}

#[cfg(not(windows))]
impl Drop for RunningChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub(crate) fn read_probe(stdout: ToolOutput) -> io::Result<Vec<u8>> {
    read_probe_bounded(stdout, 2 * 1024 * 1024)
}

pub(crate) fn read_probe_bounded(stdout: ToolOutput, limit: u64) -> io::Result<Vec<u8>> {
    let mut metadata = Vec::new();
    if stdout.take(limit + 1).read_to_end(&mut metadata)? as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FFprobe metadata exceeded its size limit",
        ));
    }
    Ok(metadata)
}

pub(crate) fn read_progress(stdout: ToolOutput, position: &AtomicI64) -> io::Result<()> {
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
