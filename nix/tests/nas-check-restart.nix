# What scripts/nas-check.sh leaves on purpose for a restart of the NAS, and what it finds afterwards.
{ machines, ... }:

import ../vm/nas-check.nix {
  inherit machines;
  subtests = ''
    with subtest("a kept export stays behind the firewall table"):
        start_export("--keep")
        wait_for_line(WAITING)
        connect_and_copy()
        press_enter()
        exit_code, _ = end_of_export()
        t.assertEqual(exit_code, 0)
        for restart in ["true", "systemctl restart docker.service"]:
            nas.succeed(restart, f"{NFT} delete table {TABLE}")
            nas.wait_until_succeeds(f"{NFT} list table {TABLE}", timeout=30)
            secondClient.fail(printed_command("nvme connect"))
            read_disk()
        t.assertEqual(nas.succeed("docker logs ugreen-csi-nas-check").count("It is in place again"), 2)
        # Without a working nft the table cannot come back, so the port has to close.
        nas.succeed(
            "docker exec ugreen-csi-nas-check sh -c 'mount --bind /bin/busybox $(command -v nft)'",
            f"{NFT} delete table {TABLE}",
        )
        # 1144 is 4420, and 0A is a socket that waits for connections.
        nas.wait_until_fails("grep ':1144 00000000:0000 0A' /proc/net/tcp", timeout=30)
        t.assertIn("so the TCP port was closed", nas.succeed("docker logs ugreen-csi-nas-check"))
        t.assertIn("PASS  cleanup: nothing of this test is left", nas.succeed("nas-check cleanup"))
        client.execute("nvme disconnect-all")
        # Docker has written its firewall rules again, in another order.
        t.assertEqual(nas_state() | {"firewall": ""}, clean_state | {"firewall": ""})
        nas.fail(f"{NFT} list table {TABLE}")
        clean_state = nas_state()

    with subtest("after a restart of the NAS the export is gone and the file is intact"):
        start_export("--keep")
        wait_for_line(WAITING)
        connect_and_copy()
        press_enter()
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 0)
        t.assertIn("The export stays in place", log)
        read_disk()
        exit_code, output = nas.execute("nas-check after-reboot 2>&1")
        t.assertEqual(exit_code, 2)
        t.assertIn("has not been restarted", output)

        # The client is still connected.
        nas.shutdown()
        nas.start()
        nas.wait_for_unit("multi-user.target")
        output = nas.succeed("nas-check after-reboot")
        nas.log(output)
        for line in [
            "PASS  container: Docker started it again",
            "PASS  modules: not loaded",
            "PASS  export: gone",
            "PASS  firewall table: gone",
            "PASS  test file: intact",
            # The export kept the volume in use.
            "WARN  file system journal: recovered at the start",
            "      RAID: this NAS has no array",
            "0 FAIL",
        ]:
            t.assertIn(line, output)

        # The kernel's messages show an array that was not stopped cleanly, even when it is idle again.
        nas.succeed(f"cat > /run/mdstat <<'END'\n{idle}\nEND")
        for messages, result in [
            ([], "WARN  RAID since the start: cannot be checked"),
            (["md/raid:md1: raid level 5 active with 3 out of 3 devices"], "PASS  RAID since the start: "),
            (
                ["md/raid:md1: not clean -- starting background reconstruction", "md: resync of RAID array md1"],
                "WARN  RAID since the start: md/raid:md1: not clean -- starting background reconstruction; "
                "md: resync of RAID array md1\n",
            ),
        ]:
            for message in messages:
                nas.succeed(f"echo '<6>{message}' > /dev/kmsg")
            output = nas.succeed("NAS_CHECK_RAID_STATUS_FILE=/run/mdstat nas-check after-reboot")
            t.assertIn("PASS  RAID: all arrays are complete and idle", output)
            t.assertIn(result, output)

        # It would notice damage, both to what the script wrote and to what the second machine wrote.
        for offset in [0, 512 * 1024**2]:
            byte = f"bs=1 count=1 conv=notrunc if={DIRECTORY}/data.img of=/run/byte skip={offset}"
            back = f"bs=1 count=1 conv=notrunc of={DIRECTORY}/data.img if=/run/byte seek={offset}"
            flipped = f"bs=1 count=1 conv=notrunc of={DIRECTORY}/data.img if=/run/flipped seek={offset}"
            nas.succeed(f"dd {byte}", "tr '\\000-\\377' '\\001-\\377\\000' < /run/byte > /run/flipped")
            nas.succeed(f"dd {flipped}")
            t.assertIn("FAIL  test file", nas.fail("nas-check after-reboot"))
            nas.succeed(f"dd {back}")
        # Without a working nft, nobody can say that the table is gone.
        nas.succeed("docker exec ugreen-csi-nas-check sh -c 'mount --bind /bin/busybox $(command -v nft)'")
        t.assertIn("WARN  firewall table: cannot be checked", nas.succeed("nas-check after-reboot"))

        # This time there is no export, so the volume is unmounted cleanly.
        nas.shutdown()
        nas.start()
        nas.wait_for_unit("multi-user.target")
        output = nas.succeed("nas-check after-reboot")
        t.assertIn("PASS  file system journal: /volume1 was mounted, and the log mentions no recovery", output)

        nas.succeed("nas-check cleanup")
        nas.fail(f"test -e {DIRECTORY}")
        nas.fail("docker container inspect ugreen-csi-nas-check")
        t.assertIn("precious", nas.succeed("cat /volume1/other/file"))
        t.assertIn("PASS  earlier run: nothing left", nas.succeed("nas-check"))
  '';
}
