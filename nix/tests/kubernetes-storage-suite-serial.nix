# The tests that the Kubernetes project has for storage drivers pass. These are those that need the cluster for
# themselves, for example the one with as many volumes on a node as it can have.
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
} "Serial && !Disruptive"
