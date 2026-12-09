//! Waiting for child processes without letting a hung one stall the caller.
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

/// Return the exit status, or None if the child had to be killed.
pub fn wait_or_kill(c: &mut Child, t: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + t;
    // Short first sleeps, so a child that is already exiting costs about a millisecond.
    let mut pause = Duration::from_millis(1);
    loop {
        if let Ok(Some(status)) = c.try_wait() {
            return Some(status);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
    let _ = c.kill();
    let _ = c.wait();
    None
}

/// `Command::output` with a deadline: a child still running after `timeout` is killed and
/// reported as `ErrorKind::TimedOut`. stdin is /dev/null.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Both pipes are drained on threads, so a child that fills one cannot block on it.
    let (tx, rx) = channel();
    let pipes: [(bool, Box<dyn Read + Send>); 2] = [
        (true, Box::new(child.stdout.take().expect("piped stdout"))),
        (false, Box::new(child.stderr.take().expect("piped stderr"))),
    ];
    for (is_stdout, mut pipe) in pipes {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = tx.send((is_stdout, pipe.read_to_end(&mut buf).map(|_| buf)));
        });
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut read_error = None;
    // The pipes reach EOF when the child exits, so this wakes at that moment, not on a poll.
    for _ in 0..2 {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((true, Ok(buf))) => stdout = buf,
            Ok((false, Ok(buf))) => stderr = buf,
            Ok((_, Err(e))) => read_error = Some(e),
            Err(_) => break,
        }
    }
    let status = wait_or_kill(
        &mut child,
        deadline.saturating_duration_since(Instant::now()),
    );
    if let Some(e) = read_error {
        return Err(e);
    }
    match status {
        Some(status) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        None => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no exit within {timeout:?}; killed"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout: Duration) -> io::Result<Output> {
        output_with_timeout(Command::new("sh").args(["-c", script]), timeout)
    }

    #[test]
    fn returns_status_and_both_streams_even_when_they_exceed_the_pipe_buffer() {
        let out = sh(
            "head -c 1000000 /dev/zero; echo oops >&2; exit 3",
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout.len(), 1_000_000);
        assert_eq!(out.stderr, b"oops\n");
    }

    #[test]
    fn hung_child_is_killed_at_the_deadline() {
        let started = Instant::now();
        let err = sh("echo partial; exec sleep 30", Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn missing_program_is_an_error() {
        let mut cmd = Command::new("/nonexistent/callrec-test-program");
        assert!(output_with_timeout(&mut cmd, Duration::from_secs(1)).is_err());
    }
}
