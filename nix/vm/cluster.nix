# The nodes of a cluster for the failure tests, as a module besides those of common.nix. The NAS runs the agent, see
# agent.nix.
#
#   node  runs the node plugin as the unit `node-plugin`, and has the programs that write and watch
#
# The unit `controller` is there too, but does not start by itself: it needs the Secret of `agent init` first.
#
# cluster.py has the functions for it.
{ self }:

let
  driver = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  node =
    {
      config,
      lib,
      pkgs,
      ...
    }:
    {
      environment.systemPackages = [
        driver
        pkgs.grpcurl
        pkgs.nftables
        pkgs.python3
      ];
      environment.etc = {
        "programs/watcher.py".source = ./watcher.py;
        "programs/writer.py".source = ./writer.py;
      };
      systemd.tmpfiles.settings.kubelet = {
        "/var/lib/kubelet".d = { };
        "/var/lib/plugin".d = { };
      };

      systemd.services.node-plugin = {
        wantedBy = [ "multi-user.target" ];
        path = [
          pkgs.e2fsprogs
          pkgs.nftables
          pkgs.util-linux
        ];
        environment.PROGRAM = lib.mkDefault "${driver}/bin/ugreen-csi";
        # A mount namespace of its own that is linked with the host's, like that of the plugin's container.
        script = ''
          exec unshare --mount --propagation unchanged "$PROGRAM" node \
            --csi-address /run/ugreen-csi/csi.sock --node-name ${lib.toLower config.networking.hostName} \
            --kubelet-directory /var/lib/kubelet --storage-address 192.0.2.10 --state-directory /var/lib/plugin
        '';
        serviceConfig = {
          RuntimeDirectory = "ugreen-csi";
          # Can replace what `environment` says.
          EnvironmentFile = "-/run/node-plugin.env";
          # As in a container: only the plugin is told to end, and everything else is killed when it has ended.
          KillMode = "mixed";
          # While the NAS is away, a process that writes back cannot be killed. Nobody waits for it.
          TimeoutStopSec = 5;
        };
        unitConfig.StartLimitIntervalSec = 0;
      };

      systemd.services.controller.serviceConfig = {
        ExecStart = "${driver}/bin/ugreen-csi controller --csi-address /run/controller/csi.sock --agent-config /tmp/secret";
        RuntimeDirectory = "controller";
      };
    };
}
