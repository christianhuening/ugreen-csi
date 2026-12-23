# The tests that the Kubernetes project has for storage drivers pass. These are the quick ones.
# kubernetes-storage-suite-slow.nix and kubernetes-storage-suite-serial.nix have the others.
{
  lib,
  pkgs,
  machines,
  self,
  ...
}:

import ../vm/storage-suite.nix {
  inherit
    lib
    pkgs
    machines
    self
    ;
} "!Slow && !Serial && !Disruptive"
