# What scripts/chart-test needs: programs in bin/ and the JSON schemas of Kubernetes in share/kubernetes-schemas/.
{
  lib,
  buildEnv,
  docker-compose,
  fetchurl,
  jq,
  kubeconform,
  kubernetes-helm,
  linkFarm,
  yq-go,
}:

let
  schemaSource = "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/d1c4696e4196b30341bd6831f1eaead0585ce936";
  schemaDirectory = "v1.37.3-standalone-strict";

  # Every kind of object that the chart has. The test fails for a kind that is not here.
  schemaHashes = {
    clusterrole-rbac-v1 = "sha256-P9efvDItiQkL4BagRmMLajmZQVR+f791AWRe43nk/Ms=";
    clusterrolebinding-rbac-v1 = "sha256-P4OiGY/pwXi/dChJ35o/txn+Lzu470Jf7oVZMdrVVM8=";
    csidriver-storage-v1 = "sha256-DlEU7tT+f2GuMw+1zw2PQjJDn5xIfZYdjP2OiNY7Qm8=";
    daemonset-apps-v1 = "sha256-QQhxqlHKZ4uGH931MJJfH8bJ84dml1y647sRPDOfzsw=";
    deployment-apps-v1 = "sha256-C2RFHAuMNuoG3+v5UnGIEK4koHd5+w7SprA/HMhzWlQ=";
    role-rbac-v1 = "sha256-CeavMuqCyO08oyImHWfeCndux52hVjWlmeQ+Y6++xK8=";
    rolebinding-rbac-v1 = "sha256-AFvWY9H/33Q0IJ6ggI+RAaU389G7uobH3JfgYpJ7f88=";
    serviceaccount-v1 = "sha256-gZPWw1YUdcbT1cROH67bHfU5BTc9kEvBcBVpQybWWc8=";
    storageclass-storage-v1 = "sha256-lwS7iOxz7Tf41WXb0tLuHo7mG17GPJalphkm1pce88k=";
  };

  schemas = linkFarm "kubernetes-schemas" (
    lib.mapAttrs' (
      kind: hash:
      lib.nameValuePair "share/kubernetes-schemas/${schemaDirectory}/${kind}.json" (fetchurl {
        url = "${schemaSource}/${schemaDirectory}/${kind}.json";
        inherit hash;
      })
    ) schemaHashes
  );
in
buildEnv {
  name = "chart-test-tools";
  paths = [
    docker-compose
    jq
    kubeconform
    kubernetes-helm
    schemas
    yq-go
  ];
  pathsToLink = [
    "/bin"
    "/share/kubernetes-schemas"
  ];
}
