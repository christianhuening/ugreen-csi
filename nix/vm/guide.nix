# What docs/installation.md needs besides the machines of kubernetes.nix, for the tests nix/tests/installation-guide*.nix.
# guide.py runs the commands of the guide on them:
#
#   nodes = {
#     nas.imports = [ kubernetes.nas guide.nas ];
#     node1.imports = [ kubernetes.server guide.node guide.workstation ];
#     node2.imports = [ kubernetes.worker guide.node ];
#   };
#
# The machines have no internet access. So `node1` is two more things: the owner's computer, and the part of the
# internet that the guide uses. It serves the container image, the chart and the files of this repository under their
# real addresses. All machines trust its certificate.
{
  lib,
  pkgs,
  self,
}:

let
  inherit (import "${pkgs.path}/nixos/tests/ssh-keys.nix" pkgs)
    snakeOilEd25519PrivateKey
    snakeOilEd25519PublicKey
    ;

  # The version that the guide uses in its examples, for example 0.1.0-test.19.
  version = lib.head (
    lib.concatMap (
      line:
      let
        found = builtins.match "In this guide the version is `([^`]+)`.*" line;
      in
      lib.optionals (found != null) found
    ) (lib.splitString "\n" (builtins.readFile ../../docs/installation.md))
  );

  driver = self.packages.x86_64-linux.default;
  image = self.packages.x86_64-linux.image.override {
    versionSuffix = lib.removePrefix driver.version version;
  };

  servedNames = [
    "ghcr.io"
    "raw.githubusercontent.com"
  ];

  certificate = pkgs.runCommand "certificate" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir $out
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc -days 36500 \
      -subj '/CN=only for this test' -addext 'subjectAltName=${
        lib.concatMapStringsSep "," (name: "DNS:${name}") servedNames
      }' \
      -keyout $out/key.pem -out $out/certificate.pem
  '';

  # Its directory comes from an environment variable.
  registrySettings = (pkgs.formats.yaml { }).generate "registry.yaml" {
    version = "0.1";
    http = {
      addr = "127.0.0.1:5000";
      secret = "only-for-this-test";
    };
    storage.filesystem = { };
  };

  # Image and chart as scripts/publish publishes them, but only for this kind of processor.
  published =
    pkgs.runCommand "published"
      {
        nativeBuildInputs = [
          pkgs.distribution
          pkgs.kubernetes-helm
          pkgs.skopeo
        ];
      }
      ''
        export HOME=$PWD
        REGISTRY_STORAGE_FILESYSTEM_ROOTDIRECTORY=$PWD/registry registry serve ${registrySettings} &
        until (: < /dev/tcp/127.0.0.1/5000) 2> /dev/null; do sleep 0.1; done
        skopeo --insecure-policy --tmpdir "$PWD" copy --dest-tls-verify=false \
          docker-archive:${image} docker://127.0.0.1:5000/christianhuening/ugreen-csi:${version}
        helm package ${../../deploy/helm/ugreen-csi} --version ${version} --app-version ${version}
        helm push --plain-http ugreen-csi-${version}.tgz oci://127.0.0.1:5000/christianhuening/charts
        kill %1
        mv registry $out
      '';

  # Usage: expect answer-questions FILE ANSWER... Runs a file with commands in a terminal, as somebody who types one answer
  # after the other. A question ends with a colon.
  answerQuestions = pkgs.writeText "answer-questions" ''
    set timeout 60
    # Without a size, `psql` would show even a short output page by page, and wait.
    set stty_init {rows 40 columns 120}
    spawn -noecho zsh -e -o pipefail [lindex $argv 0]
    foreach answer [lrange $argv 1 end] {
      expect {
        -re {: $} { send -- "$answer\r" }
        timeout { exit 124 }
        eof { exit 125 }
      }
    }
    expect {
      timeout { exit 124 }
      eof
    }
    exit [lindex [wait] 3]
  '';

  # The files of this repository that somebody can download from GitHub.
  files = pkgs.linkFarm "files" { "christianhuening/ugreen-csi/main/deploy" = ../../deploy; };

  # Somebody who may use `sudo`, as the guide wants it for the NAS and for the nodes.
  administrator = {
    users.users.admin = {
      isNormalUser = true;
      extraGroups = [ "wheel" ];
      openssh.authorizedKeys.keys = [ snakeOilEd25519PublicKey ];
    };
    # The guide's commands run without a terminal in which somebody could type a password.
    security.sudo.wheelNeedsPassword = false;
  };

  internet = {
    networking.hosts."192.0.2.11" = servedNames;
    security.pki.certificateFiles = [ "${certificate}/certificate.pem" ];
  };
in
{
  nas = {
    imports = [
      administrator
      internet
    ];
    services.openssh.enable = true;
    # One main version older than the database of the example.
    environment.etc."ugreen-csi/old-postgres.tar.gz".source = pkgs.dockerTools.pullImage {
      imageName = "docker.io/library/postgres";
      finalImageTag = "17-alpine";
      imageDigest = "sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325";
      hash = "sha256-+URKBSOwt3YT3drpCq+EksvIzVi/IJtIQpLqRL30fS8=";
    };
  };

  node = {
    imports = [
      administrator
      internet
    ];
  };

  workstation =
    { pkgs, ... }:
    let
      tls = {
        onlySSL = true;
        sslCertificate = "${certificate}/certificate.pem";
        sslCertificateKey = "${certificate}/key.pem";
      };
    in
    {
      programs.zsh.enable = true;
      # Without any special right.
      users.users.owner.isNormalUser = true;
      services.k3s = {
        extraFlags = [ "--write-kubeconfig-mode=644" ];
        images = [
          (pkgs.dockerTools.pullImage {
            imageName = "docker.io/library/busybox";
            finalImageTag = "1.37";
            imageDigest = "sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028";
            hash = "sha256-FXgqXRwaHZmPfGKCRTkWVkLrLHMCFIjqOylkjbuiMm4=";
          })
        ];
      };
      environment = {
        etc."ugreen-csi/answer-questions".source = answerQuestions;
        systemPackages = [
          pkgs.expect
          pkgs.openssl
        ];
      };
      # A key in place of the password that `scp` and `ssh` would ask for.
      programs.ssh.extraConfig = ''
        IdentityFile ${snakeOilEd25519PrivateKey}
        StrictHostKeyChecking accept-new
      '';

      systemd.services.registry = {
        wantedBy = [ "multi-user.target" ];
        environment.REGISTRY_STORAGE_FILESYSTEM_ROOTDIRECTORY = published;
        serviceConfig.ExecStart = "${pkgs.distribution}/bin/registry serve ${registrySettings}";
      };
      services.nginx = {
        enable = true;
        virtualHosts = {
          "ghcr.io" = tls // {
            locations."/".proxyPass = "http://127.0.0.1:5000";
          };
          "raw.githubusercontent.com" = tls // {
            root = files;
          };
        };
      };
    };
}
