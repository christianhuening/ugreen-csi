# Controller and node plugin for the VM tests of the whole driver, as a module besides those of common.nix and agent.nix.
# A node that has it runs both, as the units `controller` and `node-plugin`. The test starts them when the agent's
# Secret is there.
#
# `functions` is the beginning of the test script. It has everything from exports.py, agent.py, csi_client.py and
# driver.py, and needs the machines `nas` and `client`.
{ self }:

let
  inherit (self.inputs.nixpkgs) lib;
  driver = self.packages.x86_64-linux.default.override { testSupport = true; };
in
{
  node =
    { config, pkgs, ... }:
    {
      environment.systemPackages = [
        driver
        pkgs.grpcurl
      ];
      systemd.services = {
        controller.serviceConfig = {
          ExecStart = "${driver}/bin/ugreen-csi controller --csi-address /run/ugreen-csi-controller/csi.sock --agent-config /tmp/secret";
          RuntimeDirectory = "ugreen-csi-controller";
        };
        node-plugin = {
          # A test can put another program into the first directory.
          path = [
            "/run/broken"
            pkgs.e2fsprogs
            pkgs.nftables
            pkgs.util-linux
          ];
          # A mount namespace of its own that is linked with the host's, like that of the plugin's container.
          script = ''
            mkdir --parents /var/lib/kubelet /var/lib/ugreen-csi
            exec unshare --mount --propagation unchanged ${driver}/bin/ugreen-csi node \
              --csi-address /run/ugreen-csi/csi.sock --node-name ${lib.toLower config.networking.hostName} \
              --kubelet-directory /var/lib/kubelet --storage-address 192.0.2.10 --state-directory /var/lib/ugreen-csi
          '';
          serviceConfig = {
            # If the agent runs here as well, it uses the same directory.
            RuntimeDirectory = "ugreen-csi";
            RuntimeDirectoryMode = "0700";
            RuntimeDirectoryPreserve = true;
            # As in a container: only the plugin is told to end, and everything else is killed when it has ended.
            KillMode = "mixed";
          };
        };
      };
    };

  functions =
    let
      # Each of these files also has to work without the other one, but importing twice is an error.
      isImport = lib.hasPrefix "import ";
      withoutImports =
        file:
        lib.concatLines (lib.filter (line: !isImport line) (lib.splitString "\n" (lib.readFile file)));
    in
    ''
      CSI_INTERFACE = "${../../proto}"
      ${builtins.readFile ./exports.py}
      ${builtins.readFile ./agent.py}
      ${withoutImports ./csi_client.py}
      ${builtins.readFile ./driver.py}
    '';
}
