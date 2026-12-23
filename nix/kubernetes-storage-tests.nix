# The tests that the Kubernetes project has for storage drivers, as it publishes them for the version of k3s in
# nix/vm/kubernetes.nix. Only for nix/vm/storage-suite.nix.
{
  lib,
  stdenvNoCC,
  fetchurl,
  autoPatchelfHook,
}:

stdenvNoCC.mkDerivation (finalAttrs: {
  pname = "kubernetes-storage-tests";
  version = "1.37.3";

  src = fetchurl {
    url = "https://dl.k8s.io/v${finalAttrs.version}/kubernetes-test-linux-amd64.tar.gz";
    # `sha256sum` of the file, which https://dl.k8s.io publishes next to it with the ending `.sha256`.
    sha256 = "57a065c5e43fb40a7cc8976290dee761b5563921f5b6641fe774814d28ba9b33";
  };

  nativeBuildInputs = [ autoPatchelfHook ];

  # Everything else in the archive is not needed.
  unpackPhase = ''
    tar --extract --gzip --file=$src --strip-components=3 kubernetes/test/bin/e2e.test kubernetes/test/bin/ginkgo
  '';

  installPhase = ''
    install -D --target-directory=$out/bin e2e.test ginkgo
  '';

  dontStrip = true;

  meta = {
    description = "The end-to-end tests of Kubernetes";
    homepage = "https://github.com/kubernetes/kubernetes";
    license = lib.licenses.asl20;
    platforms = [ "x86_64-linux" ];
  };
})
