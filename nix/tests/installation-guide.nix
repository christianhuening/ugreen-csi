# Whoever follows docs/installation.md from the first to the last command gets what it promises: a running driver, a
# PostgreSQL on a volume of the NAS with everything from an old one, which survives a restart of the NAS, and a clean end.
{
  lib,
  pkgs,
  machines,
  self,
  ...
}:

let
  kubernetes = import ../vm/kubernetes.nix {
    inherit
      lib
      pkgs
      machines
      self
      ;
  };
  guide = import ../vm/guide.nix { inherit lib pkgs self; };
in
{
  nodes = {
    nas.imports = [
      kubernetes.nas
      guide.nas
    ];
    node1.imports = [
      kubernetes.server
      kubernetes.postgres
      guide.node
      guide.workstation
    ];
    node2.imports = [
      kubernetes.worker
      guide.node
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}
    ${builtins.readFile ../vm/guide.py}

    with open("${../../docs/installation.md}") as document:
        guide = Guide(document.read(), left_out=OTHER_WAYS)


    def node_plugins() -> list[str]:
        """The nodes that have a pod of the node plugin."""
        pods = json.loads(kubectl(f"--namespace {NAMESPACE} get pods --output json"))["items"]
        return sorted(pod["spec"]["nodeName"] for pod in pods if "-node-" in pod["metadata"]["name"])


    def program(user: str, database: str, password: str) -> Database:
        """A program in the cluster that uses the new database over the network."""
        address = get("service/postgres", "postgres")["spec"]["clusterIP"]
        client = Database("postgres")
        client.environment = (
            f"PGHOST={address} PGUSER={user} PGDATABASE={database} PGPASSWORD={shlex.quote(password)} PGCONNECT_TIMEOUT=2"
        )
        return client


    with explained():
        old = prepare(guide)
        old_content = content(old.sql, ["shop", "library"])
        old_users = old.users()
        old.check_programs_can_log_in()
        old_container = nas.succeed("docker inspect --format '{{.Id}} {{.Created}}' old-postgres")

        with subtest("step 3: the nodes are prepared"):
            [output] = guide.follow("node-overview")
            nodes = columns(output)
            t.assertEqual([node["INTERNAL-IP"] for node in nodes], ["192.0.2.11", "192.0.2.12"])
            for node in nodes:
                t.assertRegex(node["VERSION"], r"^v1\.37\.")
                t.assertRegex(node["KERNEL-VERSION"], r"^(6\.[1-9][0-9]|[7-9])\.")
            t.assertEqual(guide.follow("node-kernel"), ["Y\n", "Y\n"])
            guide.follow("node-start")
            for node in cluster_nodes():
                # What systemd does with the file at the next start.
                node.succeed("modprobe --remove nvme_tcp")
                node.succeed("$(systemctl cat systemd-modules-load | sed --quiet 's/^ExecStart=//p') /etc/modules-load.d/ugreen-csi.conf")
                node.succeed("test -d /sys/module/nvme_tcp")
            guide.follow("node-kubelet")

        with subtest("step 4: the agent runs on the NAS"):
            guide.follow("nas-volume")
            [output] = guide.follow("agent-init")
            for file in ["agent.toml", "kubernetes-secret.yaml"]:
                t.assertIn(f"{DIRECTORY}/{file}", output)
            guide.follow("compose-download")
            guide.follow("compose-version")
            guide.follow("agent-start")
            start = time.monotonic()
            [output] = guide.follow("agent-status")
            print(f"RESULT the agent answers {time.monotonic() - start:.0f} s after its start")
            t.assertEqual(without_numbers(output), without_numbers(guide.blocks["agent-status"].example))

        with subtest("step 5: the cluster has its access, and no copy of it is left"):
            guide.follow("secret-copy")
            guide.follow("secret-apply")
            nas.fail("test -e /home/admin/kubernetes-secret.yaml")
            node1.fail("test -e /home/owner/kubernetes-secret.yaml")

        with subtest("step 6: the driver runs in the cluster"):
            guide.follow("chart-install")
            [output] = guide.follow("chart-ready")
            t.assertEqual(len(re.findall(r"^ugreen-csi-controller-\S+ +5/5 ", output, re.MULTILINE)), 1)
            t.assertEqual(len(re.findall(r"^ugreen-csi-node-\S+ +3/3 ", output, re.MULTILINE)), 2)
            t.assertEqual(node_plugins(), ["node1", "node2"])

        with subtest("step 6: a node can be left out"):
            values = guide.file_after("Write this into a file `my-values.yaml`")
            node1.succeed(f"printf %s {shlex.quote(values)} > /home/owner/my-values.yaml")
            guide.follow("chart-leave-out")
            wait_for_driver()
            t.assertEqual(node_plugins(), ["node1"])

        with subtest("step 7: the first volume works, keeps its data and can be removed"):
            guide.follow("first-volume")
            [output] = guide.follow("first-volume-write")
            written, table = output.split("\n", 1)
            t.assertRegex(written, r"^\S+ \S+ +[0-9]+ [0-9:]+ UTC [0-9]{4}$")
            [disk] = columns(table.replace("Mounted on", "Mounted"))
            t.assertRegex(disk["Size"], r"^9[0-9]{2}\.[0-9]M$")
            [output] = guide.follow("first-volume-list")
            t.assertEqual(without_numbers(output), without_numbers(guide.blocks["first-volume-list"].example))
            [output] = guide.follow("first-volume-again")
            t.assertEqual(output.splitlines()[-1], written)
            [output] = guide.follow("first-volume-remove")
            t.assertEqual(output.count("deleted"), 3)
            guide.follow("first-volume-delete")
            t.assertEqual(nas.succeed(f"ls {DIRECTORY}/volumes"), "")

        with subtest("step 8: PostgreSQL runs on a volume of the NAS"):
            guide.follow("postgres-download")
            [output] = guide.follow("postgres-password")
            [password] = re.findall(r'^  password: "([0-9a-f]{48})"\n$', output)
            guide.follow("postgres-start")
            administrator = program("postgres", "postgres", password)
            # A new Service reaches its pod a moment after the pod is ready.
            node1.wait_until_succeeds(f"{administrator.environment} psql --command='SELECT 1'", timeout=SOON)

        with subtest("step 9: the old database moves into it"):
            # This one has a user with an old password.
            [output] = guide.follow("move-look", unusual=("(0 rows)",))
            for expected in ["PostgreSQL 17.", " shop ", " library ", "(1 row)"]:
                t.assertIn(expected, output)
            t.assertEqual(guide.follow("move-dump"), ["1\n"])
            [rows] = guide.follow("move-count-old")
            t.assertEqual(
                rows.splitlines(),
                [
                    "database library",
                    "Old & new.Reader's \"books\"|2",
                    "database postgres",
                    "database shop",
                    "public.entries|5002",
                ],
            )
            [output] = guide.follow("move-restore")
            # The warning and its two more lines for the one user.
            t.assertEqual(len(output.splitlines()), 3)
            t.assertEqual(content(new_sql, ["shop", "library"]), old_content)
            # Also the administrator has the old password now.
            t.assertEqual(program("postgres", "postgres", OLD_ADMINISTRATOR_PASSWORD).sql("SELECT 1"), "1")

            t.assertIn("password authentication failed", guide.log_in("shop", SHOP_PASSWORD)[1])
            guide.follow("move-old-passwords", answers=(SHOP_PASSWORD, SHOP_PASSWORD))
            t.assertEqual(guide.follow("move-compare"), ["Every table has all of its rows.\n"])
            [output] = guide.follow("move-login", answers=(SHOP_PASSWORD,))
            t.assertRegex(output, r"(?m)^ shop\s*$")
            # A user with a newer password can use it at once.
            status, output = guide.log_in("library", LIBRARY_PASSWORD)
            t.assertEqual(status, 0, output)
            t.assertRegex(output, r"(?m)^ library\s*$")

            [output] = guide.follow("move-stop")
            t.assertEqual(output.split(), ["unless-stopped", "old-postgres", "old-postgres"])

        # Step 7 describes this test for the database of step 8.
        with subtest("the database comes back by itself after a restart of the NAS"):
            # A program of the old database, with its old password.
            shop = program("shop", "shop", SHOP_PASSWORD)
            t.assertTrue(shop.answers())
            recovery = Recovery([shop])
            nas.shutdown()
            nas.start()
            recovery.wait(wait_until_nas_answers())
            t.assertEqual(content(new_sql, ["shop", "library"]), old_content)
            guide.run("agent-status")
            guide.run("move-compare")
            # The sequence goes on where the old one has ended.
            t.assertEqual(shop.sql("INSERT INTO entries (name) VALUES ('new') RETURNING id").split()[0], "5003")
            t.assertEqual(nas.succeed("docker inspect --format '{{.State.Status}}' old-postgres"), "exited\n")

        with subtest("step 9: the old container has everything that it had, and can be used again"):
            guide.follow("move-back")
            nas.wait_until_succeeds("docker exec old-postgres pg_isready --host=127.0.0.1", timeout=SOON)
            t.assertEqual(content(old.sql, ["shop", "library"]), old_content)
            t.assertEqual(old.users(), old_users)
            old.check_programs_can_log_in()
            t.assertEqual(nas.succeed("docker inspect --format '{{.Id}} {{.Created}}' old-postgres"), old_container)

        with subtest("step 10: everything can be removed"):
            [output] = guide.follow("uninstall-policy")
            t.assertEqual([volume["RECLAIM POLICY"] for volume in columns(output)], ["Retain"])
            guide.follow("uninstall-workloads")
            guide.follow("uninstall-volumes")
            # Nothing is left to do for the driver.
            t.assertRegex(agent("volumes"), "  detached\n$")
            guide.follow("uninstall-chart")
            objects = kubectl("get csidrivers,storageclasses,clusterroles,clusterrolebindings,persistentvolumes 2>&1")
            t.assertNotIn("ugreen", objects)
            guide.follow("uninstall-node")
            guide.follow("uninstall-agent")
            nas.fail("docker inspect ugreen-csi-agent")
            nas.succeed(f"test -s {DIRECTORY}/volumes/*/data.img")
            guide.follow("uninstall-data")
            t.assertEqual(nas.succeed("ls /volume1"), "lost+found\n")
            for node in cluster_nodes():
                node.succeed("nft delete table inet ugreen_csi_node")
            t.assertTrue(host_reaches(node1, 4420))
            nas.succeed("nft list table inet ugreen_csi_agent")
        guide.finish()
  '';
}
