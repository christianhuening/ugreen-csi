"""The "NAS": volume files, their records and the attachments. Follows the design's agent, without a network."""

import json
import os
import uuid
from pathlib import Path

import disks
import events

STATE_DIRECTORY = Path(events.STATE_DIRECTORY)
VOLUMES_DIRECTORY = STATE_DIRECTORY / "volumes"
BOOT_ID_FILE = STATE_DIRECTORY / "boot-id"
# Exists while the NAS is away.
AWAY_FILE = STATE_DIRECTORY / "away"
# Set by the test: how many of the next answers to ControllerPublish get lost on their way to the attacher.
ANSWERS_TO_LOSE_FILE = STATE_DIRECTORY / "answers-to-lose"
# How often Attach must be answered before ListVolumes reports the volume as attached. The design says three.
ANSWERS_REQUIRED_FILE = STATE_DIRECTORY / "answers-required"


class Unreachable(Exception):
    pass


class AttachedElsewhere(Exception):
    pass


def read_number(number_file, default):
    return int(number_file.read_text()) if number_file.exists() else default


def write_atomically(target_file, content):
    temporary_file = target_file.with_suffix(".new")
    temporary_file.write_text(content)
    os.replace(temporary_file, target_file)


def current_boot_id():
    if not BOOT_ID_FILE.exists():
        write_atomically(BOOT_ID_FILE, str(uuid.uuid4()))
    return BOOT_ID_FILE.read_text()


def check_reachable():
    if AWAY_FILE.exists():
        raise Unreachable("the NAS is away")


class Volume:
    """One volume with its record. An attachment from an earlier NAS boot counts as detached."""

    def __init__(self, volume_id):
        self.volume_id = volume_id
        self.directory = VOLUMES_DIRECTORY / volume_id
        self.record = json.loads((self.directory / "volume.json").read_text())
        if self.record["node"] and self.record["boot"] != current_boot_id():
            self.store(node=None)

    def store(self, **changes):
        self.record.update(changes)
        write_atomically(self.directory / "volume.json", json.dumps(self.record))

    @property
    def disk_name(self):
        return disks.disk_name(self.volume_id, self.record["generation"])

    def attach(self, node):
        if self.record["node"] == node:
            self.store(answers=self.record["answers"] + 1)
        elif self.record["node"]:
            raise AttachedElsewhere(f"attached to {self.record['node']}")
        else:
            generation = self.record["generation"] + 1
            disks.create(disks.disk_name(self.volume_id, generation), self.backing_device())
            self.store(node=node, generation=generation, boot=current_boot_id(), answers=1)
        return {"generation": str(self.record["generation"]), "disk": self.disk_name}

    def detach(self, node):
        if self.record["node"] != node:
            return
        disk = disks.find(self.disk_name)
        if disk is not None:
            disks.remove_by_surprise(disk)
        self.store(node=None)

    def backing_device(self):
        data_file = str(self.directory / "data.img")
        existing = disks.run("losetup", "--noheadings", "--output", "NAME", "--associated", data_file)
        return existing or disks.run("losetup", "--find", "--show", "--sector-size", "4096", data_file)

    def reported_node(self):
        answers_required = read_number(ANSWERS_REQUIRED_FILE, 3)
        return self.record["node"] if self.record["answers"] >= answers_required else None


def create_volume(name, size):
    volume_id = str(uuid.uuid5(uuid.NAMESPACE_OID, name))
    directory = VOLUMES_DIRECTORY / volume_id
    if not directory.exists():
        temporary_directory = VOLUMES_DIRECTORY / f"creating-{volume_id}"
        temporary_directory.mkdir(parents=True, exist_ok=True)
        data_file = str(temporary_directory / "data.img")
        disks.run("fallocate", "--length", str(size), data_file)
        disks.run("mkfs.ext4", "-q", "-F", "-b", "4096", "-E", "nodiscard", data_file)
        empty_record = {"size": size, "node": None, "generation": 0, "boot": None, "answers": 0}
        (temporary_directory / "volume.json").write_text(json.dumps(empty_record))
        temporary_directory.rename(directory)
    return volume_id


def list_volumes():
    return [
        Volume(directory.name) for directory in VOLUMES_DIRECTORY.glob("*-*") if (directory / "volume.json").exists()
    ]


def take_lost_answer():
    """Whether the answer that is about to be sent gets lost."""
    remaining = read_number(ANSWERS_TO_LOSE_FILE, 0)
    if remaining > 0:
        write_atomically(ANSWERS_TO_LOSE_FILE, str(remaining - 1))
    return remaining > 0


def hang():
    AWAY_FILE.touch()
    for disk in disks.list_disks():
        if not disk.is_dead():
            disks.hang(disk)
    events.record("nas", "hangs")


def restart():
    write_atomically(BOOT_ID_FILE, str(uuid.uuid4()))
    for disk in disks.list_disks():
        if not disk.is_dead():
            disks.remove_by_surprise(disk)
    AWAY_FILE.unlink(missing_ok=True)
    events.record("nas", "is back after a restart")
