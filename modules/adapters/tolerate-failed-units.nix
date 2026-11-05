# Exit 0 when the activation's status 4 is only tolerated job-instance units failing:
# `tolerate <ERE> ` succeeds iff the regex is non-empty and the set of currently failed units
# is non-empty and every one matches. NIXDEPLOY_SYSTEMCTL overrides systemctl (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-tolerate-failed-units" ''
  set -u
  re="''${1:-}"
  [ -n "$re" ] || exit 1
  failed="$(''${NIXDEPLOY_SYSTEMCTL:-${pkgs.systemd}/bin/systemctl} list-units --failed --plain --no-legend --no-pager | ${pkgs.gawk}/bin/awk '{print $1}')"
  [ -n "$failed" ] || exit 1
  if printf '%s\n' "$failed" | ${pkgs.gnugrep}/bin/grep -qvE "$re"; then exit 1; fi
  echo "nixdeploy: nixos: switch-to-configuration exited 4 but only tolerated job-instance units failed -- counted as success: $(printf '%s' "$failed" | tr '\n' ' ')" >&2
  exit 0
''
