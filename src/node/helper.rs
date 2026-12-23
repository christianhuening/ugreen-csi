//! Work on a volume that can wait for the NAS, in processes of its own.
//!
//! Such a process cannot be stopped while the NAS is away. It therefore goes on when its time is up or its caller
//! has gone, and the next call for the same work waits for it instead of starting another one beside it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use thiserror::Error;
use tokio::task::JoinHandle;

use super::filesystem::{self, SyncError};
use super::{mounts, nvme, on_blocking_thread};
use crate::process::{self, Limit, ProcessError};

/// The subcommand of this program, not meant for people.
pub const SUBCOMMAND: &str = "node-helper";

const OWN_PROGRAM: &str = "/proc/self/exe";

/// The exit code of a process to which the kernel has reported a lost write. After every other error it is 1.
const EXIT_CODE_WRITE_LOST: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Task {
    Sync,
    Unmount,
    OpenExclusively,
}

impl Task {
    const ALL: [Self; 3] = [Self::Sync, Self::Unmount, Self::OpenExclusively];

    fn name(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Unmount => "unmount",
            Self::OpenExclusively => "open-exclusively",
        }
    }
}

#[derive(Debug, Error)]
pub enum HelperError {
    /// Most likely the NAS does not answer. The work goes on.
    #[error("{task} of {path} has not finished in time and is still running", path = path.display())]
    TimedOut { task: &'static str, path: PathBuf },
    /// The kernel could not write something back. It tells that only once.
    #[error("{0}")]
    WriteLost(String),
    /// Something else has gone wrong, or somebody has killed the process. Trying again can help.
    #[error("{0}")]
    Failed(String),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// What the process has printed.
type Outcome = Result<String, HelperError>;

/// The process that works on one path, until somebody has received its outcome. Callers lock it one at a time.
type Work = Arc<tokio::sync::Mutex<Option<JoinHandle<Outcome>>>>;

static ALL_WORK: LazyLock<Mutex<HashMap<(Task, PathBuf), Work>>> = LazyLock::new(Mutex::default);

fn all_work() -> MutexGuard<'static, HashMap<(Task, PathBuf), Work>> {
    ALL_WORK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn work_on(task: Task, path: &Path) -> Work {
    let mut all_work = all_work();
    // Forget what has neither a process nor a caller any more.
    all_work.retain(|_, work| Arc::get_mut(work).is_none_or(|work| work.get_mut().is_some()));
    all_work
        .entry((task, path.to_path_buf()))
        .or_default()
        .clone()
}

/// Does the work for one path in a process of its own.
///
/// If the time is up, or the caller drops the future, nothing is lost: the process goes on, and the next call for
/// the same work waits for it and gets its error.
pub(super) async fn run(task: Task, path: &Path, limit: Duration) -> Outcome {
    run_work(task, path, limit, own_process(task, path)).await
}

/// Writes back the file system at `path`, like [`run`].
///
/// If the kernel reports a lost write, `note` gets the reason as soon as the process has ended, also if nobody waits
/// for it any more.
pub(super) async fn sync(
    path: &Path,
    limit: Duration,
    note: impl FnOnce(&str) + Send + 'static,
) -> Outcome {
    let process = own_process(Task::Sync, path);
    run_work(Task::Sync, path, limit, noting_lost_writes(process, note)).await
}

async fn noting_lost_writes(
    process: impl Future<Output = Outcome>,
    note: impl FnOnce(&str) + Send + 'static,
) -> Outcome {
    let outcome = process.await;
    if let Err(HelperError::WriteLost(reason)) = &outcome {
        let reason = reason.clone();
        let noting = on_blocking_thread(move || {
            note(&reason);
            Ok(())
        });
        if let Err(error) = noting.await {
            tracing::error!("a lost write may be forgotten: {error}");
        }
    }
    outcome
}

/// Completes when no process of [`sync`] is running any more, so that no lost write is forgotten.
pub(super) async fn wait_for_syncs() {
    let syncs: Vec<Work> = all_work()
        .iter()
        .filter(|((task, _path), _work)| *task == Task::Sync)
        .map(|(_key, work)| work.clone())
        .collect();
    for work in syncs {
        wait_for(&work).await;
    }
}

async fn wait_for(work: &Work) {
    if let Err(error) = outcome_of(&mut *work.lock().await).await {
        tracing::warn!("{error}");
    }
}

/// For a path that stands for something else from now on: the next call neither waits for the earlier work nor gets
/// its error. A process that is still running goes on.
pub(super) fn forget(task: Task, path: &Path) {
    all_work().remove(&(task, path.to_path_buf()));
}

async fn run_work(
    task: Task,
    path: &Path,
    limit: Duration,
    process_to_start: impl Future<Output = Outcome> + Send + 'static,
) -> Outcome {
    let work = work_on(task, path);
    let finish_all = async {
        let mut process = work.lock().await;
        // The error of an earlier call counts. Its success does not: it says nothing about what has been written
        // since.
        outcome_of(&mut process).await?;
        *process = Some(tokio::spawn(process_to_start));
        outcome_of(&mut process).await
    };
    tokio::time::timeout(limit, finish_all)
        .await
        .unwrap_or_else(|_elapsed| {
            Err(HelperError::TimedOut {
                task: task.name(),
                path: path.to_path_buf(),
            })
        })
}

/// Waits for the process, if there is one, and removes it together with its outcome. Until then it stays where it
/// is, also when this future is dropped.
async fn outcome_of(process: &mut Option<JoinHandle<Outcome>>) -> Outcome {
    let Some(running) = process else {
        return Ok(String::new());
    };
    let finished = running.await;
    *process = None;
    finished.map_err(io::Error::from)?
}

fn own_process(task: Task, path: &Path) -> impl Future<Output = Outcome> + Send + 'static {
    let arguments = [
        OsStr::new(SUBCOMMAND),
        OsStr::new(task.name()),
        path.as_os_str(),
    ];
    run_to_the_end(OWN_PROGRAM, arguments.map(OsStr::to_os_string).to_vec())
}

async fn run_to_the_end(program: &'static str, arguments: Vec<OsString>) -> Outcome {
    let arguments: Vec<&OsStr> = arguments.iter().map(OsString::as_os_str).collect();
    let output = process::run(program, &arguments, Limit::None).await?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    let message = message.trim();
    if output.status.code() == Some(EXIT_CODE_WRITE_LOST.into()) {
        return Err(HelperError::WriteLost(message.to_string()));
    }
    let status = output.status;
    let reason = match message {
        "" => status.to_string(),
        _ => format!("{message} ({status})"),
    };
    Err(HelperError::Failed(format!(
        "the helper process has failed: {reason}"
    )))
}

/// The main function of the helper process. `arguments` are those after [`SUBCOMMAND`].
pub fn main(arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let arguments: Vec<OsString> = arguments.collect();
    let result = match arguments.as_slice() {
        [name, path] => match Task::ALL.into_iter().find(|task| task.name() == name) {
            Some(Task::Sync) => filesystem::sync_here(Path::new(path)).map(|()| ""),
            Some(Task::Unmount) => mounts::unmount_all_here(Path::new(path))
                .map(|()| "")
                .map_err(SyncError::from),
            Some(Task::OpenExclusively) => {
                nvme::open_exclusively_here(Path::new(path)).map_err(SyncError::from)
            }
            None => Err(io::Error::other(format!("unknown task {name:?}")).into()),
        },
        _ => Err(io::Error::other(format!("expected a task and a path, not {arguments:?}")).into()),
    };
    match result {
        Ok(answer) => {
            print!("{answer}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            match error {
                SyncError::WriteLost(_) => ExitCode::from(EXIT_CODE_WRITE_LOST),
                SyncError::NotDone(_) => ExitCode::FAILURE,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Runs a script that writes a line at its start and then waits for the file `released`, or for the end of the test,
    /// which deletes the directory. A lost write is noted in the file `noted`.
    async fn run_script(directory: &Path, end: &str, limit: Duration) -> Outcome {
        let script = format!(
            "echo started >> started; while [ -e started ] && [ ! -e released ]; do sleep 0.01; done; {end}"
        );
        let script = format!("cd \"$1\" && {{ {script}; }}");
        let arguments = [
            OsString::from("-c"),
            OsString::from(&script),
            OsString::from("sh"),
            directory.as_os_str().to_os_string(),
        ];
        let process = run_to_the_end("sh", arguments.to_vec());
        let noted = directory.join("noted");
        let process = noting_lost_writes(process, move |reason| fs::write(noted, reason).unwrap());
        run_work(Task::Sync, directory, limit, process).await
    }

    fn noted(directory: &Path) -> Option<String> {
        fs::read_to_string(directory.join("noted")).ok()
    }

    fn number_of_starts(directory: &Path) -> usize {
        fs::read_to_string(directory.join("started"))
            .unwrap()
            .lines()
            .count()
    }

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn work_that_hangs_is_not_started_again() {
        let directory = tempfile::tempdir().unwrap();
        for _ in 0..3 {
            let error = run_script(directory.path(), "true", SHORT)
                .await
                .unwrap_err();
            assert!(matches!(error, HelperError::TimedOut { .. }), "{error}");
            assert_eq!(number_of_starts(directory.path()), 1);
        }

        // Once the old work is done, the call does its own.
        fs::write(directory.path().join("released"), "").unwrap();
        run_script(directory.path(), "true", LONG).await.unwrap();
        assert_eq!(number_of_starts(directory.path()), 2);
        run_script(directory.path(), "true", LONG).await.unwrap();
        assert_eq!(number_of_starts(directory.path()), 3);
    }

    #[tokio::test]
    async fn error_of_unfinished_work_reaches_the_next_call() {
        let directory = tempfile::tempdir().unwrap();
        let end = "echo 'disk lost' >&2; exit 1";
        run_script(directory.path(), end, SHORT).await.unwrap_err();
        fs::write(directory.path().join("released"), "").unwrap();
        let error = run_script(directory.path(), "true", LONG)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("disk lost"), "{error}");
        assert_eq!(number_of_starts(directory.path()), 1);
        run_script(directory.path(), "true", LONG).await.unwrap();
    }

    /// A process that was killed, or that could not even open the volume, has not heard anything from the kernel.
    #[tokio::test]
    async fn only_the_kernel_can_say_that_a_write_is_lost() {
        for (end, expected) in [
            ("kill -KILL $$", "signal: 9"),
            (
                "echo 'too many open files' >&2; exit 1",
                "too many open files",
            ),
            ("exit 101", "exit status: 101"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            fs::write(directory.path().join("released"), "").unwrap();
            let error = run_script(directory.path(), end, LONG).await.unwrap_err();
            assert!(matches!(error, HelperError::Failed(_)), "{error}");
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(noted(directory.path()), None);
        }
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("released"), "").unwrap();
        let end = "echo 'disk lost' >&2; exit 3";
        let error = run_script(directory.path(), end, LONG).await.unwrap_err();
        assert!(matches!(error, HelperError::WriteLost(_)), "{error}");
        assert!(noted(directory.path()).unwrap().contains("disk lost"));
    }

    /// The plugin can end before Kubernetes asks again.
    #[tokio::test]
    async fn lost_write_is_noted_although_nobody_waits_any_more() {
        let directory = tempfile::tempdir().unwrap();
        let end = "echo 'disk lost' >&2; exit 3";
        run_script(directory.path(), end, SHORT).await.unwrap_err();
        assert_eq!(noted(directory.path()), None);
        let work = work_on(Task::Sync, directory.path());
        let mut waiting = Box::pin(wait_for(&work));
        tokio::time::timeout(SHORT, &mut waiting).await.unwrap_err();
        fs::write(directory.path().join("released"), "").unwrap();
        tokio::time::timeout(LONG, waiting).await.unwrap();
        assert!(noted(directory.path()).unwrap().contains("disk lost"));
    }

    /// As when a new disk is mounted at the path of a dead one.
    #[tokio::test]
    async fn forgotten_work_does_not_reach_the_next_call() {
        let directory = tempfile::tempdir().unwrap();
        let end = "echo 'disk lost' >&2; exit 1";
        run_script(directory.path(), end, SHORT).await.unwrap_err();
        forget(Task::Sync, directory.path());
        fs::write(directory.path().join("released"), "").unwrap();
        run_script(directory.path(), "true", LONG).await.unwrap();
        assert_eq!(number_of_starts(directory.path()), 2);
    }

    /// As when kubelet cancels a request, once or several times.
    #[tokio::test]
    async fn work_of_a_dropped_call_is_not_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let end = "echo 'disk lost' >&2; exit 1";
        for _ in 0..3 {
            let call = run_script(directory.path(), end, LONG);
            tokio::time::timeout(SHORT, call).await.unwrap_err();
        }
        fs::write(directory.path().join("released"), "").unwrap();
        let error = run_script(directory.path(), "true", LONG)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("disk lost"), "{error}");
        assert_eq!(number_of_starts(directory.path()), 1);
    }
}
