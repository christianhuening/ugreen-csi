# One virtual machine with k3s, the stand-in driver with the real sidecars, and PostgreSQL.
{
  scenario,
  standin,
  images,
}:
{ pkgs, ... }:
let
  # kubelet removes the logs of dead containers and deleted pods. Hard links keep them.
  keepPodLogs = pkgs.writeShellScript "keep-pod-logs" ''
    mkdir -p /var/lib/pod-logs
    while sleep 0.5; do
      cp --recursive --link --no-clobber /var/log/pods/. /var/lib/pod-logs/ 2>/dev/null
    done
  '';
in
{
  name = "recovery-chain-${scenario}";

  nodes.machine = {
    virtualisation = {
      cores = 4;
      memorySize = 3072;
      diskSize = 8192;
    };
    boot.kernelModules = [
      "dm_mod"
      "loop"
    ];
    networking.firewall.enable = false;
    environment.systemPackages = [
      standin
      pkgs.kubectl
      pkgs.postgresql_18
    ];
    environment.variables.KUBECONFIG = "/etc/rancher/k3s/k3s.yaml";

    services.k3s = {
      enable = true;
      role = "server";
      package = pkgs.k3s_1_37;
      inherit images;
      disable = [
        "coredns"
        "local-storage"
        "metrics-server"
        "servicelb"
        "traefik"
      ];
      extraFlags = [
        "--pause-image registry.k8s.io/pause:3.10.1"
        "--disable-helm-controller"
        "--vmodule=csi_mounter=4,csi_attacher=4,operation_generator=4,reconciler_common=5,pod_workers=4"
      ];
    };

    systemd.services.keep-pod-logs = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = keepPodLogs;
    };
    systemd.tmpfiles.rules = [ "d /var/lib/standin 0755 root root" ];
  };

  skipTypeCheck = true;
  testScript =
    builtins.replaceStrings
      [ "@manifests@" "@writer@" "@scenario@" ]
      [ "${./manifests}" "${pkgs.python3}/bin/python3 ${./writer.py}" scenario ]
      (builtins.readFile ./scenarios.py);
}
