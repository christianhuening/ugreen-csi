# The licences of everything in the container image, for its directory /share/licenses/ugreen-csi:
#   LICENSE       of the driver itself
#   THIRD-PARTY   every other package and crate with its version, its licence and the address of its source
#   texts/        the licence texts and copyright notices, copied from those sources
{
  lib,
  runCommand,
  closureInfo,
  fetchurl,
  cargo,
  python3,
  rustc,
  rustPlatform,
  stdenv,
  # The driver, and everything that the image starts.
  driver,
  programs,
  nixpkgsRevision,
  # The packages that can be in the image.
  acl,
  bzip2,
  e2fsprogs,
  glibc,
  gmpxx,
  iptables,
  jansson,
  kmod,
  libarchive,
  libedit,
  libidn2,
  libmnl,
  libnetfilter_conntrack,
  libnfnetlink,
  libnftnl,
  libunistring,
  libxml2,
  ncurses,
  nftables,
  openssl,
  util-linuxMinimal,
  xz,
  zlib,
  zstd,
}:

let
  # The build fails if the image has a store path of a package that is not here.
  packages = [
    acl
    bzip2
    e2fsprogs
    glibc
    # Called xgcc there, but it comes from the same source as stdenv.cc.cc.
    (glibc.libgcc // { pname = "gcc"; })
    gmpxx
    iptables
    jansson
    kmod
    libarchive
    libedit
    # Its other outputs belong to a wrapper that does not know its source.
    libidn2.out
    libmnl
    libnetfilter_conntrack
    libnfnetlink
    libnftnl
    libunistring
    libxml2
    ncurses
    nftables
    openssl
    stdenv.cc.cc
    util-linuxMinimal
    xz
    zlib
    zstd
  ];

  describe = package: {
    inherit (package) version;
    name = package.pname;
    license = lib.concatMapStringsSep ", " lib.licenses.toSPDX (lib.toList package.meta.license);
    address = lib.head (fetchurl.resolveUrl (lib.head package.src.urls));
    source = package.src;
    # Without the context, so that Nix does not build outputs that the image does not have.
    storePaths = map (
      output: builtins.unsafeDiscardStringContext package.${output}.outPath
    ) package.outputs;
  };
in
runCommand "ugreen-csi-licenses"
  {
    nativeBuildInputs = [
      cargo
      python3
      rustPlatform.cargoSetupHook
    ];
    inherit (driver) cargoDeps src;
    description = builtins.toJSON {
      inherit nixpkgsRevision;
      packages = map describe packages;
      closure = "${closureInfo { rootPaths = [ programs ]; }}/store-paths";
      ownStorePaths = map builtins.unsafeDiscardStringContext [
        driver.outPath
        programs.outPath
      ];
      rustLibrary = {
        inherit (rustc) version;
        name = "rust-standard-library";
        license = "MIT OR Apache-2.0";
        address = rustc.src.url;
        source = rustPlatform.rustLibSrc;
      };
    };
    passAsFile = [ "description" ];
  }
  ''
    unpackPhase
    cd "$sourceRoot"
    # The crates whose code is in the program. Macros and build scripts are not.
    cargo tree --offline --locked --edges normal,no-proc-macro --prefix none --format '{p}|{l}|{r}' \
      --target ${stdenv.hostPlatform.rust.rustcTarget} >"$TMPDIR/crates"
    python3 -I ${./licenses.py} "$descriptionPath" "$TMPDIR/crates" "$cargoDepsCopy" "$out"
    cp ${../LICENSE} "$out/LICENSE"
  ''
