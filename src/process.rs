//! Runs other programs, such as `mkfs.ext4` and `e2fsck`, without ever killing them.

use std::ffi::OsStr;
use std::io;
use std::process::{Output, Stdio};
use std::time::Duration;

use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// How long to wait for a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// Until it ends. For programs that change a file system: nobody may carry on beside them.
    None,
    Within(Duration),
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("cannot start {program}: {source}")]
    Start { program: String, source: io::Error },
    #[error("cannot read the result of {program}: {source}")]
    Wait { program: String, source: io::Error },
    /// The program is still running and keeps running.
    #[error("process {process_id} has not finished in time and is still running")]
    TimedOut { process_id: u32 },
}

/// Runs a program to its end and returns its output, whatever its exit status is.
///
/// Neither the time limit nor dropping the returned future stops the program. It then carries on in the
/// background, its output is still read, and it is reaped when it ends.
pub async fn run(
    program: &str,
    arguments: &[&OsStr],
    limit: Limit,
) -> Result<Output, ProcessError> {
    run_with_input(program, arguments, Vec::new(), limit).await
}

/// Like `run`, and gives the program `input` to read on its standard input.
pub async fn run_with_input(
    program: &str,
    arguments: &[&OsStr],
    input: Vec<u8>,
    limit: Limit,
) -> Result<Output, ProcessError> {
    let start_error = |source| ProcessError::Start {
        program: program.to_string(),
        source,
    };
    let wait_error = |source| ProcessError::Wait {
        program: program.to_string(),
        source,
    };

    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(start_error)?;
    // Only a program that has already been waited for has no ID.
    let process_id = child
        .id()
        .ok_or_else(|| wait_error(io::Error::other("no process ID")))?;
    let standard_input = child.stdin.take();
    // A task of its own, because the program must be looked after even when nobody waits for it any more.
    let mut completion = tokio::spawn(async move {
        let write_input = async {
            match standard_input {
                Some(mut standard_input) => standard_input.write_all(&input).await,
                None => Ok(()),
            }
        };
        // Side by side, because a program may write output before it has read all of its input.
        let (written, output) = tokio::join!(write_input, child.wait_with_output());
        match written {
            // The program did not want the rest. Its output and exit status say whether that is a problem.
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error),
            Ok(()) | Err(_) => output,
        }
    });

    let finished = match limit {
        Limit::None => completion.await,
        Limit::Within(duration) => match tokio::time::timeout(duration, &mut completion).await {
            Ok(finished) => finished,
            Err(_elapsed) => return Err(ProcessError::TimedOut { process_id }),
        },
    };
    finished
        .map_err(io::Error::from)
        .flatten()
        .map_err(wait_error)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !condition() {
            assert!(Instant::now() < deadline, "waited too long until {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn run_returns_output() {
        let script = OsStr::new("printf %s \"$1\"; printf problem >&2; exit 3");
        let arguments = [
            OsStr::new("-c"),
            script,
            OsStr::new("sh"),
            OsStr::new("two words"),
        ];
        for limit in [Limit::None, Limit::Within(Duration::from_secs(20))] {
            let output = run("sh", &arguments, limit).await.unwrap();
            assert_eq!(output.stdout, b"two words");
            assert_eq!(output.stderr, b"problem");
            assert_eq!(output.status.code(), Some(3));
        }
    }

    /// `cat` answers while it still reads, so both pipes are full at times.
    #[tokio::test]
    async fn run_with_input_hands_over_everything() {
        let input = b"0123456789abcdef".repeat(100_000);
        let limit = Limit::Within(Duration::from_secs(20));
        let output = run_with_input("cat", &[], input.clone(), limit)
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout == input);
    }

    #[tokio::test]
    async fn a_program_that_ignores_its_input_still_gives_its_output() {
        let script = OsStr::new("exec <&-; printf problem >&2; exit 3");
        let arguments = [OsStr::new("-c"), script];
        let input = vec![0; 1_000_000];
        let output = run_with_input("sh", &arguments, input, Limit::None)
            .await
            .unwrap();
        assert_eq!(output.stderr, b"problem");
        assert_eq!(output.status.code(), Some(3));
    }

    #[tokio::test]
    async fn run_names_a_program_that_cannot_start() {
        let error = run("/nonexistent/program", &[], Limit::None)
            .await
            .unwrap_err();
        assert!(matches!(error, ProcessError::Start { .. }));
        assert!(error.to_string().contains("/nonexistent/program"));
    }

    /// Arguments for `sh`: wait until the file `released` exists, then work, then create `finished`.
    /// The work is to write more than a pipe holds, so the child only gets to its last step if somebody
    /// still reads its output.
    fn waiting_child<'a>(released: &'a Path, finished: &'a Path) -> [&'a OsStr; 5] {
        let script = OsStr::new(
            "while [ ! -e \"$1\" ]; do sleep 0.01; done; head -c 1000000 /dev/zero && touch \"$2\"",
        );
        [
            OsStr::new("-c"),
            script,
            OsStr::new("sh"),
            released.as_os_str(),
            finished.as_os_str(),
        ]
    }

    #[tokio::test]
    async fn run_times_out_without_killing_the_child() {
        let directory = tempfile::tempdir().unwrap();
        let released = directory.path().join("released");
        let finished = directory.path().join("finished");
        let arguments = waiting_child(&released, &finished);

        let error = run("sh", &arguments, Limit::Within(Duration::from_millis(50)))
            .await
            .unwrap_err();

        let ProcessError::TimedOut { process_id } = error else {
            panic!("expected a timeout, got {error}");
        };
        let process_directory = Path::new("/proc").join(process_id.to_string());
        assert!(process_directory.exists());
        std::fs::write(&released, "").unwrap();
        wait_until("the child has finished its work", || finished.exists()).await;
        wait_until("the child is reaped", || !process_directory.exists()).await;
    }

    #[tokio::test]
    async fn dropping_run_leaves_the_child_running_and_read() {
        let directory = tempfile::tempdir().unwrap();
        let released = directory.path().join("released");
        let finished = directory.path().join("finished");
        let arguments = waiting_child(&released, &finished);

        // The first poll starts the child. The time limit around the call then drops the future.
        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            run("sh", &arguments, Limit::None),
        )
        .await;
        assert!(dropped.is_err(), "the child ended before its release");

        std::fs::write(&released, "").unwrap();
        wait_until("the child has finished its work", || finished.exists()).await;
    }
}
