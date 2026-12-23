# Reads the report of a test program made with Ginkgo. Shared by sanity.nix and storage-suite.nix, which put it in front
# of their test script.

# Other files in front of this one import the same.
import json  # noqa: F811
from pathlib import Path
from typing import Any  # noqa: F811


def ginkgo_report(node: BaseMachine) -> dict[str, Any]:
    """The content of /tmp/report.json on this node.

    `succeed("cat /tmp/report.json")` can damage it: it takes its output from the machine's console, and QEMU drops blocks
    of a long output there if the test does not read it fast enough.
    """
    node.copy_from_machine("/tmp/report.json")
    [suite] = json.loads(Path(node.out_dir, "report.json").read_text())
    return suite
