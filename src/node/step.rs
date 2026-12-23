//! Names for the moments at which a crash of the plugin has to be harmless.

/// The steps that change something: first those of staging and publishing a volume, then those of taking it away, each in
/// their order.
///
/// If the plugin ends right before any of them, the next call has to find a state that it can go on from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    DeleteOldConnection,
    Connect,
    FindDisk,
    Tune,
    Check,
    /// Writes down which generation is about to be mounted.
    Record,
    Mount,
    Grow,
    ApplyGroup,
    /// Shows the volume in the pod's directory.
    ShowInPod,
    /// Everything is done, but Kubernetes does not know it yet.
    Answer,
    /// Takes the volume out of the pod's directory.
    Unpublish,
    WriteBack,
    Unmount,
    /// Looks whether something still uses the disk.
    AskForUse,
    DeleteConnection,
    /// Removes the record of the volume.
    Forget,
}

#[cfg(feature = "test-support")]
impl Step {
    const ALL: [Self; 17] = [
        Self::DeleteOldConnection,
        Self::Connect,
        Self::FindDisk,
        Self::Tune,
        Self::Check,
        Self::Record,
        Self::Mount,
        Self::Grow,
        Self::ApplyGroup,
        Self::ShowInPod,
        Self::Answer,
        Self::Unpublish,
        Self::WriteBack,
        Self::Unmount,
        Self::AskForUse,
        Self::DeleteConnection,
        Self::Forget,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::DeleteOldConnection => "delete-old-connection",
            Self::Connect => "connect",
            Self::FindDisk => "find-disk",
            Self::Tune => "tune",
            Self::Check => "check",
            Self::Record => "record",
            Self::Mount => "mount",
            Self::Grow => "grow",
            Self::ApplyGroup => "apply-group",
            Self::ShowInPod => "show-in-pod",
            Self::Answer => "answer",
            Self::Unpublish => "unpublish",
            Self::WriteBack => "write-back",
            Self::Unmount => "unmount",
            Self::AskForUse => "ask-for-use",
            Self::DeleteConnection => "delete-connection",
            Self::Forget => "forget",
        }
    }
}

/// Called right before a step. Does nothing, except in the VM tests: there, an environment variable can name a step.
/// With `UGREEN_CSI_TEST_STOP_AT`, the program ends here. With `UGREEN_CSI_TEST_WAIT_AT`, the call waits here until the
/// file `/run/go-on` exists.
#[cfg(not(feature = "test-support"))]
pub fn before(_step: Step) {}

#[cfg(feature = "test-support")]
pub fn before(step: Step) {
    if *STOP_AT == Some(step) {
        eprintln!("stopped before the step {} as asked", step.name());
        std::process::exit(EXIT_CODE_STOPPED);
    }
    if *WAIT_AT == Some(step) {
        eprintln!("waiting before the step {} as asked", step.name());
        // The other calls go on meanwhile, also on a machine with a single processor.
        tokio::task::block_in_place(|| {
            while !std::path::Path::new("/run/go-on").exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
    }
}

#[cfg(feature = "test-support")]
const EXIT_CODE_STOPPED: i32 = 42;

#[cfg(feature = "test-support")]
static STOP_AT: std::sync::LazyLock<Option<Step>> =
    std::sync::LazyLock::new(|| step_in("UGREEN_CSI_TEST_STOP_AT"));

#[cfg(feature = "test-support")]
static WAIT_AT: std::sync::LazyLock<Option<Step>> =
    std::sync::LazyLock::new(|| step_in("UGREEN_CSI_TEST_WAIT_AT"));

#[cfg(feature = "test-support")]
fn step_in(variable: &str) -> Option<Step> {
    let name = std::env::var(variable).ok()?;
    let step = Step::ALL.into_iter().find(|step| step.name() == name);
    if step.is_none() {
        let names = Step::ALL.map(Step::name);
        eprintln!("{variable} is {name:?}, but the steps are {names:?}");
        std::process::exit(2);
    }
    step
}
