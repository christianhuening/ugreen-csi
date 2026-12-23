# The tests that the Kubernetes project has for storage drivers pass. These are those that it calls slow.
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
} "Slow && !Serial && !Disruptive"
