# The stand-in CSI driver as one command, used in the container image and directly on the virtual machine.
{
  e2fsprogs,
  fetchurl,
  lvm2,
  python3,
  runCommand,
  util-linux,
  writeShellApplication,
}:
let
  csiProto = fetchurl {
    url = "https://raw.githubusercontent.com/container-storage-interface/spec/v1.13.0/csi.proto";
    hash = "sha256-jFYEy3b+//GcAc+I69Ip5PjIjEGYmLB+SRQxjSXYSvM=";
  };
  generatedInterface =
    runCommand "csi-interface-python"
      {
        nativeBuildInputs = [ (python3.withPackages (modules: [ modules.grpcio-tools ])) ];
      }
      ''
        mkdir $out
        cp ${csiProto} csi.proto
        python3 -m grpc_tools.protoc --proto_path=. --python_out=$out --grpc_python_out=$out csi.proto
      '';
in
writeShellApplication {
  name = "standin";
  runtimeInputs = [
    (python3.withPackages (modules: [
      modules.grpcio
      modules.protobuf
    ]))
    e2fsprogs
    lvm2.bin
    util-linux
  ];
  text = ''
    export PYTHONPATH=${generatedInterface} PYTHONUNBUFFERED=1 PYTHONDONTWRITEBYTECODE=1
    exec python3 ${./standin}/main.py "$@"
  '';
}
