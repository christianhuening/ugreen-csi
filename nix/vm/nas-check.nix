# The tests of scripts/nas-check.sh: a NAS with Docker, two real NVMe clients, and what all these tests need.
# `subtests` starts on a clean NAS and may use everything that the script below defines.
{ machines, subtests }:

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
      from datetime import timedelta

      # Not in the NAS's search path, because the script must not depend on it.
      NFT = "${nodes.nas.nixpkgs.pkgs.nftables}/bin/nft"
      TARGET = "/sys/kernel/config/nvmet"
      DIRECTORY = "/volume1/ugreen-csi-nas-check"
      TABLE = "inet ugreen_csi_nas_check"
      FOREIGN = "nqn.2014-08.org.example:foreign"
      WAITING = "Press Enter here"
      # /proc/mdstat of a NAS whose arrays are complete and have nothing to do.
      idle = "\n".join(
          [
              "Personalities : [raid1] [raid6] [raid5] [raid4]",
              "md1 : active raid5 sdc2[2] sdb2[1] sda2[0]",
              "      7813772288 blocks super 1.2 level 5, 64k chunk, algorithm 2 [3/3] [UUU]",
              "      bitmap: 0/30 pages [0KB], 65536KB chunk",
              "",
              "md0 : active (auto-read-only) raid1 sdb1[1] sda1[0]",
              "      10476544 blocks super 1.2 [2/2] [UU]",
              "",
              "unused devices: <none>",
          ]
      )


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
          # Once, on GitHub, the first of these commands never returned, and nobody knows why. With a limit, the log
          # shows whether the command hangs or the connection to the machine is broken.
          return {name: nas.succeed(command, timeout=timedelta(minutes=1)) for name, command in questions.items()}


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
      script = nas.succeed("command -v nas-check").strip()
      clean_state = nas_state()
    ''
    + subtests;
}
