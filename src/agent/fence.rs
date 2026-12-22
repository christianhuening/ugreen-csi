//! Runs each fence in a worker process of its own.
//!
//! While a disk of the NAS hangs, the fence hangs inside the kernel. It then cannot be interrupted, and not
//! even killed. In a thread of the agent it would keep the agent from ever ending. So the agent starts itself
//! once more, as `agent fence-worker`, and only watches that process, without blocking a thread.
//!
//! **One worker per volume:** while a worker runs, every further call for the same export waits for that
//! worker. The result of a worker is kept until a call has fetched it, so that a call that comes after the
//! end of a long fence does not start another one. The state machine allows only one export per volume, so one
//! worker per export is one worker per volume.
//!
//! **After a restart of the agent** the new agent knows nothing about a worker of the old one, and that worker
//! may still hang. The new agent simply starts another worker for the same export. That is harmless: every
//! step of the fence accepts that the other worker was faster. And it is safe, although the second worker may
//! find the namespace gone. The kernel locks the directory around it until the first removal has returned, and
//! only then answers the second one. "Does not exist" therefore means that the fence is complete, and never
//! that it is still running. If the worker was killed together with the agent, the new one finishes its work.
//! What the old worker would have reported is lost, but not that it could not write the file back: for that it
//! leaves a note beside the file, see [`super::files`].
//!
//! While a worker hangs, its container cannot end either, because Docker waits for all of its processes. An
//! update of the agent then has to wait for the disk, or for a restart of the NAS.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

use super::target::{FenceError, FenceOutcome, Fencer};
use crate::names::ExportName;
use crate::process::{self, Limit};

/// The exit code of a worker that has cut the node off but could not write the file back. After every other
/// error it is 1, and 2 stands for wrong arguments.
pub const EXIT_CODE_NOT_WRITTEN_BACK: u8 = 3;

/// Starts `<program> agent fence-worker --name <subsystem name> --file <backing file>`.
pub struct WorkerFencer {
    program: String,
    workers: Mutex<HashMap<ExportName, Worker>>,
}

/// Shows the result of a worker process as soon as there is one.
type Worker = watch::Receiver<Option<Result<(), FenceError>>>;

impl WorkerFencer {
    /// `program` is this driver's own program. The agent passes `/proc/self/exe`: that is the program that is
    /// running, even if its file has been replaced in the meantime.
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            workers: Mutex::default(),
        }
    }

    fn workers(&self) -> MutexGuard<'_, HashMap<ExportName, Worker>> {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The worker for this export, which is started if there is none.
    fn worker(&self, name: &ExportName, backing_file: &Path) -> Worker {
        self.workers()
            .entry(*name)
            .or_insert_with(|| {
                let (result_sender, worker) = watch::channel(None);
                let work = run_worker(self.program.clone(), *name, backing_file.to_path_buf());
                // A task of its own, because the worker outlives the call that has started it.
                tokio::spawn(async move { result_sender.send_replace(Some(work.await)) });
                worker
            })
            .clone()
    }

    /// Forgets a worker whose result has been fetched, but not one that was started since.
    fn forget(&self, name: &ExportName, finished_worker: &Worker) {
        let mut workers = self.workers();
        if workers
            .get(name)
            .is_some_and(|worker| worker.same_channel(finished_worker))
        {
            workers.remove(name);
        }
    }
}

impl Fencer for WorkerFencer {
    async fn fence(
        &self,
        name: &ExportName,
        backing_file: &Path,
        wait: Duration,
    ) -> Result<FenceOutcome, FenceError> {
        let mut worker = self.worker(name, backing_file);
        let finished = tokio::time::timeout(wait, async {
            let result = worker.wait_for(Option::is_some).await;
            result.map(|result| result.clone())
        });
        let result = match finished.await {
            Err(_) | Ok(Ok(None)) => return Ok(FenceOutcome::StillRunning),
            Ok(Ok(Some(result))) => result,
            Ok(Err(closed)) => Err(FenceError::NotRun(closed.to_string())),
        };
        self.forget(name, &worker);
        result.map(|()| FenceOutcome::Fenced)
    }
}

async fn run_worker(
    program: String,
    name: ExportName,
    backing_file: PathBuf,
) -> Result<(), FenceError> {
    let name = name.to_string();
    let arguments = [
        OsStr::new("agent"),
        OsStr::new("fence-worker"),
        OsStr::new("--name"),
        OsStr::new(&name),
        OsStr::new("--file"),
        backing_file.as_os_str(),
    ];
    let output = process::run(&program, &arguments, Limit::None)
        .await
        .map_err(|error| FenceError::NotRun(error.to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    let message = message.trim();
    if output.status.code() == Some(EXIT_CODE_NOT_WRITTEN_BACK.into()) {
        return Err(FenceError::NotWrittenBack(message.to_string()));
    }
    Err(FenceError::Failed(format!("{message} ({})", output.status)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use uuid::Uuid;

    use super::*;
    use crate::names::{Generation, InstanceId, VolumeId};

    const SHORT: Duration = Duration::from_millis(100);
    const LONG: Duration = Duration::from_secs(20);

    /// Notes that it was started, and with what. Hangs as long as there is a file "hang-<subsystem name>"
    /// beside it, and fails if there is a file "fail", with the exit code in it.
    const WORKER_SCRIPT: &str = r#"#!/bin/sh
directory=$(dirname "$0")
printf '%s\n' "$*" >> "$directory/starts"
while [ -e "$directory/hang-$4" ]; do sleep 0.01; done
if [ -e "$directory/fail" ]; then echo "the disk is on fire" >&2; exit "$(cat "$directory/fail")"; fi
touch "$directory/finished"
"#;

    struct TestWorkers {
        directory: tempfile::TempDir,
        fencer: WorkerFencer,
    }

    impl TestWorkers {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let program = directory.path().join("program");
            // Written by another process. If this one had the file open for writing while another test starts
            // a process, that process would inherit it, and the kernel refuses to run a file that is open.
            let mut installer = Command::new("install")
                .args(["-m", "755", "/dev/stdin"])
                .arg(&program)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = installer.stdin.take().unwrap();
            input.write_all(WORKER_SCRIPT.as_bytes()).unwrap();
            drop(input);
            assert!(installer.wait().unwrap().success());
            let fencer = WorkerFencer::new(program.to_str().unwrap());
            Self { directory, fencer }
        }

        fn create(&self, file: &str, content: &str) {
            fs::write(self.directory.path().join(file), content).unwrap();
        }

        fn remove(&self, file: &str) {
            fs::remove_file(self.directory.path().join(file)).unwrap();
        }

        fn hang(&self, name: &ExportName) {
            self.create(&format!("hang-{name}"), "");
        }

        fn resume(&self, name: &ExportName) {
            self.remove(&format!("hang-{name}"));
        }

        fn fail(&self, exit_code: u8) {
            self.create("fail", &exit_code.to_string());
        }

        fn starts(&self) -> Vec<String> {
            let starts = fs::read_to_string(self.directory.path().join("starts"));
            starts
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        async fn wait_until(&self, what: &str, condition: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + LONG;
            while !condition(self) {
                assert!(Instant::now() < deadline, "waited too long until {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        async fn fence(
            &self,
            name: &ExportName,
            wait: Duration,
        ) -> Result<FenceOutcome, FenceError> {
            let backing_file = Path::new("/volume1/two words/data.img");
            self.fencer.fence(name, backing_file, wait).await
        }
    }

    fn export_of_volume(number: u128) -> ExportName {
        ExportName {
            instance: InstanceId(Uuid::from_u128(1)),
            volume: VolumeId(Uuid::from_u128(number)),
            generation: Generation::FIRST,
            nonce: 7,
        }
    }

    #[tokio::test]
    async fn worker_gets_the_name_and_the_file() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        assert_eq!(workers.fence(&name, LONG).await, Ok(FenceOutcome::Fenced));
        assert_eq!(
            workers.starts(),
            [format!(
                "agent fence-worker --name {name} --file /volume1/two words/data.img"
            )]
        );
    }

    #[tokio::test]
    async fn retries_wait_for_the_same_worker() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        workers.hang(&name);
        for _ in 0..3 {
            assert_eq!(
                workers.fence(&name, SHORT).await,
                Ok(FenceOutcome::StillRunning)
            );
        }
        let (first, second, ()) = tokio::join!(
            workers.fence(&name, LONG),
            workers.fence(&name, LONG),
            async { workers.resume(&name) }
        );
        assert_eq!(first, Ok(FenceOutcome::Fenced));
        assert_eq!(second, Ok(FenceOutcome::Fenced));
        assert_eq!(workers.starts().len(), 1);
    }

    #[tokio::test]
    async fn result_waits_for_the_next_call() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        workers.hang(&name);
        assert_eq!(
            workers.fence(&name, SHORT).await,
            Ok(FenceOutcome::StillRunning)
        );
        workers.resume(&name);
        let finished = workers.directory.path().join("finished");
        workers
            .wait_until("the worker has finished", |_| finished.exists())
            .await;
        assert_eq!(workers.fence(&name, LONG).await, Ok(FenceOutcome::Fenced));
        assert_eq!(workers.starts().len(), 1);
    }

    #[tokio::test]
    async fn cancelled_call_leaves_the_worker_to_the_next_one() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        workers.hang(&name);
        tokio::time::timeout(SHORT, workers.fence(&name, LONG))
            .await
            .unwrap_err();
        workers.resume(&name);
        assert_eq!(workers.fence(&name, LONG).await, Ok(FenceOutcome::Fenced));
        assert_eq!(workers.starts().len(), 1);
    }

    #[tokio::test]
    async fn failure_is_reported_once_and_the_next_call_tries_again() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        workers.fail(1);
        let error = workers.fence(&name, LONG).await.unwrap_err();
        assert!(matches!(error, FenceError::Failed(_)), "{error}");
        assert!(
            error.to_string().contains("the disk is on fire"),
            "unexpected message: {error}"
        );
        workers.remove("fail");
        assert_eq!(workers.fence(&name, LONG).await, Ok(FenceOutcome::Fenced));
        assert_eq!(workers.starts().len(), 2);
    }

    #[tokio::test]
    async fn failed_write_back_is_an_error_of_its_own() {
        let workers = TestWorkers::new();
        workers.fail(EXIT_CODE_NOT_WRITTEN_BACK);
        assert_eq!(
            workers.fence(&export_of_volume(1), LONG).await,
            Err(FenceError::NotWrittenBack(
                "the disk is on fire".to_string()
            ))
        );
    }

    /// Two calls wait for one worker, and the first of them tries again before the second has seen the error.
    #[tokio::test]
    async fn late_reader_of_an_old_error_does_not_forget_the_new_worker() {
        let workers = TestWorkers::new();
        let name = export_of_volume(1);
        workers.hang(&name);
        workers.fail(1);
        let mut first_call = Box::pin(workers.fence(&name, LONG));
        let mut second_call = Box::pin(workers.fence(&name, LONG));
        for call in [&mut first_call, &mut second_call] {
            tokio::time::timeout(SHORT, call).await.unwrap_err();
        }
        workers.resume(&name);
        let error = first_call.await.unwrap_err();
        assert!(matches!(error, FenceError::Failed(_)), "{error}");

        workers.remove("fail");
        workers.hang(&name);
        assert_eq!(
            workers.fence(&name, SHORT).await,
            Ok(FenceOutcome::StillRunning)
        );
        workers
            .wait_until("the second worker runs", |workers| {
                workers.starts().len() == 2
            })
            .await;
        assert_eq!(second_call.await, Err(error));

        workers.resume(&name);
        assert_eq!(workers.fence(&name, LONG).await, Ok(FenceOutcome::Fenced));
        assert_eq!(workers.starts().len(), 2);
    }

    #[tokio::test]
    async fn hanging_volume_does_not_hold_up_another() {
        let workers = TestWorkers::new();
        let hanging_volume = export_of_volume(1);
        workers.hang(&hanging_volume);
        assert_eq!(
            workers.fence(&hanging_volume, SHORT).await,
            Ok(FenceOutcome::StillRunning)
        );
        assert_eq!(
            workers.fence(&export_of_volume(2), LONG).await,
            Ok(FenceOutcome::Fenced)
        );
        assert_eq!(
            workers.fence(&hanging_volume, SHORT).await,
            Ok(FenceOutcome::StillRunning)
        );
        workers.resume(&hanging_volume);
        assert_eq!(
            workers.fence(&hanging_volume, LONG).await,
            Ok(FenceOutcome::Fenced)
        );
    }

    #[tokio::test]
    async fn missing_program_is_an_error() {
        let fencer = WorkerFencer::new("/nonexistent/program");
        let error = fencer
            .fence(&export_of_volume(1), Path::new("/data.img"), LONG)
            .await
            .unwrap_err();
        assert!(matches!(error, FenceError::NotRun(_)), "{error}");
    }
}
