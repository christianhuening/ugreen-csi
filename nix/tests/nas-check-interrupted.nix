# Whoever stops scripts/nas-check.sh, or loses the connection to the NAS, leaves nothing behind.
{ machines, ... }:

import ../vm/nas-check.nix {
  inherit machines;
  subtests = ''
    with subtest("whoever stops the script at any point finds nothing left"):
        for line in [
            "Checking",
            "Creating",
            "Starting the container",
            "PASS  container",
            "PASS  loading modules",
            "PASS  firewall table",
            WAITING,
        ]:
            start_export()
            send_signal("INT", at=line)
            exit_code, log = end_of_export()
            t.assertEqual(exit_code, 130)
            if line != "Checking":
                t.assertIn("PASS  cleanup", log)
            t.assertEqual(nas_state(), clean_state, f"stopped at: {line}")

        # Ctrl-C also stops the program that shows and stores the output.
        start_export(output="2>&1 | tee /run/export.log")
        send_signal("INT", at=WAITING)
        end_of_export()
        t.assertEqual(nas_state(), clean_state)

        # Ctrl-C again, while the script removes everything.
        start_export()
        send_signal("INT", at=WAITING)
        send_signal("INT", at="Removing everything")
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 130)
        t.assertIn("Interrupted. Something is left", log)
        nas.succeed("nas-check cleanup")
        t.assertEqual(nas_state(), clean_state)

        # The script waits for Enter for 5 seconds at a time. The end of that time must not cut the cleanup short.
        start_export()
        send_signal("HUP", at=WAITING, seconds_later=4)
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 129)
        t.assertIn("PASS  cleanup", log)
        t.assertEqual(nas_state(), clean_state)

        # A lost terminal causes several signals. None of them may stop the cleanup, whenever it arrives.
        start_export()
        send_signal("HUP", at=WAITING, times=1000)
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 129)
        t.assertEqual(nas_state(), clean_state)

        # The terminal disappears while the second machine is connected.
        start_export()
        wait_for_line(WAITING)
        connect_and_copy()
        send_signal("HUP", at=WAITING)
        exit_code, _ = end_of_export()
        t.assertEqual(exit_code, 129)
        t.assertEqual(nas_state(), clean_state)
        client.execute("nvme disconnect-all")

    with subtest("a lost connection leaves nothing behind"):
        own_terminal, shared_terminal = "sudo", "sudo env"
        for sudo, is_shared in [(own_terminal, False), (shared_terminal, True)]:
            terminals = nas.succeed(f"script --quiet --return --command 'tty; {sudo} tty' /dev/null").split()
            t.assertEqual(len(terminals), 2, terminals)
            t.assertEqual(terminals[0] == terminals[1], is_shared, f"{sudo}: {terminals}")

        # The end of the input and one or more signals arrive in any order, so try several times.
        options = f"--yes --client 192.0.2.11 --image {image}"
        for attempt in range(2):
            for sudo in [own_terminal, shared_terminal]:
                for output in ["", " 2>&1 | tee -i /run/export.log"]:
                    nas.succeed(f"timeout 120 lose-terminal '{sudo} bash {script} export {options}{output}'")
                    nas.wait_until_fails("pgrep --full '[n]as-check export'", timeout=60)
                    t.assertEqual(nas_state(), clean_state, f"attempt {attempt}, {sudo}, output: {output}")

        # sudo 1.9.17 sometimes outlives the connection and tells the script nothing. Here the shell above the script
        # vanishes: there is no signal, and the input stays open.
        for line in ["Creating", WAITING]:
            start_export(start=": && nas-check", output=">/run/export.log 2>&1; exit")
            wait_for_line(line)
            nas.succeed("systemctl kill --kill-whom=main --signal=KILL export")
            nas.wait_until_fails("pgrep --full '[n]as-check export'", timeout=60)
            printed = nas.succeed("cat /run/export.log")
            nas.succeed("systemctl stop export")
            t.assertIn("The session that started this test has ended", printed)
            t.assertIn("PASS  cleanup", printed)
            t.assertEqual(nas_state(), clean_state, f"shell killed at: {line}")

    with subtest("cleanup removes what a killed run left, also without its container"):
        start_export()
        wait_for_line(WAITING)
        connect_and_copy()
        send_signal("KILL", at=WAITING)
        end_of_export()
        nas.succeed("docker container rm --force ugreen-csi-nas-check")
        # The kernel serves the file without the container.
        read_disk()
        t.assertIn("FAIL  earlier run: something is left", nas.fail("nas-check"))
        t.assertIn(
            "Not started, and nothing was changed",
            nas.fail(f"nas-check export --yes --client 192.0.2.11 --image {image}"),
        )
        read_disk()

        nas.log(nas.succeed("nas-check cleanup"))
        t.assertEqual(nas_state(), clean_state)
        nas.succeed("nas-check cleanup")
        t.assertEqual(nas_state(), clean_state)
        client.execute("nvme disconnect-all")
  '';
}
