//! Names for the moments at which a crash of the plugin has to be harmless.

/// The steps that change something: first those of staging and publishing a volume, then those of taking it away, each in
/// their order.
///
/// If the plugin ends right before any of them, the next call has to find a state that it can go on from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(any(test, feature = "test-support"), derive(clap::ValueEnum))]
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
    /// Both when the volume leaves a pod and when it leaves the node.
    WriteBack,
    /// Takes the volume out of the pod's directory.
    Unpublish,
    Unmount,
    /// Looks whether something still uses the disk.
    AskForUse,
    DeleteConnection,
    /// Removes the record of the volume.
    Forget,
}

/// How the VM tests write a step.
#[cfg(any(test, feature = "test-support"))]
fn name(step: Step) -> String {
    clap::ValueEnum::to_possible_value(&step)
        .map(|value| value.get_name().to_string())
        .unwrap_or_default()
}

/// Called right before a step. Does nothing, except in the VM tests: there, an environment variable can name a step.
/// With `UGREEN_CSI_TEST_STOP_AT`, the program ends here. With `UGREEN_CSI_TEST_WAIT_AT`, the call waits here until the
/// file `/run/go-on` exists.
#[cfg(not(feature = "test-support"))]
pub fn before(_step: Step) {}

#[cfg(feature = "test-support")]
pub fn before(step: Step) {
    if *STOP_AT == Some(step) {
        eprintln!("stopped before the step {} as asked", name(step));
        std::process::exit(EXIT_CODE_STOPPED);
    }
    if *WAIT_AT == Some(step) {
        eprintln!("waiting before the step {} as asked", name(step));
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
    let wanted = std::env::var(variable).ok()?;
    let steps = <Step as clap::ValueEnum>::value_variants();
    let step = steps.iter().copied().find(|step| name(*step) == wanted);
    if step.is_none() {
        let names: Vec<String> = steps.iter().copied().map(name).collect();
        eprintln!("{variable} is {wanted:?}, but the steps are {names:?}");
        std::process::exit(2);
    }
    step
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use clap::ValueEnum;

    use super::*;

    /// Whoever adds a step also has to add it to a test that ends or holds up the plugin there.
    #[test]
    fn vm_tests_know_every_step() {
        let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("nix/tests");
        let lists = ["failures-steps.nix", "failures-interrupted.nix"]
            .map(|file| fs::read_to_string(tests.join(file)).unwrap())
            .concat();
        for step in Step::value_variants() {
            let quoted = format!("\"{}\"", name(*step));
            assert!(lists.contains(&quoted), "no VM test has the step {quoted}");
        }
    }
}
