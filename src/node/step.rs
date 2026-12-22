//! Names for the moments at which a crash of the plugin has to be harmless.

/// The steps of staging and publishing a volume that change something, in their order.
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
}

#[cfg(feature = "test-support")]
impl Step {
    const ALL: [Self; 11] = [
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
        }
    }
}

/// Called right before a step. Does nothing, except in the VM tests: there, the environment variable
/// `UGREEN_CSI_TEST_STOP_AT` can name a step, and then the program ends here.
#[cfg(not(feature = "test-support"))]
pub fn before(_step: Step) {}

#[cfg(feature = "test-support")]
pub fn before(step: Step) {
    if *STOP_AT == Some(step) {
        eprintln!("stopped before the step {} as asked", step.name());
        std::process::exit(EXIT_CODE_STOPPED);
    }
}

#[cfg(feature = "test-support")]
const EXIT_CODE_STOPPED: i32 = 42;

#[cfg(feature = "test-support")]
static STOP_AT: std::sync::LazyLock<Option<Step>> = std::sync::LazyLock::new(|| {
    const VARIABLE: &str = "UGREEN_CSI_TEST_STOP_AT";
    let name = std::env::var(VARIABLE).ok()?;
    let step = Step::ALL.into_iter().find(|step| step.name() == name);
    if step.is_none() {
        let names = Step::ALL.map(Step::name);
        eprintln!("{VARIABLE} is {name:?}, but the steps are {names:?}");
        std::process::exit(2);
    }
    step
});
