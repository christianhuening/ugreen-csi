# scripts/nas-check.sh does what docs/nas-check.md promises. See also nas-check-interrupted and nas-check-restart.
{ machines, ... }:

import ../vm/nas-check.nix {
  inherit machines;
  subtests = ''
    with subtest("read-only finds a suitable NAS and changes nothing"):
        show_the_rest = "cat /proc/mounts && stat --format=%y /volume1"
        the_rest = nas.succeed(show_the_rest)
        for command in ["nas-check", "nas-check read-only"]:
            output = nas.succeed(command)
            nas.log(output)
            t.assertIn("0 FAIL", output)
            for subject in [
                "architecture: x86_64",
                "kernel: 6.18.15",
                "module nvmet: available, not loaded",
                "module nvmet_tcp: available, not loaded",
                "configfs: mounted",
                "NVMe target configuration: nothing else",
                "volume /volume1: ext4",
                "write barriers: on",
                "free space:",
                "Docker: ",
                "nftables: loaded",
                "TCP port 4420: free",
                "earlier run: nothing left: no container, no export, no directory on /volume1 /volume2",
            ]:
                t.assertIn(f"PASS  {subject}", output)
        t.assertEqual(nas_state(), clean_state)
        t.assertEqual(nas.succeed(show_the_rest), the_rest)

    with subtest("read-only names what is wrong"):
        nas.succeed(
            "mount -o remount,nobarrier /volume1",
            "systemctl stop docker.service",
            "systemd-run --unit=listener nc -k -l 4420",
        )
        nas.wait_for_open_port(4420)
        exit_code, output = nas.execute("nas-check read-only")
        nas.log(output)
        t.assertEqual(exit_code, 1)
        t.assertIn("FAIL  write barriers: switched off", output)
        t.assertIn("FAIL  Docker: installed but not running", output)
        t.assertIn("FAIL  TCP port 4420: already in use", output)
        t.assertIn("3 FAIL", output)
        t.assertIn("WARN  earlier run: no directory and no export is left, but a container cannot", output)
        # Its socket still listens, so a careless question would have started Docker.
        nas.succeed("systemctl is-active docker.socket")
        nas.fail("systemctl is-active docker.service")
        nas.succeed(
            "mount -o remount,barrier /volume1", "systemctl start docker.service", "systemctl stop listener"
        )
        # Docker has written its firewall rules again, in another order.
        clean_state = nas_state()

    with subtest("read-only judges the UGOS version"):
        nas.succeed("cp --remove-destination $(realpath /etc/os-release) /etc/os-release")
        for version, result in [
            ("1.21.1.0016", "PASS  UGOS version: 1.21.1.0016"),
            ("1.22.0.0003", "PASS  UGOS version: 1.22.0.0003"),
            ("1.9.2.0100", "WARN  UGOS version: 1.9.2.0100. Update"),
        ]:
            nas.succeed(f"echo 'SOME_VERSION=\"{version}\"' > /etc/os-release")
            t.assertIn(result, nas.succeed("nas-check"))

    with subtest("read-only sees arrays that are incomplete or busy"):
        progress = "[=>...................]  resync =  8.5% (332090880/3906886144) finish=310.2min speed=192000K/sec"
        problem = "WARN  RAID: not complete, or busy: "
        for raid_status, result in [
            (idle, "PASS  RAID: all arrays are complete and idle"),
            (idle.replace("[UUU]", f"[UUU]\n      {progress}"), f"{problem}md1: {progress}\n"),
            (idle.replace("[UU]", "[UU]\n      \tresync=PENDING"), f"{problem}md0: resync=PENDING\n"),
            (
                idle.replace("[2/2] [UU]", "[2/1] [U_]"),
                f"{problem}md0: 10476544 blocks super 1.2 [2/1] [U_]\n",
            ),
            (
                idle.replace("md0 : active (auto-read-only) raid1", "md0 : inactive"),
                f"{problem}md0 : inactive sdb1[1] sda1[0]\n",
            ),
            ("Personalities : \nunused devices: <none>", "      RAID: this NAS has no array"),
        ]:
            nas.succeed(f"cat > /run/mdstat <<'END'\n{raid_status}\nEND")
            t.assertIn(result, nas.succeed("NAS_CHECK_RAID_STATUS_FILE=/run/mdstat nas-check"))
        t.assertIn("      RAID: this NAS has no array in /proc/mdstat", nas.succeed("nas-check"))

    with subtest("wrong or missing options change nothing"):
        for options, message in [
            ("export --client 192.0.2.11", "Add --yes"),
            ("export --yes", "--client"),
            ("export --yes --client client", "not an IPv4 address"),
            ("export --yes --client 192.0.2.10", "is this NAS"),
            ("export --yes --client 192.0.2.11 --volume /volume1/other", "--volume"),
            ("after-reboot", "export --keep"),
            ("destroy", "unknown mode"),
        ]:
            exit_code, output = nas.execute(f"nas-check {options} 2>&1")
            t.assertEqual(exit_code, 2, output)
            t.assertIn(message, output)
        t.assertIn("nothing of this test is left", nas.succeed("nas-check cleanup"))
        t.assertEqual(nas_state(), clean_state)

    with subtest("export serves the allowed machine, refuses the other one, and leaves nothing behind"):
        start_export()
        wait_for_line(WAITING)
        connect_and_copy()
        # The same command, only from another address.
        secondClient.succeed("ping -c 1 192.0.2.10")
        secondClient.fail(printed_command("nvme connect"))
        client.succeed(printed_command("nvme disconnect"))
        press_enter()
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 0)
        t.assertIn("PASS  second machine: it read and wrote 64 MiB", log)
        t.assertIn("PASS  firewall table: unchanged", log)
        t.assertRegex(log, r"[1-9]\d* from other addresses, which were dropped")
        t.assertIn("0 FAIL", log)
        t.assertEqual(nas_state(), clean_state)

    with subtest("whoever stops the download finds nothing left"):
        start_export()
        send_signal("INT", at="Pulling fs layer")
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 130)
        t.assertNotIn("PASS  container", log)
        t.assertEqual(nas_state(), clean_state)

    with subtest("cleanup says what stays, and removes it later"):
        start_export()
        wait_for_line(WAITING)
        nas.succeed(f"docker container create --name other {image} true")
        press_enter()
        _, log = end_of_export()
        for output in [log, nas.succeed("nas-check cleanup")]:
            t.assertNotIn("PASS  cleanup", output)
            t.assertIn(f"WARN  cleanup: everything is removed, except:\n      - the image {image}", output)
            nas.succeed(f"docker image inspect {image}")
        nas.succeed("docker container rm other")
        t.assertIn("PASS  cleanup: nothing of this test is left", nas.succeed("nas-check cleanup"))
        t.assertEqual(nas_state(), clean_state)

    # From here on the image is there before the script starts, so it has to stay.
    nas.succeed(f"docker pull {image}")
    clean_state = nas_state()

    with subtest("the port is never open without the firewall table"):
        start_export()
        wait_for_line(WAITING)
        nas.succeed(f"{NFT} delete table {TABLE}")
        wait_for_line("The table is in place again")
        secondClient.fail(printed_command("nvme connect"))
        connect_and_copy()
        press_enter()
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 1)
        t.assertIn("FAIL  firewall table: something removed or changed it", log)
        t.assertIn("PASS  second machine", log)
        t.assertNotIn("PASS  firewall table: unchanged", log)
        t.assertEqual(nas_state(), clean_state)
        client.execute("nvme disconnect-all")

    with subtest("cleanup for the wrong volume changes nothing and names the right one"):
        start_export("--volume /volume2")
        send_signal("KILL", at=WAITING)
        end_of_export()
        left = nas_state()
        wrong_volume = "FAIL  cleanup: nothing was changed, because the test ran on another volume. Run: sudo "
        right_command = f"bash {script} cleanup --volume /volume2"
        t.assertIn(f"{wrong_volume}{right_command}\n", nas.fail("nas-check cleanup"))
        t.assertIn(f"something is left of it. Remove it with: sudo {right_command}\n", nas.fail("nas-check"))
        # Nobody can see the directory while the volume is not mounted. The container and the export still name it.
        nas.succeed("umount --lazy /volume2")
        t.assertIn(f"{wrong_volume}{right_command}\n", nas.fail("nas-check cleanup"))
        t.assertIn("nothing was changed, because /volume2 is not mounted", nas.fail(right_command))
        t.assertEqual(nas_state(), left)
        nas.succeed("docker container rm --force ugreen-csi-nas-check")
        t.assertIn(f"{wrong_volume}{right_command}\n", nas.fail("nas-check cleanup"))
        # The printed command works as it is, also if the script lies in a directory with a space.
        nas.succeed("mkdir '/run/my files'", f"cp {script} '/run/my files/'")
        [printed] = re.findall(r"Run: (sudo bash .*)", nas.fail("'/run/my files/nas-check' cleanup"))
        nas.succeed(mount_second_volume, printed)
        t.assertEqual(nas_state(), clean_state)
        t.assertEqual(nas.succeed("ls --almost-all /volume2"), "")

    with subtest("modules that only this test needed go, and cleanup names the one that stays"):
        # Docker without firewall rules, and configfs neither loaded nor mounted by systemd as soon as it appears.
        nas.succeed(
            "systemctl stop docker.socket docker.service",
            f"{NFT} flush ruleset",
            "rmmod nft_compat nft_chain_nat nf_tables",
            "udevadm control --stop-exec-queue",
            "umount /sys/kernel/config",
            "rmmod configfs",
            "systemd-run --unit=docker-without-rules dockerd --iptables=false --ip6tables=false",
        )
        nas.wait_until_succeeds("docker info", timeout=60)
        modules = nas.succeed("cut --delimiter=' ' --fields=1 /proc/modules | sort")
        start_export()
        wait_for_line(WAITING)
        press_enter()
        _, log = end_of_export()
        t.assertIn("PASS  nftables: available, not loaded", log)
        t.assertRegex(log, r"PASS  loading modules: .*\(new: nvmet_tcp nvmet .*configfs\)")
        t.assertRegex(log, r"cleanup: everything is removed, except:\n      - the kernel module nf_tables, .*\n\n")
        nas.succeed("rmmod nf_tables")
        t.assertEqual(nas.succeed("cut --delimiter=' ' --fields=1 /proc/modules | sort"), modules)
        nas.succeed(
            "systemctl stop docker-without-rules",
            "udevadm control --start-exec-queue",
            "systemctl restart sys-kernel-config.mount",
            "systemctl start docker.socket docker.service",
        )

    with subtest("others who use the NVMe target are not disturbed"):
        create_foreign_export = f"""
            set -e
            mkdir {TARGET}/subsystems/{FOREIGN} {TARGET}/hosts/{FOREIGN}-host {TARGET}/ports/1
            ln -s {TARGET}/hosts/{FOREIGN}-host {TARGET}/subsystems/{FOREIGN}/allowed_hosts/
            mkdir {TARGET}/subsystems/{FOREIGN}/namespaces/1
            echo /volume1/other/disk > {TARGET}/subsystems/{FOREIGN}/namespaces/1/device_path
            echo 1 > {TARGET}/subsystems/{FOREIGN}/namespaces/1/enable
            echo tcp > {TARGET}/ports/1/addr_trtype
            echo ipv4 > {TARGET}/ports/1/addr_adrfam
            echo 192.0.2.10 > {TARGET}/ports/1/addr_traddr
            echo 4421 > {TARGET}/ports/1/addr_trsvcid
            ln -s {TARGET}/subsystems/{FOREIGN} {TARGET}/ports/1/subsystems/
        """
        show_foreign_export = (
            f"cd {TARGET} && find subsystems/{FOREIGN} hosts/{FOREIGN}-host ports/1 | sort && "
            f"(grep --recursive --no-messages . subsystems/{FOREIGN} ports/1 || true) | sort"
        )
        connect_to_foreign_export = (
            "nvme connect --transport=tcp --traddr=192.0.2.10 --trsvcid=4421 "
            f"--nqn={FOREIGN} --hostnqn={FOREIGN}-host --hostid=6ff0a1f6-53c8-4d33-9d6c-c2d9c1a2d6a1"
        )
        nas.succeed("truncate --size=64M /volume1/other/disk", "modprobe nvmet_tcp")
        nas.succeed(create_foreign_export)

        # It was there first: the script does not start, and cleanup finds nothing of its own.
        before = nas_state()
        output = nas.fail(f"nas-check export --yes --client 192.0.2.11 --image {image}")
        t.assertIn("FAIL  NVMe target configuration: something else already uses", output)
        nas.succeed("nas-check cleanup")
        t.assertEqual(nas_state(), before)

        # It arrives while the script waits.
        remove_foreign_export()
        start_export()
        wait_for_line(WAITING)
        nas.succeed(create_foreign_export)
        nas.succeed(f"{NFT} add table inet foreign")
        foreign_export = nas.succeed(show_foreign_export)
        t.assertIn(FOREIGN, foreign_export)
        secondClient.succeed(connect_to_foreign_export)
        connect_and_copy()
        client.succeed(printed_command("nvme disconnect"))
        press_enter()
        exit_code, log = end_of_export()
        t.assertEqual(exit_code, 0)
        t.assertRegex(
            log,
            "WARN  cleanup: everything is removed, except:\n"
            "      - the kernel modules nvmet_tcp nvmet.*, because something else uses them now\n\n",
        )
        t.assertEqual(nas.succeed(show_foreign_export), foreign_export)
        secondClient.succeed("dd if=/dev/nvme0n1 of=/dev/null bs=1M count=1 iflag=direct")
        nas.succeed(f"{NFT} delete table inet foreign")
        nas.fail(f"{NFT} list table {TABLE}", f"test -e {DIRECTORY}")
        t.assertNotIn("nas-check", nas.succeed(f"find {TARGET}"))
        secondClient.execute("nvme disconnect-all")

    remove_foreign_export()
  '';
}
