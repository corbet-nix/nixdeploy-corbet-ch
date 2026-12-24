# The one place this derivation is defined. Two things reach it: flake.nix's
# `packages.<system>.nixdeploy` output, and `nixdeploy.receiver.package`'s own default in
# modules/default.nix -- which is what puts the binary at an absolute store path inside the
# scheduled unit a backend adapter renders. A second copy of this expression, one per
# consumer, is how a fleet ends up running a receiver other than the one its checks name.
#
# Nothing is compiled here: the binary is the released static build of the code repository
# corbet-forge/cidd, directory cdpl/ (releases up to 0.2.0: corbet-infra/cdpl), fetched by version and
# checksum. Its tests run there, on every push and before a release. To move to a new release,
# change `version` and `hash`: the hash is the release's SHA256SUMS line for the asset, as SRI:
#
#   v=0.3.1; nix hash convert --hash-algo sha256 --to sri "$(curl -fsSL \
#     "https://git.corbet.ch/corbet-forge/cidd/releases/download/cdpl-v$v/SHA256SUMS" \
#     | awk -v a="nixdeploy-v$v-x86_64-unknown-linux-musl" '$2 == a || $2 == "*" a {print $1}')"
{ lib, stdenvNoCC, fetchurl }:
let
  version = "0.3.1";
  target = "x86_64-unknown-linux-musl";
in
stdenvNoCC.mkDerivation {
  pname = "nixdeploy";
  inherit version;

  src = fetchurl {
    url = "https://git.corbet.ch/corbet-forge/cidd/releases/download/cdpl-v${version}/nixdeploy-v${version}-${target}";
    hash = "sha256-YttADGNJYJNYjPsAnO8qh9zTpiDCYCApkHs1i+J1ULo=";
  };

  dontUnpack = true;
  dontBuild = true;
  # the binary stays byte-identical to the release (static: nothing to patch, already stripped)
  dontFixup = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 $src $out/bin/nixdeploy
    runHook postInstall
  '';

  meta = {
    description = "Publisher and receiver in one binary: `nixdeploy publish` signs a manifest naming what each machine should run; `nixdeploy receive` sizes that change against its OWN store from narinfo metadata and refuses what would not survive activation, reporting a typed outcome (the released binary of corbet-forge/cidd)";
    homepage = "https://git.corbet.ch/corbet-forge/cidd";
    license = lib.licenses.lgpl3Only;
    mainProgram = "nixdeploy";
    platforms = [ "x86_64-linux" ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
