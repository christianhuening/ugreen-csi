"""Inserts rows as fast as one client can, and writes down which ones PostgreSQL confirmed, and when."""

import itertools
import subprocess
import time

INSERT_COMMAND = ["psql", "--host=10.43.0.100", "--username=postgres", "--no-psqlrc", "--quiet", "--command"]

with open("/var/lib/writer-confirmed", "a", buffering=1) as confirmed:
    for row in itertools.count(1_000_001):
        try:
            insert = subprocess.run(
                [*INSERT_COMMAND, f"insert into entries values ({row}, 'written during the test')"],
                capture_output=True,
                timeout=5,
                env={"PGCONNECT_TIMEOUT": "2", "PATH": "/run/current-system/sw/bin"},
            )
        except subprocess.TimeoutExpired:
            continue
        if insert.returncode == 0:
            confirmed.write(f"{time.time():.3f} {row}\n")
        else:
            time.sleep(0.2)
