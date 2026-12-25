# Every release in ../pins.json is really downloaded and compared with its checksum: the dependency bot writes both, and a wrong one
# must turn this repository red before the proposal can merge. The name carries the version, so a new release is always fetched.
{ pkgs }:
let
  pins = builtins.fromJSON (builtins.readFile ../pins.json);
  # A file in the package registry is moved only when its entry names the repository whose releases carry the checksums.
  unmoved = builtins.filter (name: builtins.match "https://[^/]+/api/packages/.*" pins.${name}.url != null && !(pins.${name} ? releases))
    (builtins.attrNames pins);
in
assert pkgs.lib.assertMsg (unmoved == [ ]) "pins.json: a registry entry names no \"releases\" repository: ${toString unmoved}";
pkgs.runCommand "released-pins"
{
  files = builtins.attrValues (builtins.mapAttrs (name: pin: pkgs.fetchurl { name = "${name}-${pin.version}"; inherit (pin) url sha256; }) pins);
} "touch $out"
