# The kubelet restarts around two crashes of the NAS: before the first one and during the second one on node1, where the
# control plane restarts with it, and during the first one and after the second one on node2. The pods stay the same,
# their volumes come back, and nothing that was stored is lost.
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
    node1.imports = [
      kubernetes.server
      kubernetes.shortBackOff
    ];
    node2.imports = [
      kubernetes.worker
      kubernetes.shortBackOff
    ];
  };

  testScript = ''
    ${builtins.readFile ../vm/kubernetes.py}
    ${builtins.readFile ../vm/postgres.py}
    ${builtins.readFile ../vm/writer_pods.py}


    def restart_kubelet(node: BaseMachine) -> None:
        """Restarts k3s. The containers go on."""
        node.succeed("systemctl restart k3s", timeout=timedelta(minutes=3))


    def wait_for_repair(crash: str) -> None:
        """Waits until both pods write again, in the same pod and with everything that was stored."""
        answered_at = time.monotonic()
        for name, (uid, restarts, _) in before.items():
            wait_for_more_lines(name, timeout=timedelta(minutes=5))
            print(f"RESULT {crash}: {name} writes {time.monotonic() - answered_at:.0f} s after the NAS or earlier")
            t.assertEqual(pod_state(name)[0], uid)
            t.assertGreater(pod_state(name)[1], restarts)
            check_lines(name, name)
        for node in cluster_nodes():
            t.assertEqual(len(connections(node)), 1)


    with explained():
        with subtest("a pod writes on each node"):
            install()
            for name, node in {"first": node1, "second": node2}.items():
                apply(claim(name, "100Mi"))
                apply(writer(name, node, name))
            for name in ["first", "second"]:
                wait_until_ready(name, timeout=timedelta(minutes=3))
                wait_for_more_lines(name)

        with subtest("the kubelet of node1 restarts before a crash of the NAS, that of node2 while the NAS is away"):
            restart_kubelet(node1)
            wait_for_more_lines("first")
            kubectl("wait node --all --for=condition=Ready --timeout=60s", timeout=timedelta(minutes=2))
            before = {name: pod_state(name) for name in ["first", "second"]}
            nas.crash()
            restart_kubelet(node2)
            nas.start()
            wait_until_nas_answers()
            wait_for_repair("first crash")

        with subtest("the kubelet of node1 restarts while the NAS is away, that of node2 when it answers again"):
            before = {name: pod_state(name) for name in ["first", "second"]}
            nas.crash()
            restart_kubelet(node1)
            nas.start()
            wait_until_nas_answers()
            restart_kubelet(node2)
            wait_for_repair("second crash")

        with subtest("nothing is left on the nodes when the pods are gone"):
            kubectl("delete pod first second", timeout=timedelta(minutes=2))
            node1.wait_until_fails("kubectl get volumeattachments --output name | grep .", timeout=timedelta(minutes=2))
            for node in cluster_nodes():
                check_nothing_left(node)
            check_answers_to_kubelet()
  '';
}
