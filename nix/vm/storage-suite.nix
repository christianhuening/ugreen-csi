# The tests that the Kubernetes project has for storage drivers, on a cluster with two nodes. They create their own
# claims and pods. For nix/tests/kubernetes-storage-suite*.nix, which each run the tests with some labels. This file
# describes the driver to them, and storage_suite.py starts them.
{
  lib,
  pkgs,
  machines,
  self,
}:

labels:

let
  kubernetes = import ./kubernetes.nix {
    inherit
      lib
      pkgs
      machines
      self
      ;
  };

  # https://github.com/kubernetes/kubernetes/tree/v1.37.3/test/e2e/storage/external explains it.
  driverDescription = {
    ShortName = "ugreen-csi";
    # Every test gets a copy of the class that the chart installs.
    StorageClass.FromExistingClassName = "ugreen-csi";
    DriverInfo = {
      Name = "ugreen-csi.huenix.de";
      SupportedSizeRange = {
        Min = "16Mi";
        Max = "16Ti";
      };
      SupportedFsType.ext4 = { };
      SupportedMountOption.noatime = { };
      RequiredAccessModes = [ "ReadWriteOnce" ];
      # What is missing here, the driver does not have.
      Capabilities = lib.genAttrs [
        "controllerExpansion"
        "exec"
        "fsGroup"
        "multipods"
        "nodeExpansion"
        "offlineExpansion"
        "onlineExpansion"
        "persistence"
        "readWriteOncePod"
        "volumeLimits"
        "volumeMountGroup"
      ] (_: true);
    };
  };

  images = [
    # The two that these tests use, as `e2e.test --list-images` names them.
    (kubernetes.pull {
      name = "registry.k8s.io/e2e-test-images/agnhost";
      tag = "2.66.1";
      digest = "sha256:6e2eef87d0dc77e070a7549bc5fdfa290c0fefe3359eb33c2ad1eda692fe66a4";
      hash = "sha256-Ic8hWbVWsoaGc3osQ09LJsyFhNFRwyvN4LS2RdUY77U=";
    })
    (kubernetes.pull {
      name = "registry.k8s.io/e2e-test-images/busybox";
      tag = "1.37.0-2";
      digest = "sha256:690925c6f3493b235eb590113f8c481564dcd4f1962cf7d5b321f185980721ef";
      hash = "sha256-bxlB72FhFDNcw5hgDbc6Zqkaswy/11AmF3Q8shEbsmU=";
    })
  ];

  forBothNodes = {
    services.k3s.images = images;
    # One test looks for it on the node.
    systemd.tmpfiles.rules = [ "L+ /usr/bin/find - - - - ${lib.getExe pkgs.findutils}" ];
  };
in
{
  nodes = {
    nas = kubernetes.nas;
    node1 = {
      imports = [
        kubernetes.server
        forBothNodes
      ];
      # Eight tests at a time.
      virtualisation.memorySize = lib.mkForce 4096;
      environment = {
        etc."ugreen-csi/driver.json".text = builtins.toJSON driverDescription;
        systemPackages = [ (pkgs.callPackage ../kubernetes-storage-tests.nix { }) ];
      };
    };
    node2.imports = [
      kubernetes.worker
      forBothNodes
    ];
  };

  testScript = ''
    ${builtins.readFile ./kubernetes.py}
    ${builtins.readFile ./ginkgo_report.py}
    ${builtins.readFile ./storage_suite.py}

    with explained():
        run_storage_suite(${builtins.toJSON labels})
  '';
}
