//! System calls that `rustix` does not offer. The only file with unsafe code.
#![allow(unsafe_code)]

use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd};

/// `struct mount_attr` in linux/mount.h.
#[repr(C)]
struct MountAttributes {
    set: u64,
    clear: u64,
    propagation: u64,
    user_namespace: u64,
}

/// `MOUNT_ATTR_RDONLY` in linux/mount.h.
const READ_ONLY: u64 = 1;

/// Separates a mount from all others, so that mounting and unmounting there or here has no effect on the other
/// side, and makes it read-only if asked.
///
/// Meant for a mount that `open_tree` has just cloned and that is not visible anywhere yet.
pub fn make_mount_private(mount: impl AsFd, read_only: bool) -> io::Result<()> {
    let attributes = MountAttributes {
        set: if read_only { READ_ONLY } else { 0 },
        clear: 0,
        propagation: libc::MS_PRIVATE,
        user_namespace: 0,
    };
    // SAFETY: The kernel only reads the two pointers during the call. Both point to values that live longer, the
    // path ends with a zero byte, and the size is that of the structure.
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            mount.as_fd().as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            &raw const attributes,
            mem::size_of::<MountAttributes>(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
