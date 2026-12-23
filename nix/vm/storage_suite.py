# Runs the storage tests of the Kubernetes project. For storage-suite.nix, which puts it behind kubernetes.py.

# What a test says when it skips itself, and why that is right for this driver.
SKIPPED_BECAUSE = {
    "Filesystem volume case should be covered by block volume case": "there are no raw block volumes",
    "Multiple generic ephemeral volumes with immediate binding": "the same test runs with late binding",
    "does not support cloning": "there are no clones",
    "does not support multiple PVs with the same volumeHandle": "a volume belongs to one PersistentVolume",
    "does not support populating data from snapshot": "there are no snapshots",
    "does not support volume clone": "there are no clones",
    "does not support volume snapshots": "there are no snapshots",
    "doesn't specify performance test options": "how fast it has to be depends on the NAS",
    "doesn't support RWX": "a volume belongs to one node at a time",
    "has no configured VolumeAttributesClass": "only the size of a volume can be changed",
    "supports VolumeMountGroup, which is incompatible with this test": (
        "the node plugin sets the group of the files, and not the kubelet as the test expects"
    ),
}
# These tests are left out. kubernetes-kubelet.nix restarts the kubelet in another way.
DISRUPTIVE = "[Disruptive]"
WHY_NOT_DISRUPTIVE = "it stops the kubelet or cuts the network over SSH"


def run_storage_suite(labels: str) -> None:
    """Runs the storage tests with these labels, and checks that only tests are skipped that the driver cannot pass."""
    with subtest("the cluster runs, and deleting a claim deletes its volume"):
        install()
        # The tests wait until the volume of a deleted claim is gone. operations.md describes this change.
        kubectl("delete storageclass ugreen-csi")
        node1.succeed(
            f"helm upgrade ugreen-csi {CHART} --namespace {NAMESPACE} --reuse-values"
            " --set storageClass.reclaimPolicy=Delete"
        )

    with subtest(f"the storage tests of Kubernetes pass, those with {labels}"):
        status, output = node1.execute(
            "ginkgo --procs=8 --no-color --timeout=14m --output-dir=/tmp --json-report=report.json"
            f" --focus='External.Storage' --label-filter={shlex.quote(labels)} $(type -P e2e.test) --"
            " --provider=skeleton --kubeconfig=$KUBECONFIG --storage.testdriver=/etc/ugreen-csi/driver.json 2>&1",
            timeout=timedelta(minutes=15),
        )
        print(output)
        t.assertEqual(status, 0)

    with subtest("only tests are skipped that the driver cannot pass"):
        [suite] = json.loads(node1.succeed("cat /tmp/report.json"))
        passed = 0
        for test in suite["SpecReports"]:
            name = " ".join(
                [*(test["ContainerHierarchyTexts"] or []), test["LeafNodeText"]]
            )
            if not name.startswith("External Storage"):
                continue
            message = test.get("Failure", {}).get("Message", "")
            if test["State"] == "passed":
                passed += 1
                print(f"RESULT passed in {test['RunTime'] / 1e9:.0f} s: {name}")
            elif message:
                [reason] = [
                    reason
                    for text, reason in SKIPPED_BECAUSE.items()
                    if text in message
                ]
                print(f"RESULT skipped, because {reason}: {name}")
            elif DISRUPTIVE in name:
                print(f"RESULT left out, because {WHY_NOT_DISRUPTIVE}: {name}")
        print(f"RESULT {passed} storage tests of Kubernetes have passed")
        t.assertGreater(passed, 0)

    with subtest("nothing is left of the volumes"):
        nas.wait_until_succeeds(
            "docker exec ugreen-csi-agent ugreen-csi agent volumes | grep 'There are no volumes'",
            timeout=SOON,
        )
        for node in cluster_nodes():
            node.fail(
                "grep ' /dev/nvme' /proc/self/mountinfo",
                "ls /sys/class/nvme/*/subsysnqn",
            )
