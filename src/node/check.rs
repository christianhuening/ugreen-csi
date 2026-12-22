//! What to do with a volume, given what is mounted at its staging path. Every call from Kubernetes starts here.

use std::cmp::Ordering;

use crate::names::Generation;

/// What is mounted at a volume's staging path. [`crate::node::nvme::NvmeHost::staged_disk`] finds it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedDisk {
    NotMounted,
    Mounted {
        /// `None` if nothing tells the generation: the disk is gone and there is no record of it, or the disk
        /// there is not this volume's.
        generation: Option<Generation>,
        /// The disk still exists and has a connection that works or is being restored.
        alive: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageAction {
    /// The right disk is mounted and alive.
    Keep,
    /// The call is older than what is mounted. Change nothing and return an error.
    RejectLateCall,
    /// Connect the disk of the call's generation and mount it over whatever is there.
    ConnectAndMount,
    /// Change nothing and return "unavailable": only a newer attachment helps.
    WaitForNewAttachment,
}

/// Decides what a call with the generation `call` has to do.
pub fn decide(found: &StagedDisk, call: Generation) -> StageAction {
    let (generation, alive) = match found {
        StagedDisk::NotMounted => return StageAction::ConnectAndMount,
        StagedDisk::Mounted { generation, alive } => (generation, *alive),
    };
    match (generation.map(|generation| generation.cmp(&call)), alive) {
        (Some(Ordering::Greater), _) => StageAction::RejectLateCall,
        (Some(Ordering::Equal), true) => StageAction::Keep,
        (Some(Ordering::Equal), false) => StageAction::WaitForNewAttachment,
        (Some(Ordering::Less), _) => StageAction::ConnectAndMount,
        // The living disk of somebody else. Nothing this call can do makes that right.
        (None, true) => StageAction::WaitForNewAttachment,
        // Waiting could last for ever, because nothing will tell the generation later either. Trying is safe:
        // the NAS refuses every generation but the current one, and the dead mount stays until the new one works.
        (None, false) => StageAction::ConnectAndMount,
    }
}

#[cfg(test)]
mod tests {
    use super::StageAction::{ConnectAndMount, Keep, RejectLateCall, WaitForNewAttachment};
    use super::*;

    #[test]
    fn decide_covers_every_combination() {
        const OLDER: Option<Generation> = Some(Generation(4));
        const EQUAL: Option<Generation> = Some(Generation(5));
        const NEWER: Option<Generation> = Some(Generation(6));
        const UNKNOWN: Option<Generation> = None;

        assert_eq!(
            decide(&StagedDisk::NotMounted, Generation(5)),
            ConnectAndMount
        );
        for (generation, alive, expected) in [
            (OLDER, true, ConnectAndMount),
            (OLDER, false, ConnectAndMount),
            (EQUAL, true, Keep),
            (EQUAL, false, WaitForNewAttachment),
            (NEWER, true, RejectLateCall),
            (NEWER, false, RejectLateCall),
            (UNKNOWN, true, WaitForNewAttachment),
            (UNKNOWN, false, ConnectAndMount),
        ] {
            let found = StagedDisk::Mounted { generation, alive };
            assert_eq!(decide(&found, Generation(5)), expected, "{found:?}");
        }
    }
}
