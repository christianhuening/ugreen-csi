# This repository has SHA-256 objects, which Nix cannot read. Write `path:.` where you would write `.`:
#   nix build path:.#default
# That copies the whole directory, also what Git ignores, so keep large files out of it.
{
  description = "Block volumes from a UGREEN NAS for Kubernetes (unofficial)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Provides linux_6_18 = 6.18.15, the kernel of a UGREEN NAS. This revision never moves.
    nixpkgs-nas-kernel.url = "github:NixOS/nixpkgs/ae8adccbf558001671fa0c53aa4d7f1d1316cc93";
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-nas-kernel,
    }:
    let
      inherit (nixpkgs) lib;
      forEachSystem =
        makeOutputs:
        lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (
          system: makeOutputs nixpkgs.legacyPackages.${system}
        );
    in
    {
      packages = forEachSystem (pkgs: {
        default = pkgs.pkgsStatic.callPackage ./nix/package.nix { };
        # The container image, for the architecture on which it is built.
        image = pkgs.callPackage ./nix/image.nix { nixpkgsRevision = nixpkgs.rev; };
        # For scripts/chart-test.
        chart-test-tools = pkgs.callPackage ./nix/chart-test-tools.nix { };
        # For scripts/publish and scripts/publish-test.
        publish-tools = pkgs.callPackage ./nix/publish-tools.nix { };
      });

      devShells = forEachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.actionlint
            pkgs.cargo
            pkgs.cargo-deny
            pkgs.clippy
            pkgs.nixfmt
            pkgs.rustc
            pkgs.rustfmt
            pkgs.shellcheck
          ];
        };
      });

      # Every file nix/tests/<name>.nix is a VM test. Run it with scripts/vm-test <name>.
      # It is a module for runNixOSTest and gets two more arguments:
      # `machines` from nix/vm/common.nix, and `self`, this flake.
      checks.x86_64-linux =
        let
          system = "x86_64-linux";
          machines = import ./nix/vm/common.nix {
            nasKernelPackages = nixpkgs-nas-kernel.legacyPackages.${system}.linuxPackages_6_18;
          };
          testFiles = lib.filter (lib.hasSuffix ".nix") (lib.attrNames (builtins.readDir ./nix/tests));
          makeTest =
            name:
            nixpkgs.legacyPackages.${system}.testers.runNixOSTest {
              imports = [ ./nix/tests/${name}.nix ];
              _module.args = { inherit machines self; };
              inherit name;
              # In seconds. A test that hangs would otherwise block its job for an hour. A longer test can change it.
              globalTimeout = lib.mkDefault (20 * 60);
              # Fail at once where /dev/kvm is missing. Emulation would run into time limits instead.
              qemu.forceAccel = true;
            };
        in
        lib.genAttrs (map (lib.removeSuffix ".nix") testFiles) makeTest;
    };
}
