# csi-sanity, the test suite for CSI drivers of the Kubernetes project, against the whole driver: agent, controller and
# node plugin run in one machine, which connects to the volumes over its own address.
{ machines, self, ... }:

let
  agent = import ../vm/agent.nix { inherit self; };
  driver = import ../vm/driver.nix { inherit self; };
in
{
  nodes.nas =
    { pkgs, ... }:
    {
      imports = [
        machines.nas
        agent.nas
        agent.node
        driver.node
      ];
      boot.kernelModules = [ "nvme_tcp" ];
      environment.systemPackages = [ (pkgs.callPackage ../csi-sanity.nix { }) ];
    };

  testScript = ''
    client = nas  # The NAS is its own node.
    ${driver.functions}

    # What csi-sanity says when it skips a test, and the capability that the test needs.
    NEEDED_CAPABILITY = {
        "ControllerGetVolumeHealth not supported": "GET_VOLUME_HEALTH",
        "ControllerListVolumeHealth not supported": "LIST_VOLUME_HEALTH",
        "ControllerModifyVolume not supported": "MODIFY_VOLUME",
        "ControllerPublishVolume.readonly field not supported": "PUBLISH_READONLY",
        "CreateSnapshot not supported": "CREATE_DELETE_SNAPSHOT",
        "DeleteSnapshot not supported": "CREATE_DELETE_SNAPSHOT",
        "GetCapacity not supported": "GET_CAPACITY",
        "GetSnapshot not supported": "GET_SNAPSHOT",
        "GroupControllerService not supported": "GROUP_CONTROLLER_SERVICE",
        "ListSnapshots not supported": "LIST_SNAPSHOTS",
        "Modify Volume not supported": "MODIFY_VOLUME",
        "Modify volume not supported": "MODIFY_VOLUME",
        "NodeGetStorageHealth not supported": "GET_STORAGE_HEALTH",
        "NodeGetVolumeHealth not supported": "GET_VOLUME_HEALTH",
        "SNAPSHOT_ACCESSIBILITY_CONSTRAINTS not supported": "SNAPSHOT_ACCESSIBILITY_CONSTRAINTS",
        "Snapshot not supported": "CREATE_DELETE_SNAPSHOT",
        "Volume Cloning not supported": "CLONE_VOLUME",
    }
    # Tests that are skipped for another reason.
    NODE_DOES_NOT_EXIST = "ControllerPublishVolume should fail when the node does not exist"
    OTHER_REASONS = {
        NODE_DOES_NOT_EXIST: "the driver has no access to the Kubernetes API, so it cannot know which nodes exist",
        "ControllerPublishVolume should fail when publishing more volumes than the node max attach limit": (
            "csi-sanity runs it only on demand, and the driver does not count: the scheduler of Kubernetes keeps to the"
            " limit that the node plugin reports"
        ),
        "ListVolumes pagination should detect volumes added between pages and accept tokens when the last volume from a"
        " page is deleted": "csi-sanity itself has switched it off",
    }


    def declared_capabilities() -> set[str]:
        """The names of all capabilities that the driver declares, of controller, node plugin and the plugin as a whole."""
        answers = [
            call_controller("ControllerGetCapabilities", {}),
            call_csi(nas, "Node/NodeGetCapabilities", {}),
            call_csi(nas, "Identity/GetPluginCapabilities", {}),
        ]
        return {
            kind["type"]
            for answer in answers
            for capability in answer["capabilities"]
            for kind in capability.values()
        }


    set_up(NAS_ADDRESS)
    nas.succeed(f"ugreen-csi agent init --directory {DIRECTORY} --storage-address {NAS_ADDRESS} --client {NAS_ADDRESS}")
    wait_until_ready()
    bring_secret_to_client()
    start_driver()

    with subtest("csi-sanity passes"):
        nas.succeed(
            "csi-sanity"
            f" --csi.controllerendpoint=unix:{CONTROLLER_SOCKET} --csi.endpoint=unix:{CSI_SOCKET}"
            f" --csi.mountdir={KUBELET}/sanity-pods --csi.stagingdir={KUBELET}/sanity-staging"
            f" --csi.testvolumesize={64 * MEBIBYTE} --csi.testvolumeexpandsize={96 * MEBIBYTE}"
            f" --ginkgo.no-color --ginkgo.json-report=/tmp/report.json --ginkgo.skip='{NODE_DOES_NOT_EXIST}' >&2",
            timeout=timedelta(minutes=5),
        )

    with subtest("only tests that the driver cannot pass are skipped"):
        [suite] = json.loads(nas.succeed("cat /tmp/report.json"))
        tests: dict[str, list[tuple[str, str]]] = {}
        for test in suite["SpecReports"]:
            if test["LeafNodeType"] == "It":
                name = " ".join([*(test["ContainerHierarchyTexts"] or []), test["LeafNodeText"]])
                reason = test.get("Failure", {}).get("Message", "")
                tests.setdefault(test["State"], []).append((name, reason))
        log.info(f"csi-sanity: { {state: len(names) for state, names in tests.items()} }")
        t.assertEqual(set(tests), {"passed", "skipped", "pending"})
        t.assertGreater(len(tests["passed"]), 50)
        capabilities = declared_capabilities()
        others_left = set(OTHER_REASONS)
        for name, reason in sorted(tests["skipped"] + tests["pending"]):
            [*other] = [text for text in others_left if name.endswith(text)]
            if other:
                others_left -= set(other)
                log.info(f"skipped: {name}: {OTHER_REASONS[other[0]]}")
            else:
                t.assertIn(reason, NEEDED_CAPABILITY, name)
                t.assertNotIn(NEEDED_CAPABILITY[reason], capabilities, name)
                log.info(f"skipped: {name}: {NEEDED_CAPABILITY[reason]} is not declared")
        t.assertEqual(others_left, set())

    with subtest("nothing is left of the volumes"):
        t.assertEqual(nas.succeed("ugreen-csi agent volumes"), "There are no volumes.\n")
        t.assertEqual(exports(), [])
        nas.fail("ls /dev/nvme*n*", f"grep {KUBELET} /proc/self/mountinfo")

    with subtest("the kernel reported no problem"):
        t.assertEqual(kernel_problems(), "")
  '';
}
