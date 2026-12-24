# The one place this derivation is defined. Two things reach it: flake.nix's
# `packages.<system>.nixdeploy` output, and `nixdeploy.receiver.package`'s own default in
# modules/default.nix -- which is what puts the binary at an absolute store path inside the
# scheduled unit a backend adapter renders. A second copy of this expression, one per
# consumer, is how a fleet ends up running a receiver other than the one its checks name.
#
# Nothing is compiled here: the binary is the released static build of the code repository
# corbet-forge/cidd, directory cdpl/ (releases up to 0.2.0: corbet-infra/cdpl), fetched by version and
# checksum. Its tests run there, on every push and before a release.
#
# The version, the download address and the checksum are in ./pins.json, moved by the dependency bot when cidd publishes a release
# (the sha256 is the release's SHA256SUMS line for the asset); nobody writes them by hand.
{ lib, stdenvNoCC, fetchurl }:
let
  pin = (builtins.fromJSON (builtins.readFile ./pins.json)).cdpl;
in
stdenvNoCC.mkDerivation {
  pname = "nixdeploy";
  inherit (pin) version;

  src = fetchurl {
    inherit (pin) url sha256;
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
