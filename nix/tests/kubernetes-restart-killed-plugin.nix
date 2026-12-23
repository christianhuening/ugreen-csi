# The node plugin is killed in the middle of a repair, again and again, while the database's container restarts. Every
# container finds a mount in the pod's directory, and in the end the volume comes back. nix/tests/failures-steps.nix
# stops the plugin right before each single step. Here it is the real container under a real kubelet.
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
in
{
  nodes = {
    nas = kubernetes.nas;
    node1.imports = [
      kubernetes.server
      kubernetes.postgres
      kubernetes.shortBackOff
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}

    # Kills the node plugin at the moment at which the first argument is true for the first time.
    KILL_PLUGIN = """
    while true; do
      for plugin in $(pgrep --full '^/bin/ugreen-csi node '); do
        if eval "$1"; then
          kill -KILL $plugin
          while [ -e /proc/$plugin ]; do sleep 0.01; done
          exit
        fi
      done
      sleep 0.01
    done
    """


    def kill_plugin_when(condition: str) -> None:
        node1.succeed(
            f"bash -c {shlex.quote(KILL_PLUGIN)} kill-plugin {shlex.quote(condition)}",
            timeout=timedelta(minutes=4),
        )


    with explained():
        database = Database("database")
        with subtest("a database writes to a volume of the NAS"):
            install()
            database.create()
            database.wait_until_created()
            database.start_writing()

        with subtest("the plugin is killed during the repair until a container has started meanwhile"):
            recovery = Recovery([database])
            # Makes the repair take some seconds.
            node1.succeed("tc qdisc add dev eth1 root netem delay 100ms")
            nas.crash()
            nas.start()
            nas_answered_at = wait_until_nas_answers()
            kill_plugin_when("grep --quiet ':2:[0-9a-f]*$' /sys/class/nvme/*/subsysnqn 2> /dev/null")
            restarts = database.state()[1]
            kills = 1
            # The check of the file system comes before the new mount. A repair that got further would not check again.
            while kills < 2 or database.state()[1] == restarts:
                kill_plugin_when("pgrep --parent $plugin --exact e2fsck")
                kills += 1
            print(f"RESULT the plugin was killed {kills} times in the middle of a repair")

        with subtest("the volume comes back all the same"):
            node1.succeed("tc qdisc delete dev eth1 root")
            recovery.wait(nas_answered_at)
            database.wait_for_more_rows()
            database.check_nothing_is_lost()
            # The connection that the killed plugins have left behind is used, and there is no other one.
            t.assertEqual(node1.succeed("cat /sys/class/nvme/*/subsysnqn").count("\n"), 1)
            check_answers_to_kubelet()
  '';
}
