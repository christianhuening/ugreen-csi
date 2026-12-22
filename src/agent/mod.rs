//! The part that runs on the NAS. It owns the volumes: their files, their records and their exports. Nothing else
//! touches them or the kernel's target.

pub mod fence;
pub mod files;
pub mod nvmet;
pub mod preflight;
pub mod record;
pub mod settings;
mod step_hook;
pub mod target;
pub mod volumes;
