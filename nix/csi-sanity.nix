# csi-sanity, the test suite for CSI drivers of the Kubernetes project. Only for nix/tests/sanity.nix.
{
  lib,
  buildGoModule,
  fetchFromGitHub,
}:

buildGoModule (finalAttrs: {
  pname = "csi-sanity";
  version = "5.6.0";

  src = fetchFromGitHub {
    owner = "kubernetes-csi";
    repo = "csi-test";
    tag = "v${finalAttrs.version}";
    hash = "sha256-IEnZKs8tbG2cUwqZ6uN+dALMKicx1RSuqDAge4LlHDs=";
  };
  # The repository contains its dependencies.
  vendorHash = null;
  subPackages = [ "cmd/csi-sanity" ];

  meta = {
    description = "Tests whether a CSI driver keeps to the specification";
    homepage = "https://github.com/kubernetes-csi/csi-test";
    license = lib.licenses.asl20;
    mainProgram = "csi-sanity";
  };
})
