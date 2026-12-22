//! The places where a test can stop the agent.

use std::fmt;
use std::sync::Arc;

/// The moment before or after a step, with the step's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Moment {
    Before(&'static str),
    After(&'static str),
}

/// Is called before and after each step that changes a volume's files, its record or the kernel's target. It does
/// nothing in a running agent. A test can end the agent there, as a crash would, and look at what is left behind.
///
/// So a change without the hook around it is a change whose interruption nobody tests.
#[derive(Clone, Default)]
pub(super) struct StepHook(Option<Arc<dyn Fn(Moment) + Send + Sync>>);

impl StepHook {
    #[cfg(test)]
    pub(super) fn new(hook: impl Fn(Moment) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(hook)))
    }

    pub(super) fn around<R>(&self, step: &'static str, work: impl FnOnce() -> R) -> R {
        self.call(Moment::Before(step));
        let result = work();
        self.call(Moment::After(step));
        result
    }

    pub(super) async fn around_waiting<R>(
        &self,
        step: &'static str,
        work: impl Future<Output = R>,
    ) -> R {
        self.call(Moment::Before(step));
        let result = work.await;
        self.call(Moment::After(step));
        result
    }

    fn call(&self, moment: Moment) {
        if let Some(hook) = &self.0 {
            hook(moment);
        }
    }
}

impl fmt::Debug for StepHook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("StepHook")
            .field(&self.0.is_some())
            .finish()
    }
}
