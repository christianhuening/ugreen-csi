"""Writes to a directory as fast as it can, and notes what has reached the disk for certain.

usage: writer.py <directory> <log>

Side by side, it
- creates small files, ten at a time, and calls syncfs. Then `<log>.files` gets a line for each in the format of
  sha256sum;
- overwrites the file `counter` again and again with the next number, straight to the disk. Then `<log>.counter` gets
  the number;
- overwrites the file `pressure` without asking for anything, so that many writes are always under way.

Every process ends with its first error, and the program ends when all have ended.
"""

import ctypes
import hashlib
import mmap
import os
import sys

BLOCK = 4096
PRESSURE_WRITE = 64 * BLOCK
PRESSURE_WRITES = 128

libc = ctypes.CDLL(None, use_errno=True)


def write_files(log: int) -> None:
    directory = os.open(".", os.O_RDONLY | os.O_DIRECTORY)
    number = 0
    while True:
        lines = []
        for _file in range(10):
            number += 1
            content = os.urandom(5 * BLOCK - 100)
            with open(f"file-{number}", "xb") as file:
                file.write(content)
            lines.append(f"{hashlib.sha256(content).hexdigest()}  file-{number}\n")
        if libc.syncfs(directory) != 0:
            raise OSError(ctypes.get_errno(), "syncfs has failed")
        os.write(log, "".join(lines).encode())


def count(log: int) -> None:
    file = os.open("counter", os.O_WRONLY | os.O_CREAT | os.O_DIRECT | os.O_SYNC)
    block = mmap.mmap(-1, BLOCK)
    number = 0
    while True:
        number += 1
        block[:] = number.to_bytes(8) * (BLOCK // 8)
        os.pwrite(file, block, 0)
        os.pwrite(log, f"{number:20}\n".encode(), 0)


def press() -> None:
    file = os.open("pressure", os.O_WRONLY | os.O_CREAT | os.O_DIRECT)
    blocks = mmap.mmap(-1, PRESSURE_WRITE)
    while True:
        blocks[:] = os.urandom(PRESSURE_WRITE)
        for position in range(PRESSURE_WRITES):
            os.pwrite(file, blocks, position * PRESSURE_WRITE)


def main() -> None:
    directory, log = sys.argv[1:]
    log = os.path.abspath(log)
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC
    files_log = os.open(f"{log}.files", flags | os.O_APPEND)
    counter_log = os.open(f"{log}.counter", flags)
    os.makedirs(directory, exist_ok=True)
    os.chdir(directory)
    work = [
        lambda: write_files(files_log),
        lambda: count(counter_log),
        press,
        press,
    ]
    for task in work:
        if os.fork() == 0:
            try:
                task()
            except OSError as error:
                print(f"the writer ends: {error}", file=sys.stderr, flush=True)
                os._exit(1)
    for _task in work:
        os.wait()


main()
