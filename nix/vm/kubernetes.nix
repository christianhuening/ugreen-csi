# A NAS with the agent in Docker, and a k3s cluster with the Helm chart, for the tests nix/tests/kubernetes-*.nix.
# Agent, chart, image, sidecars and Kubernetes are the real ones, installed as an owner does it. A test takes the
# machines that it needs, with these names:
#
#   nodes = {
#     nas = kubernetes.nas;       # 192.0.2.10
#     node1 = kubernetes.server;  # 192.0.2.11, runs the control plane and pods
#     node2 = kubernetes.worker;  # 192.0.2.12, runs pods
#   };
#
# kubernetes.py has the functions for it, and postgres.py those for the database of deploy/examples/postgres.yaml.
# The machines have no internet access, so every image that a pod uses has to be in `services.k3s.images`.
{
  lib,
  pkgs,
  machines,
  self,
}:

let
  chart = ../../deploy/helm/ugreen-csi;
  driverImage = self.packages.x86_64-linux.image;

  pull =
    {
      name,
      tag,
      digest,
      hash,
    }:
    pkgs.dockerTools.pullImage {
      imageName = name;
      finalImageTag = tag;
      imageDigest = digest;
      inherit hash;
    };

  # A sidecar image as the chart names it: `name:tag@digest`. After a change there, Nix asks for the new hash.
  sidecar =
    name: hash:
    let
      parts = builtins.match ".*(registry.k8s.io/sig-storage/${name}):([^@]+)@(sha256:[0-9a-f]+).*" (
        builtins.readFile "${chart}/values.yaml"
      );
    in
    pull {
      name = lib.elemAt parts 0;
      tag = lib.elemAt parts 1;
      digest = lib.elemAt parts 2;
      inherit hash;
    };

  pauseImage = pull {
    name = "registry.k8s.io/pause";
    tag = "3.10.1";
    digest = "sha256:278fb9dbcca9518083ad1e11276933a2e96f23de604a3a08cc3c80002767d24c";
    hash = "sha256-okwwg3Tclhh/BlzSA2BBIpT261HH2zXgEi0Z+PMTtnQ=";
  };

  # Containerd only knows an image by its digest if it comes from a registry, so these values name the same images
  # without it.
  valuesWithoutDigests = pkgs.runCommand "values-without-digests.yaml" { } ''
    sed 's/@sha256:[0-9a-f]*$//' ${chart}/values.yaml > $out
  '';

  # Unpacking the images takes minutes if each of the many flushes waits for the real disk. What the machine has written
  # is safe all the same when it crashes, because qemu's own files survive that.
  withoutBarrier = "barrier=0";

  # The kubelet removes the logs of dead containers and deleted pods. Hard links keep them.
  keepPodLogs = pkgs.writeShellScript "keep-pod-logs" ''
    mkdir --parents /var/log/pods /var/lib/pod-logs
    while sleep 0.5; do
      cp --recursive --link --no-clobber /var/log/pods/. /var/lib/pod-logs/ 2> /dev/null
    done
  '';

  # What both kinds of nodes have in common.
  clusterNode =
    { config, pkgs, ... }:
    {
      virtualisation = {
        cores = 4;
        diskSize = 8192;
        fileSystems."/".options = [ withoutBarrier ];
      };
      services.k3s = {
        enable = true;
        package = pkgs.k3s_1_37;
        token = "only-for-this-test";
        images = [
          driverImage
          pauseImage
          images.tools
          (sidecar "csi-node-driver-registrar" "sha256-I6RFevtYHysVn3V4UnWUS/KKJ8oWB1oVwX2T+NH1MHM=")
          (sidecar "livenessprobe" "sha256-cuxwL00DoKF9czjh5oNeg3RcyTI5Vw2AUWfKfI62Jok=")
          # The controller may run on every node.
          (sidecar "csi-provisioner" "sha256-HE+aHolKL6wlvfhNzW4I/uAhuj8BHlIbsuV9GP3Jbvw=")
          (sidecar "csi-attacher" "sha256-fDTdvDZPNS9dxZbsHKE5MO7DU8dZ0Ka4TbgIj0aCuNs=")
          (sidecar "csi-resizer" "sha256-ZbMeAv9xk48kSt/qxBpzOkf0rYU/ElPn0wJ7d67DeO4=")
        ];
        extraFlags = [
          "--node-ip=${config.networking.primaryIPAddress}"
          "--flannel-iface=eth1"
          "--pause-image=${pauseImage.imageName}:${pauseImage.imageTag}"
        ];
      };
      environment.systemPackages = [
        pkgs.nftables
        pkgs.procps
      ];
      systemd.services.keep-pod-logs = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = keepPodLogs;
      };
    };

  images = {
    # A shell and the usual small programs, for the pods of the tests.
    tools = pkgs.dockerTools.buildLayeredImage {
      name = "test.local/tools";
      tag = "1";
      contents = [
        pkgs.bash
        pkgs.coreutils
      ];
      config.Env = [ "PATH=/bin" ];
    };

    # The one that deploy/examples/postgres.yaml names.
    postgres = pull {
      name = "docker.io/library/postgres";
      tag = "18-trixie";
      digest = "sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579";
      hash = "sha256-DM1wI2M8n5BrbkrlB56oqIpUEE26CtIwKcTmKJ93O9A=";
    };
  };
in
{
  # For tests that need more images.
  inherit pull;

  # In addition to `server`, for postgres.py: the example with its image, and a client.
  postgres =
    { pkgs, ... }:
    {
      services.k3s.images = [ images.postgres ];
      environment = {
        etc."ugreen-csi/postgres.yaml".source = ../../deploy/examples/postgres.yaml;
        systemPackages = [ pkgs.postgresql_18 ];
      };
    };

  # Also in addition, for tests that do not measure how long a recovery takes: a container that ended several times
  # starts again after 20 seconds instead of up to five minutes.
  shortBackOff.services.k3s.extraKubeletConfig.crashLoopBackOff.maxContainerRestartPeriod = "20s";

  # Also in addition to `server`, for `guide_command` in kubernetes.py: the guide for owners.
  guide.environment.etc."ugreen-csi/operations.md".source = ../../docs/operations.md;

  nas =
    { config, pkgs, ... }:
    let
      # Real files in the usual place, as on Debian. A container cannot follow NixOS's links into the Nix store.
      modules = pkgs.makeModulesClosure {
        kernel = pkgs.aggregateModules [ config.boot.kernelPackages.kernel.modules ];
        firmware = pkgs.emptyDirectory;
        rootModules = [ "nvmet_tcp" ];
      };
    in
    {
      imports = [ machines.nas ];
      virtualisation = {
        docker.enable = true;
        diskSize = 2048;
        # Only the system. The volumes are on a disk of their own, /volume1, and their data has to survive a crash.
        fileSystems."/".options = [ withoutBarrier ];
        memorySize = 1024;
      };
      systemd.tmpfiles.rules = [ "L+ /lib/modules - - - - ${modules}/lib/modules" ];
      environment.etc = {
        "ugreen-csi/image.tar.gz".source = driverImage;
        "ugreen-csi/compose.yaml".source = ../../deploy/compose/compose.yaml;
      };
      environment.systemPackages = [ pkgs.nftables ];
    };

  server =
    { pkgs, ... }:
    {
      imports = [
        machines.client
        clusterNode
      ];
      virtualisation.memorySize = 2048;
      environment = {
        etc = {
          "ugreen-csi/chart".source = chart;
          "ugreen-csi/values-without-digests.yaml".source = valuesWithoutDigests;
        };
        systemPackages = [
          pkgs.kubectl
          pkgs.kubernetes-helm
        ];
        variables.KUBECONFIG = "/etc/rancher/k3s/k3s.yaml";
      };
      services.k3s = {
        role = "server";
        # Nothing here needs them.
        disable = [
          "coredns"
          "local-storage"
          "metrics-server"
          "servicelb"
          "traefik"
        ];
        extraFlags = [ "--disable-helm-controller" ];
      };
    };

  worker = {
    imports = [
      machines.secondClient
      clusterNode
    ];
    virtualisation.memorySize = 1280;
    services.k3s = {
      role = "agent";
      serverAddr = "https://192.0.2.11:6443";
    };
  };
}
