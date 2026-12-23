# Shared by the VM tests in which a part of the NAS's disk fails, behind exports.py and agent.py. `nas` needs the
# kernel modules of the device mapper that the test uses.

DISK = "/dev/disk/by-id/virtio-volume1"
# One MiB, in sectors.
SPOT_LENGTH = 2048


def put_volume_on_mapper() -> None:
    """Mounts /volume1 again so that its disk can be disturbed. Nothing may use it yet."""
    size = disk_size()
    nas.succeed(
        "umount /volume1",
        f"echo 0 {size} linear {DISK} 0 | dmsetup create volume1",
        "mount /dev/mapper/volume1 /volume1",
    )


def disk_size() -> int:
    """In sectors."""
    return int(nas.succeed(f"blockdev --getsz {DISK}"))


def find_spot(file: str) -> tuple[int, int]:
    """Finds a MiB of a file that lies in one piece on the disk.

    Returns where it starts, in the file in MiB and on the disk in sectors.
    """
    extents = nas.succeed(f"filefrag -v -b512 {file}")
    for extent in re.finditer(
        r"^ *\d+: +(\d+)\.\. *(\d+): +(\d+)\.\.", extents, re.MULTILINE
    ):
        first, last, on_disk = map(int, extent.groups())
        mebibyte = -(-first // SPOT_LENGTH)
        start = mebibyte * SPOT_LENGTH
        if start + SPOT_LENGTH <= last + 1:
            return mebibyte, on_disk + start - first
    raise AssertionError(extents)


def change_disk(spot: int, target: str) -> None:
    """Puts a target of the device mapper under the spot of the disk that starts at this sector."""
    end = spot + SPOT_LENGTH
    table = "\n".join(
        [
            f"0 {spot} linear {DISK} 0",
            f"{spot} {SPOT_LENGTH} {target}",
            f"{end} {disk_size() - end} linear {DISK} {end}",
        ]
    )
    nas.succeed(
        f"cat > /tmp/table << 'END'\n{table}\nEND",
        # The options keep dmsetup itself from waiting for the file system.
        "dmsetup suspend --noflush --nolockfs volume1",
        "dmsetup load volume1 /tmp/table",
        "dmsetup resume volume1",
    )


def heal_disk(spot: int) -> None:
    change_disk(spot, f"linear {DISK} {spot}")
