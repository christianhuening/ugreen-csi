# After a restart of the NAS, the agent's first answer to `Attach` gets lost. The attacher asks again only as long as
# the driver does not report the volume as attached, so without the driver's rule of three it would stay dead.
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

    # Everything that the agent sends arrives one second later. As soon as the volume is attached again, nothing arrives
    # any more, also not what is on its way.
    LOSE_ANSWER = """
    set -e
    tc qdisc add dev eth1 root handle 1: prio
    tc qdisc add dev eth1 parent 1:3 handle 30: netem delay 1s
    tc filter add dev eth1 parent 1: protocol ip prio 1 u32 match ip sport 7420 0xffff flowid 1:3
    nft 'add table inet test; add chain inet test output { type filter hook output priority 0; }'
    until grep --quiet '"attached"' $1 && grep --quiet '"last_generation": 2' $1; do sleep 0.01; done
    nft add rule inet test output tcp sport 7420 drop
    tc qdisc delete dev eth1 root
    """


    with explained():
        database = Database("database")
        with subtest("a database writes to a volume of the NAS"):
            install()
            database.create()
            database.wait_until_created()
            database.start_writing()

        with subtest("the first answer to Attach after a restart of the NAS gets lost"):
            recovery = Recovery([database])
            # So that the attacher does not come before everything is prepared.
            node1.succeed(
                "nft 'add table inet test; add chain inet test forward { type filter hook forward priority -10; }'",
                f"nft add rule inet test forward ip daddr {NAS_ADDRESS} tcp dport 7420 drop",
            )
            nas.crash()
            nas.start()
            nas_answered_at = wait_until_nas_answers()
            record = f"{DIRECTORY}/volumes/{database.volume}/volume.json"
            nas.succeed(
                f"systemd-run --unit=lose-answer --property=RemainAfterExit=yes --setenv=PATH=\"$PATH\""
                f" bash -c {shlex.quote(LOSE_ANSWER)} lose-answer {record}",
            )
            nas.wait_until_succeeds("nft list chain inet test output", timeout=SOON)
            node1.succeed("nft delete table inet test")
            wait_for_failed_call("ControllerPublishVolume")
            nas.succeed("[ $(systemctl show --property=SubState --value lose-answer) = exited ]")
            # The agent believes that it has answered.
            t.assertEqual(volume_record(database.volume)["state"]["attached"]["answers"], 1)
            nas.succeed("nft delete table inet test")

        with subtest("the volume comes back all the same"):
            recovery.wait(nas_answered_at)
            database.wait_for_more_rows()
            database.check_nothing_is_lost()
            t.assertEqual(volume_record(database.volume)["last_generation"], 2)
            # The disk was dead for so long that the kubelet has met it.
            t.assertIn("Unavailable", check_answers_to_kubelet())
  '';
}
