{ pkgs, ... }:
let
  tolerate = import ../modules/adapters/tolerate-failed-units.nix { inherit pkgs; };
  fake = list: pkgs.writeShellScript "fake-systemctl" "printf '%s' ${pkgs.lib.escapeShellArg list}";
in
pkgs.runCommand "nixdeploy-tolerate-failed-units" { } ''
  re='^fleet-(publish|render)@[0-9a-f]{40}\.service$'
  a=fleet-publish@$(printf 'a%.0s' $(seq 40)).service
  b=fleet-render@$(printf 'b%.0s' $(seq 40)).service
  run() { NIXDEPLOY_SYSTEMCTL="$1" ${tolerate} "$2" 2>/dev/null; }
  run ${fake ""} "$re" && { echo "empty list must not tolerate"; exit 1; }
  run ${fake "x"} "" && { echo "empty regex must not tolerate"; exit 1; }
  run ${fake "fleet-publish@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.service loaded failed failed x\n"} "$re" || { echo "all matching must tolerate"; exit 1; }
  run ${fake "fleet-publish@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.service loaded failed failed x\nsshd.service loaded failed failed y\n"} "$re" && { echo "one non-matching must fail"; exit 1; }
  run ${fake "sshd.service loaded failed failed y\n"} "$re" && { echo "non-matching must fail"; exit 1; }
  echo ok; touch $out
''
