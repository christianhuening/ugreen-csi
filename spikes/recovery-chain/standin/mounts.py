"""Mount table and mounts. Reads only /proc/self/mountinfo, never the mounted file systems."""

import ctypes
import os
import re
import struct
from dataclasses import dataclass
from pathlib import Path

LIBRARY = ctypes.CDLL(None, use_errno=True)
LIBRARY.syscall.restype = ctypes.c_long

CURRENT_DIRECTORY = -100
SYSCALL_OPEN_TREE = 428
SYSCALL_MOVE_MOUNT = 429
SYSCALL_MOUNT_SETATTR = 442
OPEN_TREE_CLONE = 1
EMPTY_PATH = 0x1000
MOVE_MOUNT_FROM_EMPTY_PATH = 4
MOUNT_PRIVATE = 1 << 18
UNMOUNT_NOFOLLOW = 8


@dataclass(frozen=True)
class Mount:
    mount_id: int
    parent_id: int
    device_number: str
    mount_point: str


def list_mounts():
    found = []
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        mount_id, parent_id, device_number, _, mount_point, *_ = line.split(" ")
        mount_point = re.sub(r"\\([0-7]{3})", lambda escaped: chr(int(escaped[1], 8)), mount_point)
        found.append(Mount(int(mount_id), int(parent_id), device_number, mount_point))
    return found


def layers(mount_point):
    return [mount for mount in list_mounts() if mount.mount_point == mount_point]


def top_layer(mount_point):
    """The visible mount: the one that no other mount at the same place lies on."""
    stacked = layers(mount_point)
    covered = {mount.parent_id for mount in stacked}
    return next((mount for mount in stacked if mount.mount_id not in covered), None)


def checked(result, operation):
    if result < 0:
        error_number = ctypes.get_errno()
        raise OSError(error_number, f"{operation}: {os.strerror(error_number)}")
    return result


def place_private_clone(source, target):
    """Bind source to target as a mount with its own propagation group, on top of whatever is there."""
    tree = checked(
        LIBRARY.syscall(SYSCALL_OPEN_TREE, CURRENT_DIRECTORY, source.encode(), OPEN_TREE_CLONE | os.O_CLOEXEC),
        "open_tree",
    )
    try:
        attributes = struct.pack("QQQQ", 0, 0, MOUNT_PRIVATE, 0)
        checked(
            LIBRARY.syscall(SYSCALL_MOUNT_SETATTR, tree, b"", EMPTY_PATH, attributes, len(attributes)),
            "mount_setattr",
        )
        checked(
            LIBRARY.syscall(
                SYSCALL_MOVE_MOUNT, tree, b"", CURRENT_DIRECTORY, target.encode(), MOVE_MOUNT_FROM_EMPTY_PATH
            ),
            "move_mount",
        )
    finally:
        os.close(tree)


def unmount_until_nothing_is_left(mount_point):
    removed_layers = 0
    while top_layer(mount_point) is not None:
        checked(LIBRARY.umount2(mount_point.encode(), UNMOUNT_NOFOLLOW), f"umount {mount_point}")
        removed_layers += 1
    return removed_layers
