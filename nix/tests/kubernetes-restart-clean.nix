# The NAS restarts cleanly while one database writes and another one is idle, and stays away for a minute, as for an
# update.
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


    def restart() -> None:
        attached = attachments()
        nas.shutdown()
        # While the agent cannot be reached, Kubernetes must not take the volumes for detached.
        wait_for_failed_call("ListVolumes")
        t.assertEqual(attachments(), attached)
        t.assertNotIn("ControllerUnpublishVolume", controller_log())
        nas.start()


    with explained():
        check_restart(restart)
  '';
}
