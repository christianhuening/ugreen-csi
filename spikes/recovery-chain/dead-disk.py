# Runs inside the NixOS test driver, which provides machine and subtest.
SUBSYSTEM = "nqn.2026-12.de.huenix.ugreen-csi:spike"
TARGET = "/sys/kernel/config/nvmet"
STANDIN_DISK = "standin-00000000-0000-0000-0000-000000000001-g1"

# What the start script and the probe of the PostgreSQL container do with their directory.
OPERATIONS = [
    "cat {directory}/18/PG_VERSION",
    "cat {directory}/18/never-read",
    "test -s {directory}/18/PG_VERSION",
    "ls -A {directory}",
    "ls -A {directory}/18",
    "mkdir -p {directory}/18",
    "mkdir -p {directory}/new",
    "touch {directory}/18/new",
    "stat --format=%F {directory}",
    "stat --file-system --format=%T {directory}",
    "mountpoint {directory}",
]


def fill(device, directory):
    machine.succeed(
        f"mkfs.ext4 -q -b 4096 -E nodiscard {device}",
        f"mkdir -p {directory}",
        f"mount -t ext4 -o nodiscard {device} {directory}",
        f"mkdir {directory}/18",
        f"echo 18 > {directory}/18/PG_VERSION",
        f"echo data > {directory}/18/never-read",
        "sync",
        "echo 3 > /proc/sys/vm/drop_caches",
        f"cat {directory}/18/PG_VERSION",
    )


def observe(directory):
    observed = {}
    for operation in OPERATIONS:
        command = operation.format(directory=directory)
        status, output = machine.execute(f"({command}) 2>&1")
        observed[operation] = (status, output.strip().replace(directory, "DIRECTORY"))
    return observed


def attach_over_network(subsystem):
    """Export /root/nvme.img under this name, connect to it, and return the name of the new disk."""
    machine.succeed(
        f"mkdir {TARGET}/subsystems/{subsystem}",
        f"echo 1 > {TARGET}/subsystems/{subsystem}/attr_allow_any_host",
        f"mkdir {TARGET}/subsystems/{subsystem}/namespaces/1",
        f"echo -n /root/nvme.img > {TARGET}/subsystems/{subsystem}/namespaces/1/device_path",
        f"echo 1 > {TARGET}/subsystems/{subsystem}/namespaces/1/enable",
        f"ln -s {TARGET}/subsystems/{subsystem} {TARGET}/ports/1/subsystems/",
        "nvme connect --transport=tcp --traddr=127.0.0.1 --trsvcid=4420 --ctrl-loss-tmo=-1 --reconnect-delay=5"
        f" --nqn={subsystem}",
    )
    return machine.wait_until_succeeds("ls /sys/block | grep -E '^nvme[0-9]+n1$'", timeout=30).strip()


start_all()
machine.wait_for_unit("multi-user.target")
machine.succeed("truncate --size 256M /root/nvme.img /root/mapper.img", "mkdir -p /var/lib/standin")

with subtest("a real NVMe/TCP disk"):
    machine.succeed(
        f"mkdir -p {TARGET}/subsystems/{SUBSYSTEM}-empty {TARGET}/ports/1",
        f"echo tcp > {TARGET}/ports/1/addr_trtype",
        f"echo ipv4 > {TARGET}/ports/1/addr_adrfam",
        f"echo 127.0.0.1 > {TARGET}/ports/1/addr_traddr",
        f"echo 4420 > {TARGET}/ports/1/addr_trsvcid",
        f"ln -s {TARGET}/subsystems/{SUBSYSTEM}-empty {TARGET}/ports/1/subsystems/",
    )
    dead_disk = attach_over_network(SUBSYSTEM)
    fill(f"/dev/{dead_disk}", "/mnt/nvme")
    machine.succeed(f"rm {TARGET}/ports/1/subsystems/{SUBSYSTEM}")
    machine.wait_until_fails(f"test -b /dev/{dead_disk}", timeout=60)
    real = observe("/mnt/nvme")
    mount_entry = machine.succeed("grep ' /mnt/nvme ' /proc/self/mountinfo").strip()
    print(f"RESULT mountinfo of the dead NVMe disk: {mount_entry}")
    machine.fail(f"test -e /sys/dev/block/{mount_entry.split()[2]}")

with subtest("the stand-in's disk"):
    machine.succeed(
        "losetup /dev/loop0 /root/mapper.img",
        f'dmsetup create {STANDIN_DISK} --table "0 $(blockdev --getsz /dev/loop0) linear /dev/loop0 0"',
    )
    fill(f"/dev/mapper/{STANDIN_DISK}", "/mnt/mapper")
    machine.succeed("standin nas restart")
    imitated = observe("/mnt/mapper")

print(machine.succeed("dmesg | grep -iE 'nvme|ext4|dm-0' | tail -40"))
print(machine.succeed("ls -l /sys/dev/block/; cat /proc/self/mountinfo | grep /mnt/"))
for operation in OPERATIONS:
    print(f"RESULT {operation:55} NVMe: {real[operation]}   stand-in: {imitated[operation]}")
with subtest("both behave the same"):
    assert real == imitated
with subtest("a cached file cannot be read any more, so the liveness probe notices"):
    assert real["cat {directory}/18/PG_VERSION"][0] != 0
with subtest("a new attachment of the same file, mounted over the dead one"):
    machine.succeed(
        f"rmdir {TARGET}/subsystems/{SUBSYSTEM}/namespaces/1",
        f"rmdir {TARGET}/subsystems/{SUBSYSTEM}",
    )
    new_disk = attach_over_network(f"{SUBSYSTEM}-2")
    machine.succeed(f"e2fsck -p /dev/{new_disk} || test $? -eq 1", f"mount -o nodiscard /dev/{new_disk} /mnt/nvme")
    assert machine.succeed("cat /mnt/nvme/18/PG_VERSION").strip() == "18"
    layers = [line.split()[2] for line in machine.succeed("grep ' /mnt/nvme ' /proc/self/mountinfo").splitlines()]
    print(f"RESULT dead disk {dead_disk} and new disk {new_disk}, device numbers at the mount point: {layers}")
    assert len(set(layers)) == 2, "a dead mount and a living one must be distinguishable by device number"
