"""Device-mapper disks, one per attachment. They take the place of the NVMe disks of the real driver."""

import fcntl
import os
import re
import struct
import subprocess
from dataclasses import dataclass
from pathlib import Path

import mounts

NAME_PATTERN = re.compile(r"standin-(?P<volume>[0-9a-f-]{36})-g(?P<generation>\d+)")
EXT4_IOC_SHUTDOWN = 0x8004587D
SHUTDOWN_WITHOUT_FLUSHING_THE_JOURNAL = 2


def run(*command):
    finished = subprocess.run(command, capture_output=True, text=True)
    if finished.returncode != 0:
        raise RuntimeError(
            f"{' '.join(command)}: exit code {finished.returncode}: {finished.stderr or finished.stdout}"
        )
    return finished.stdout.strip()


@dataclass(frozen=True)
class Disk:
    name: str
    volume: str
    generation: int
    device_number: str
    device_path: str

    def is_dead(self):
        return " error" in run("dmsetup", "table", self.name)


def disk_name(volume, generation):
    return f"standin-{volume}-g{generation}"


def list_disks():
    found = []
    for name_file in Path("/sys/block").glob("dm-*/dm/name"):
        block_directory = name_file.parent.parent
        try:
            name = name_file.read_text().strip()
            device_number = (block_directory / "dev").read_text().strip()
        except OSError:
            continue  # The kernel is removing this disk right now.
        if match := NAME_PATTERN.fullmatch(name):
            found.append(
                Disk(name, match["volume"], int(match["generation"]), device_number, f"/dev/{block_directory.name}")
            )
    return found


def find(name):
    return next((disk for disk in list_disks() if disk.name == name), None)


def find_by_device_number(device_number):
    return next((disk for disk in list_disks() if disk.device_number == device_number), None)


def create(name, backing_device):
    sectors = run("blockdev", "--getsz", backing_device)
    table = f"0 {sectors} linear {backing_device} 0"
    run("dmsetup", "create", name, "--noudevsync", "--noudevrules", "--table", table)


def hang(disk):
    """Every read and write waits from now on, like on an NVMe disk whose target is gone."""
    run("dmsetup", "suspend", "--noflush", "--nolockfs", disk.name)


def cut_off(disk):
    """Every read and write fails from now on, also those that are waiting."""
    if disk.is_dead():
        return
    hang(disk)
    sectors = run("blockdev", "--getsz", disk.device_path)
    run("dmsetup", "reload", disk.name, "--table", f"0 {sectors} error")
    run("dmsetup", "resume", "--noflush", "--nolockfs", disk.name)


def remove_by_surprise(disk):
    """What the kernel does when an NVMe disk with a mounted file system disappears.

    Device-mapper cannot remove a disk that is in use, so this repeats the steps of the kernel's
    fs_bdev_mark_dead by hand: drop cached names and files, then shut the file system down. Without that, reads of
    cached files would still succeed. dead-disk-test.nix compares the result with a real NVMe disk.
    """
    cut_off(disk)
    layer = next((mount for mount in mounts.list_mounts() if mount.device_number == disk.device_number), None)
    if layer is not None:
        root_directory = os.open(layer.mount_point, os.O_RDONLY | os.O_DIRECTORY)
        try:
            shutdown_flags = struct.pack("I", SHUTDOWN_WITHOUT_FLUSHING_THE_JOURNAL)
            fcntl.ioctl(root_directory, EXT4_IOC_SHUTDOWN, shutdown_flags)
        finally:
            os.close(root_directory)
    Path("/proc/sys/vm/drop_caches").write_text("3")
    # The kernel removes the entry when the last mount is gone.
    run("dmsetup", "remove", "--deferred", disk.name)
