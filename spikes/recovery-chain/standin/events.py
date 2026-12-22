"""One log of all calls, written by controller, node and "NAS" to the same file on the virtual machine."""

import json
import os
import time

STATE_DIRECTORY = "/var/lib/standin"


def record(component, event, **details):
    line = json.dumps({"time": round(time.time(), 3), "component": component, "event": event, **details})
    print(line, flush=True)
    descriptor = os.open(f"{STATE_DIRECTORY}/events.log", os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o644)
    try:
        os.write(descriptor, line.encode() + b"\n")
    finally:
        os.close(descriptor)
