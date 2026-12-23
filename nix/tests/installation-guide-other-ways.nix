# What docs/installation.md says for the case that something is different than in the test `installation-guide`: a
# database has lost a part of its configuration, the move of all databases or of a single one fails, and one database
# moves after the other. Then the driver is removed without the data, and a new installation uses the volumes again.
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
    # One node is enough, because no pod has to move.
    node1.imports = [
      kubernetes.server
      kubernetes.postgres
      guide.node
      guide.workstation
    ];
  };

  testScript = ''
    import textwrap

    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}
    ${builtins.readFile ../vm/guide.py}

    # All of these are in the test `installation-guide`, and nothing here depends on them.
    NOT_NEEDED = [
        "node-overview", "node-kubelet", "nas-volume", "chart-leave-out",
        "first-volume", "first-volume-write", "first-volume-list", "first-volume-again", "first-volume-remove",
        "first-volume-delete",
        "move-look", "move-old-passwords", "move-compare", "move-login", "move-stop", "move-back",
        "uninstall-data",
    ]

    # Steps 5 and 6.
    INTO_THE_CLUSTER = ["secret-copy", "secret-apply", "chart-install", "chart-ready"]

    with open("${../../docs/installation.md}") as document:
        guide = Guide(document.read(), left_out=NOT_NEEDED)
    with open("${../../docs/operations.md}") as document:
        [volume_of_new_cluster] = re.findall(
            r"```yaml\n(\s*apiVersion: v1\n\s*kind: PersistentVolume\n.*?)```", document.read(), re.DOTALL
        )


    def use_again(volume: str, namespace: str) -> None:
        """Follows "Use the volumes in a new cluster" in docs/operations.md from its step 4, for one database."""
        manifest = textwrap.dedent(volume_of_new_cluster)
        for printed, real in {
            "c49f7492-b056-5a64-bf87-0008eb674168": volume,
            "name: postgres-data": f"name: {namespace}-data",
            "namespace: postgres": f"namespace: {namespace}",
        }.items():
            t.assertEqual(manifest.count(printed), 1)
            manifest = manifest.replace(printed, real)
        apply(manifest)
        kubectl(f"create namespace {namespace}")
        database = node1.succeed("cat /home/owner/my-postgres.yaml")
        [only_claim] = [part for part in database.split("\n---\n") if "kind: PersistentVolumeClaim" in part]
        apply(only_claim, namespace)
        kubectl(
            f"--namespace {namespace} wait persistentvolumeclaim/postgres --for=jsonpath='{{.status.phase}}'=Bound"
            " --timeout=50s"
        )
        t.assertEqual(volume_of("postgres", namespace), volume)
        apply(database, namespace)


    with explained():
        old = prepare(guide)

        with subtest("steps 3 to 8: the driver and an empty database run"):
            for name in ["node-kernel", "node-start", "agent-init", "compose-download", "compose-version", "agent-start"]:
                guide.follow(name)
            guide.follow("agent-status")
            for name in INTO_THE_CLUSTER:
                guide.follow(name)
            guide.follow("postgres-download")
            [output] = guide.follow("postgres-password")
            [password] = re.findall('"([0-9a-f]+)"', output)
            guide.follow("postgres-start")

        with subtest("step 8: a database that has lost a part of its configuration can be created again"):
            t.assertEqual(guide.log_in("postgres", password)[0], 0)
            # The image writes this line last, and a crash of the NAS can take it away.
            status, output = in_pod(
                "postgres-0", "sed --in-place '/^host all all all /d' $PGDATA/pg_hba.conf", "postgres"
            )
            t.assertEqual(status, 0, output)
            new_sql("postgres", "SELECT pg_reload_conf()")
            status, output = guide.log_in("postgres", password)
            t.assertNotEqual(status, 0)
            t.assertIn("no pg_hba.conf entry", output)
            sentence = "refuses every login over the network with `no pg_hba.conf entry`"
            t.assertIn(sentence, " ".join(guide.document.split()))
            # Kubernetes sees nothing of it.
            t.assertTrue(pod_state("postgres-0", "postgres")[2])
            # The comments of the example say what to do, and so does the guide's block `move-again`, which comes below.
            broken = volume_of("postgres", "postgres")
            _, _, comments = node1.succeed("cat /home/owner/my-postgres.yaml").partition("no pg_hba.conf entry")
            commands = re.findall("^#      (.+)$", comments, re.MULTILINE)
            t.assertEqual(len(commands), 2)
            status, output = run_block(Block("example", "workstation", "\n".join(commands), "", ""), node1)
            t.assertEqual(status, 0, output)
            kubectl("--namespace postgres rollout status statefulset/postgres --timeout=300s", timeout=START)
            t.assertNotEqual(volume_of("postgres", "postgres"), broken)
            status, output = guide.log_in("postgres", password)
            t.assertEqual(status, 0, output)

        with subtest("step 9: when the move fails, it stops at the error"):
            new_sql("postgres", "CREATE TABLE rehearsal AS SELECT generate_series(1, 1000) AS number")
            # The old database has a user with this name too.
            new_sql("postgres", "CREATE ROLE shop")
            guide.follow("move-dump")
            guide.follow("move-count-old")
            output = guide.follow_to_error("move-restore", patience=timedelta(seconds=30))
            t.assertIn('ERROR:  role "shop" already exists', output)
            t.assertEqual(new_sql("postgres", "SELECT count(*) FROM pg_database WHERE datname = 'shop'"), "0")

        with subtest("step 9: then the database can start again, empty and on a new volume"):
            rehearsal = volume_of("postgres", "postgres")
            guide.follow("move-again")
            t.assertEqual(new_sql("postgres", "SELECT count(*) FROM pg_tables WHERE tablename = 'rehearsal'"), "0")
            t.assertNotEqual(volume_of("postgres", "postgres"), rehearsal)
            t.assertEqual(listed_volume(rehearsal)["STATE"], "detached")

        with subtest("step 9: one database moves, and its program begins to use it"):
            for name, machine in [("move-one-dump", nas), ("move-one-user", node1), ("move-one-restore", node1)]:
                status, output = run_block(guide.block_for(name, "library"), machine)
                t.assertEqual(status, 0, output)
            t.assertEqual(content(new_sql, ["library"]), content(old.sql, ["library"]))
            new_sql("library", "INSERT INTO \"Old & new\".\"Reader's \"\"books\"\"\" VALUES ('written after the move')")
            library = content(new_sql, ["library"])
            t.assertIn("written after the move", library["library"])

        with subtest("step 9: when the move of a second database fails, only this one starts again"):
            # `pg_dump` copies the rights of this user, but not the user.
            old.sql("postgres", "CREATE ROLE reader")
            old.sql("shop", "GRANT SELECT ON entries TO reader")
            guide.follow("move-one-dump")
            guide.follow("move-one-user")
            t.assertIn('ERROR:  role "reader" does not exist', guide.follow_to_error("move-one-restore"))
            new_sql("postgres", "CREATE ROLE reader")
            guide.follow("move-one-again")
            t.assertEqual(guide.run("move-one-restore"), [""])
            t.assertEqual(content(new_sql, ["shop"]), content(old.sql, ["shop"]))
            # The guide's other error. It changes nothing, also not in a database that is in use.
            status, output = run_block(guide.block_for("move-one-restore", "library"), node1)
            t.assertNotEqual(status, 0)
            t.assertIn('ERROR:  database "library" already exists', output)
            t.assertEqual(content(new_sql, ["library"]), library)
            # As for one more database of the same user. The error does no harm, as the guide says: the user keeps the
            # password that stands in the guide.
            t.assertIn('ERROR:  role "shop" already exists', guide.run_to_error("move-one-user"))
            for user in ["shop", "library"]:
                status, output = guide.log_in(user, "choose-a-password")
                t.assertEqual(status, 0, output)
                t.assertRegex(output, rf"(?m)^ {user}\s*$")

        with subtest("step 10: everything but the data is removed"):
            [output] = guide.follow("uninstall-policy")
            t.assertEqual([volume["RECLAIM POLICY"] for volume in columns(output)], ["Retain"] * 3)
            # The database uses this one up to the end.
            moved = volume_of("postgres", "postgres")
            t.assertEqual(listed_volume(moved)["STATE"], "attached to node1")
            for name in ["uninstall-workloads", "uninstall-volumes", "uninstall-chart", "uninstall-node", "uninstall-agent"]:
                guide.follow(name)
            guide.finish()

        with subtest("a new installation uses the volumes again, as docs/operations.md describes it"):
            guide.run("agent-start")
            guide.run("agent-status")
            for name in INTO_THE_CLUSTER:
                guide.run(name)
            for volume, namespace in [(moved, "postgres"), (rehearsal, "rehearsal")]:
                listed = listed_volume(volume)
                t.assertEqual((listed["STATE"], listed["SIZE"]), ("detached", "10.0 GiB"))
                use_again(volume, namespace)
            for namespace in ["postgres", "rehearsal"]:
                kubectl(f"--namespace {namespace} rollout status statefulset/postgres --timeout=300s", timeout=START)
            t.assertEqual(content(new_sql, ["shop"]), content(old.sql, ["shop"]))
            t.assertEqual(content(new_sql, ["library"]), library)
            count = "psql --username postgres --tuples-only --no-align --command 'SELECT count(*) FROM rehearsal'"
            t.assertEqual(in_pod("postgres-0", count, "rehearsal"), (0, "1000\n"))
  '';
}
