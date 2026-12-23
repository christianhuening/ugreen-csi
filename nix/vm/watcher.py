"""Uses a pod's directory like a program that is started again and again, and counts what it sees.

usage: watcher.py <directory> <result>

It opens the file `identity`, lists the directory and creates a file in it, without a pause. The directory must be the
volume all the time: errors of a dead disk are fine, an empty directory or the node's own disk are not. The result is a
JSON object with the number of times for each observation. It is written several times a second.
"""

import collections
import errno
import json
import os
import sys
import threading
import time

directory, result = sys.argv[1:]
# The disk of the directory above the pod's mount.
own_disk = os.stat(os.path.dirname(directory)).st_dev
identity = os.path.join(directory, "identity")
seen: collections.Counter[str] = collections.Counter()


def read_identity() -> str:
    file = os.open(identity, os.O_RDONLY)
    try:
        if os.fstat(file).st_dev == own_disk:
            return "on the node's own disk"
        return "right" if os.read(file, 100) == b"the volume\n" else "wrong"
    finally:
        os.close(file)


def list_directory() -> str:
    return "right" if "identity" in os.listdir(directory) else "incomplete"


def create_file() -> str:
    path = os.path.join(directory, "created")
    file = os.open(path, os.O_WRONLY | os.O_CREAT)
    try:
        return "on the node's own disk" if os.fstat(file).st_dev == own_disk else "right"
    finally:
        os.close(file)


def repeat(name: str, look) -> None:
    while True:
        try:
            outcome = look()
        except OSError as error:
            outcome = errno.errorcode[error.errno]
        seen[f"{name}: {outcome}"] += 1


# While the NAS is away, one of them can hang, and the others go on.
for name, look in [("read", read_identity), ("list", list_directory), ("create", create_file)]:
    threading.Thread(target=repeat, args=(name, look), daemon=True).start()
while True:
    with open(f"{result}.new", "w") as file:
        json.dump(dict(seen), file)
    os.replace(f"{result}.new", result)
    time.sleep(0.2)
