# scripts/nas-check.sh does what docs/nas-check.md promises, on a NAS with Docker and with real NVMe clients.
{ machines, ... }:

{
  nodes = {
    nas =
      { config, pkgs, ... }:
      let
        # shellcheck has to find nothing.
        nasCheck = pkgs.runCommand "nas-check" { nativeBuildInputs = [ pkgs.shellcheck ]; } ''
          shellcheck ${../../scripts/nas-check.sh}
          install -D --mode=755 ${../../scripts/nas-check.sh} $out/bin/nas-check
        '';
        # Types a command into a login shell on a terminal of its own, and closes the terminal as soon as the
        # script waits. That is what a lost SSH connection does.
        loseTerminal = pkgs.writers.writePython3Bin "lose-terminal" { } ''
          import os
          import pty
          import sys

          shell, terminal = pty.fork()
          if shell == 0:
              os.execvp("bash", ["-bash"])
          os.write(terminal, sys.argv[1].encode() + b"\n")
          output = b""
          while b"Press Enter here" not in output:
              output += os.read(terminal, 4096)
          os.close(terminal)
          os.waitpid(shell, 0)
        '';
        # Real files in the usual place, as on Debian. A container cannot follow NixOS's links into the Nix store.
        modules = pkgs.makeModulesClosure {
          kernel = pkgs.aggregateModules [ config.boot.kernelPackages.kernel.modules ];
          firmware = pkgs.emptyDirectory;
          rootModules = [ "nvmet_tcp" ];
        };
      in
      {
        imports = [ machines.nas ];
        environment.systemPackages = [
          nasCheck
          loseTerminal
        ];
        # sudo normally gives a command a terminal of its own, also in Debian 12. Older ones let it share the
        # caller's. The tests need both, so here only "sudo env" shares it.
        security.sudo.extraConfig = "Defaults!/run/current-system/sw/bin/env !use_pty";
        # The content that the script's default image has. The machine has no access to the internet.
        environment.etc."nas-check-image.tar".source = pkgs.dockerTools.pullImage {
          imageName = "ghcr.io/flannel-io/flannel";
          imageDigest = "sha256:b1a9ddf5f93425acff2ab79c01cc5660ef15bbb1bd4503d8c31522fc8ef16310";
          hash = "sha256-lqd+XvbFzaYXKj25sJHX7DMDDR8jvJZSAdIggbrrPvg=";
          finalImageTag = "test";
        };
        services.dockerRegistry.enable = true;
        virtualisation = {
          docker.enable = true;
          # Signals and the script's own steps should really happen at the same time.
          cores = 4;
          diskSize = 4096;
          memorySize = 2048;
          fileSystems."/lib/modules" = {
            device = "${modules}/lib/modules";
            fsType = "none";
            options = [ "bind" ];
          };
        };
      };
    inherit (machines) client secondClient;
  };

  testScript =
    { nodes, ... }:
    ''
      import re

      # Not in the NAS's search path, because the script must not depend on it.
      NFT = "${nodes.nas.nixpkgs.pkgs.nftables}/bin/nft"
      TARGET = "/sys/kernel/config/nvmet"
      DIRECTORY = "/volume1/ugreen-csi-nas-check"
      TABLE = "inet ugreen_csi_nas_check"
      FOREIGN = "nqn.2014-08.org.example:foreign"
      WAITING = "Press Enter here"


      def nas_state():
          """Everything on the NAS that the script could leave behind."""
          questions = {
              "firewall": f"{NFT} --stateless list ruleset",
              "modules": "cut --delimiter=' ' --fields=1 /proc/modules | sort",
              "configfs": "find /sys/kernel/config | sort",
              "volume": "find /volume1 -mindepth 1 -printf '%P %y %s %T@\\n' | sort",
              "containers": "docker container ls --all --quiet",
              "images": "docker image ls --all --quiet --no-trunc",
          }
          return {name: nas.succeed(command) for name, command in questions.items()}


      def start_export(options="", output=">/run/export.log 2>&1", start="exec nas-check"):
          """Starts the script as from a terminal: with an input that stays open and in a process group of its own."""
          nas.succeed("rm -f /run/answers /run/export.log && mkfifo /run/answers")
          nas.succeed(
              "systemd-run --unit=export --property=RemainAfterExit=yes --property=IgnoreSIGPIPE=no "
              "--property=SuccessExitStatus='1 129 130 SIGKILL' --setenv=PATH=\"$PATH\" bash -c "
              f"'{start} export --yes --client 192.0.2.11 --image {image} {options} "
              f"0<>/run/answers {output}'"
          )


      def wait_for_line(text):
          nas.wait_until_succeeds(f"grep --fixed-strings '{text}' /run/export.log", timeout=120)


      def end_of_export():
          """Waits for the end and returns the exit code and what the script printed."""
          nas.wait_until_succeeds(
              "test $(systemctl show --property=SubState --value export) != running", timeout=120
          )
          exit_code = int(nas.succeed("systemctl show --property=ExecMainStatus --value export"))
          nas.succeed("systemctl stop export")
          log = nas.succeed("cat /run/export.log")
          nas.log(log)
          return exit_code, log


      def send_signal(signal, at, seconds_later=0, times=1):
          """To the whole process group, as a terminal does, as soon as the script has printed a text, or later."""
          nas.succeed(
              "process=$(systemctl show --property=MainPID --value export); "
              f"timeout 120 bash -c 'until grep --quiet \"{at}\" /run/export.log; do sleep 0.02; done' && "
              f"sleep {seconds_later} && "
              f"for ((sent = 0; sent < {times}; sent++)); do kill -{signal} -- -$process || break; done"
          )


      def press_enter():
          nas.succeed("echo > /run/answers")


      def printed_command(start):
          """A command for the second machine, exactly as the script prints it."""
          log = nas.succeed("cat /run/export.log")
          [command] = re.findall(rf"^sudo {start} .*$", log, re.MULTILINE)
          return command


      def connect_and_copy():
          client.succeed(printed_command("nvme connect"))
          copy = printed_command("dd")
          client.wait_until_succeeds(copy, timeout=30)


      def disk():
          [path] = re.findall(r"if=(\S+)", printed_command("dd"))
          return path


      def read_disk():
          client.succeed(f"dd if={disk()} of=/dev/null bs=1M count=1 iflag=direct")


      def remove_foreign_export():
          nas.succeed(
              f"rm {TARGET}/ports/1/subsystems/{FOREIGN} {TARGET}/subsystems/{FOREIGN}/allowed_hosts/{FOREIGN}-host",
              f"rmdir {TARGET}/subsystems/{FOREIGN}/namespaces/1 {TARGET}/subsystems/{FOREIGN}",
              f"rmdir {TARGET}/hosts/{FOREIGN}-host {TARGET}/ports/1",
              "modprobe --remove nvmet_tcp",
          )


      t.maxDiff = None
      start_all()
      nas.wait_for_unit("docker.service")
      nas.wait_for_unit("docker-registry.service")
      nas.wait_for_open_port(5000, "127.0.0.1")
      for machine in [client, secondClient]:
          machine.wait_for_unit("multi-user.target")

      # Serve the image from a registry on the NAS itself, so that the script has something to download.
      nas.succeed(
          "docker load --input /etc/nas-check-image.tar",
          "docker tag ghcr.io/flannel-io/flannel:test 127.0.0.1:5000/tools:test",
          "docker push 127.0.0.1:5000/tools:test",
      )
      image = nas.succeed(
          "docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' 127.0.0.1:5000/tools:test"
          " | grep 127.0.0.1"
      ).strip()
      nas.succeed("docker image rm ghcr.io/flannel-io/flannel:test 127.0.0.1:5000/tools:test")
      nas.fail(f"docker image inspect {image}")
      nas.succeed("mkdir /volume1/other && echo precious > /volume1/other/file")
      mount_second_volume = "mount --bind /var/volume2 /volume2"
      nas.succeed("mkdir /var/volume2 /volume2", mount_second_volume)
      clean_state = nas_state()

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
          idle = """
      Personalities : [raid1] [raid6] [raid5] [raid4]
      md1 : active raid5 sdc2[2] sdb2[1] sda2[0]
            7813772288 blocks super 1.2 level 5, 64k chunk, algorithm 2 [3/3] [UUU]
            bitmap: 0/30 pages [0KB], 65536KB chunk

      md0 : active (auto-read-only) raid1 sdb1[1] sda1[0]
            10476544 blocks super 1.2 [2/2] [UU]

      unused devices: <none>
      """
          idle = "\n".join(re.sub("^      ", "", line) for line in idle.splitlines()[1:])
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
          script = nas.succeed("command -v nas-check").strip()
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
