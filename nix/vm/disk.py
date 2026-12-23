# Shared by the VM tests in which the disk of the NAS hangs or fails, which put it behind exports.py and agent.py. The NAS
# needs the kernel modules of the device mapper that the test uses, for example dm_mod and dm_delay.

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


def extents(machine: BaseMachine, file: str) -> list[tuple[int, int, int]]:
    """The pieces of a file in sectors: the first and the last one in the file, and where the first one lies on the disk."""
    listed = machine.succeed(f"filefrag -v -b512 {file}")
    found = re.finditer(r"^ *\d+: +(\d+)\.\. *(\d+): +(\d+)\.\.", listed, re.MULTILINE)
    return [(int(extent[1]), int(extent[2]), int(extent[3])) for extent in found]


def find_spot(file: str) -> tuple[int, int]:
    """Finds a MiB of a file that lies in one piece on the disk.

    Returns where it starts, in the file in MiB and on the disk in sectors.
    """
    for first, last, on_disk in extents(nas, file):
        mebibyte = -(-first // SPOT_LENGTH)
        start = mebibyte * SPOT_LENGTH
        if start + SPOT_LENGTH <= last + 1:
            return mebibyte, on_disk + start - first
    raise AssertionError(f"{file} is in too many pieces")


def find_spot_behind(node: BaseMachine, file: str, volume_file: str) -> int:
    """Finds a MiB of a file in a mounted volume that lies in one piece on the volume, and there in one piece on the
    disk of the NAS. Returns where it starts on that disk, in sectors."""
    for first_in_file, last_in_file, start in extents(node, file):
        for first, last, on_disk in extents(nas, volume_file):
            start_here = max(start, first)
            if start_here + SPOT_LENGTH <= min(start + last_in_file - first_in_file, last) + 1:
                return on_disk + start_here - first
    raise AssertionError(f"{file} is in too many pieces")


def change_disk(spot: int, target: str) -> None:
    """Puts a target of the device mapper under the spot of the disk that starts at this sector."""
    end = spot + SPOT_LENGTH
    load_table(
        f"0 {spot} linear {DISK} 0",
        f"{spot} {SPOT_LENGTH} {target}",
        f"{end} {disk_size() - end} linear {DISK} {end}",
    )


def load_table(*lines: str) -> None:
    table = "\n".join(lines)
    nas.succeed(
        f"cat > /tmp/table << 'END'\n{table}\nEND",
        # The options keep dmsetup itself from waiting for the file system.
        "dmsetup suspend --noflush --nolockfs volume1",
        "dmsetup load volume1 /tmp/table",
        "dmsetup resume volume1",
    )


def delay_flushes(milliseconds: int) -> None:
    """On the whole disk. So every change that the agent makes takes this long several times."""
    load_table(f"0 {disk_size()} delay {DISK} 0 0 {DISK} 0 0 {DISK} 0 {milliseconds}")


def let_writes_hang(spot: int) -> None:
    """For an hour. A flush goes through, because it would hold up the agent's records as well."""
    change_disk(spot, delay(spot, 3_600_000))


def wait_for_hanging_write() -> None:
    """Returns when at least one write hangs in the spot of `let_writes_hang`."""
    # The device mapper shows how many reads, writes and flushes it holds back.
    nas.wait_until_succeeds("dmsetup status --noflush volume1 | grep --extended-regexp ' delay [0-9]+ [1-9]'", timeout=30)


def delay(spot: int, milliseconds: int) -> str:
    """A target of the device mapper that holds every write back for this long, but no read and no flush."""
    return f"delay {DISK} {spot} 0 {DISK} {spot} {milliseconds} {DISK} {spot} 0"


def slow_writes_down(spot: int, milliseconds: int) -> None:
    """The spot becomes a disk of its own, so that `wait_for_slow_write` can tell its writes from all others."""
    nas.succeed(f"echo 0 {SPOT_LENGTH} {delay(spot, milliseconds)} | dmsetup create slow")
    change_disk(spot, "linear /dev/mapper/slow 0")


def wait_for_slow_write() -> None:
    """Returns while a write to the slow spot is under way."""
    nas.wait_until_succeeds(
        "[ $(awk '{print $2}' /sys/block/$(basename $(realpath /dev/mapper/slow))/inflight) -ge 1 ]", timeout=30
    )


def speed_writes_up(spot: int) -> None:
    """Ends `slow_writes_down`. No write may be under way."""
    heal_disk(spot)
    nas.succeed("dmsetup remove slow")


def checksum_on_disk(spot: int) -> str:
    """What has really reached the disk, whatever the NAS has in its memory."""
    return nas.succeed(
        f"dd if={DISK} bs=512 skip={spot} count={SPOT_LENGTH} iflag=direct status=none | sha256sum"
    ).split()[0]


def heal_disk(spot: int) -> None:
    change_disk(spot, f"linear {DISK} {spot}")
