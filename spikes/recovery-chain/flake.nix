{
  description = "Throwaway experiment: does a running pod recover by itself after its disk died?";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/23bf3288d87fd6d46b0f2ef6e7050b770839f5d6";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      packages = nixpkgs.legacyPackages.${system};
      standin = packages.callPackage ./standin.nix { };
      images = packages.callPackage ./images.nix { inherit standin; };
      scenarioNames = [
        "busy"
        "idle"
        "hang"
        "long-hang"
        "lost-answers"
        "lost-answer-without-rule"
        "kubelet-restart"
      ];
      scenarioDriver =
        scenario:
        (packages.testers.runNixOSTest (import ./cluster-test.nix { inherit scenario standin images; }))
        .driver;
    in
    {
      # Every package is a test driver, not a test: Nix's build users have no access to /dev/kvm. See ./run.
      packages.${system} = nixpkgs.lib.genAttrs scenarioNames scenarioDriver // {
        dead-disk =
          (packages.testers.runNixOSTest (import ./dead-disk-test.nix { inherit standin; })).driver;
      };
    };
}
