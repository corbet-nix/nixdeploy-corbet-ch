# Every release in ../pins.json is really downloaded and compared with its checksum: the dependency bot writes both, and a wrong one
# must turn this repository red before the proposal can merge. The name carries the version, so a new release is always fetched.
{ pkgs }:
pkgs.runCommand "released-pins"
{
  files = builtins.attrValues (builtins.mapAttrs (name: pin: pkgs.fetchurl { name = "${name}-${pin.version}"; inherit (pin) url sha256; })
    (builtins.fromJSON (builtins.readFile ../pins.json)));
} "touch $out"
