# What scripts/publish and scripts/publish-test need. The registry and skopeo are only for the test.
{
  buildEnv,
  distribution,
  jq,
  kubernetes-helm,
  regctl,
  skopeo,
  yq-go,
}:

buildEnv {
  name = "publish-tools";
  paths = [
    distribution
    jq
    kubernetes-helm
    regctl
    skopeo
    yq-go
  ];
  pathsToLink = [ "/bin" ];
}
