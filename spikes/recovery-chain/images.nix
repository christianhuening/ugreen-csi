# All container images, pinned by digest. The virtual machine has no internet access.
{ dockerTools, standin }:
let
  sidecar =
    name: tag: imageDigest: hash:
    dockerTools.pullImage {
      imageName = "registry.k8s.io/${name}";
      finalImageTag = tag;
      inherit imageDigest hash;
    };
in
[
  (sidecar "sig-storage/csi-provisioner" "v6.4.1"
    "sha256:9e76a2c599ffd7a66f08feeb62ddec61e3545eaa442f8f8f6a495569c0b06829"
    "sha256-HE+aHolKL6wlvfhNzW4I/uAhuj8BHlIbsuV9GP3Jbvw="
  )
  (sidecar "sig-storage/csi-attacher" "v4.13.1"
    "sha256:b398d0f5a30202b5261412023b24057bc5a493d8b2b5dad25ebf5c89966e1559"
    "sha256-fDTdvDZPNS9dxZbsHKE5MO7DU8dZ0Ka4TbgIj0aCuNs="
  )
  (sidecar "sig-storage/csi-node-driver-registrar" "v2.18.1"
    "sha256:f847fb218cdf1d0f0fa79772ca6f46e11d25635eb49c06efb5dccd00b5245ef5"
    "sha256-I6RFevtYHysVn3V4UnWUS/KKJ8oWB1oVwX2T+NH1MHM="
  )
  (sidecar "pause" "3.10.1" "sha256:278fb9dbcca9518083ad1e11276933a2e96f23de604a3a08cc3c80002767d24c"
    "sha256-okwwg3Tclhh/BlzSA2BBIpT261HH2zXgEi0Z+PMTtnQ="
  )
  # The official image, because its start script decides whether to create a new, empty database.
  (dockerTools.pullImage {
    imageName = "docker.io/library/postgres";
    finalImageTag = "18-trixie";
    imageDigest = "sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579";
    hash = "sha256-DM1wI2M8n5BrbkrlB56oqIpUEE26CtIwKcTmKJ93O9A=";
  })
  (dockerTools.buildLayeredImage {
    name = "test.local/standin";
    tag = "spike";
    contents = [
      standin
      dockerTools.binSh
    ];
    # e2fsck and mount need these directories.
    extraCommands = "mkdir -p tmp run etc && touch etc/fstab";
    config.Entrypoint = [ "/bin/standin" ];
  })
]
