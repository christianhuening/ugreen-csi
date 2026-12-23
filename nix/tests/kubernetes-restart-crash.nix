# The NAS crashes while one database writes and another one is idle, as in a power cut. Later it answers slowly.
{
  lib,
  pkgs,
  machines,
  self,
  ...
}:

let
  kubernetes = import ../vm/kubernetes.nix {
    inherit
      lib
      pkgs
      machines
      self
      ;
  };
in
{
  nodes = {
    nas = kubernetes.nas;
    # One node is enough, because the pods have to stay where they are.
    node1.imports = [
      kubernetes.server
      kubernetes.postgres
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}


    def crash() -> None:
        nas.crash()
        nas.start()


    with explained():
        _, idle = check_restart(crash)
        with subtest("a NAS that answers slowly is no reason to restart a database"):
            idle.check_slow_probe_restarts_nothing()
  '';
}
