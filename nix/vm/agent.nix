# The running agent for the VM tests, as two modules besides those of common.nix:
#
#   nas   runs the agent as the unit `agent`, which waits for `agent init` and is started again after every end
#   node  can call the agent like the controller does
#
# agent.py has the functions for it.
{ self }:

let
  driver = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  nas =
    { pkgs, ... }:
    {
      environment.systemPackages = [
        driver
        pkgs.nftables
        pkgs.openssl
        pkgs.yq-go
      ];
      systemd.services.agent = {
        wantedBy = [ "multi-user.target" ];
        # A test can put a broken program into the first directory.
        path = [
          "/run/broken"
          pkgs.e2fsprogs
          pkgs.kmod
          pkgs.nftables
        ];
        serviceConfig = {
          ExecStart = "${driver}/bin/ugreen-csi agent run --directory /volume1/ugreen-csi";
          Restart = "always";
          RestartSec = 1;
          # A test that also wants to kill what the agent has started does it by itself. If systemd did it and a
          # process hung, everything that systemd starts in the same control group later would be killed as well.
          KillMode = "process";
        };
        unitConfig.StartLimitIntervalSec = 0;
      };
    };

  node =
    { pkgs, ... }:
    {
      environment.systemPackages = [ pkgs.grpcurl ];
      environment.etc."agent.proto".source = ../../proto/agent.proto;
    };
}
