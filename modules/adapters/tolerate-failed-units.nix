# The one judgement of a switch-to-configuration status 4 with the target selected:
#   tolerate <ERE> <switch log> <user-manager snapshot>      exit 0 (and one log line) when the switch's own report and the
# machine's state both show that nothing but tolerated job instances and vanished user managers failed. Otherwise exit 1,
# and the activation is a failure (rollback, then the receiver's one retry).
#
# What a status 4 may consist of, and nothing else (EN1 2026-11-05: tolerated job instances; NL1 2026-11-05 after RV1's
# review: user managers that went away during the switch, and the log as the second proof):
#   1. failure lines of the switch's stderr (`Failed `, `Unable `, `warning: `, `Error`, `error`, `Caused by`), by POSITION:
#      a. inside the block of a FAILED user activation (from "reloading user units for <name>..." to "warning: user
#         activation for <name> failed"; whatever that user's child printed: "Error: Failed to open dbus connection",
#         "Caused by:", "Failed to reload user unit ..", "warning: the following user units failed: ..") they belong to
#         that user, whose manager must then be gone (inactive or not loaded), stopping (deactivating) or a NEW instance
#         (another InvocationID than in the snapshot taken before the switch, or none there);
#      b. everywhere else (also in a block that did not end with that user's warning) they must name units, and every
#         unit must match <ERE>: "Failed to <verb> <unit>[: ..]" and "warning: the following units failed: <a>, <b>";
#         a failure line that names no unit ("Unable to list users", "warning: failed to stat ..") or a unit outside
#         <ERE> (sysinit-reactivation.target, any host unit) decides against;
#   2. every currently failed system unit matches <ERE>;
#   3. at least one of these explains the 4 (a failed user activation, a tolerated unit in the log, a failed tolerated
#      unit): an unexplained status 4 is a failure.
# An empty <ERE> tolerates no unit. A missing or empty log is no proof: refused. Every question to systemd must be
# answered: a `list-units --failed` or `show` that fails, a `show` without its ActiveState line, and a snapshot without
# its completion line (user-managers.nix) refuse, never read as "nothing failed" or "the manager is gone" (RV1 review 2).
# NIXDEPLOY_SYSTEMCTL and NIXDEPLOY_ID override systemctl and id (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-tolerate-failed-units" ''
  set -u
  re="''${1:-}"
  log="''${2:-}"
  snapshot="''${3:-/dev/null}"
  systemctl="''${NIXDEPLOY_SYSTEMCTL:-${pkgs.systemd}/bin/systemctl}"
  id="''${NIXDEPLOY_ID:-${pkgs.coreutils}/bin/id}"
  grep=${pkgs.gnugrep}/bin/grep
  sed=${pkgs.gnused}/bin/sed
  awk=${pkgs.gawk}/bin/awk
  sort=${pkgs.coreutils}/bin/sort
  head=${pkgs.coreutils}/bin/head
  tr=${pkgs.coreutils}/bin/tr
  say() { echo "nixdeploy: nixos: $*" >&2; }
  tolerated() { [ -n "$re" ] && printf '%s\n' "$1" | $grep -qE "$re"; }

  [ -n "$log" ] && [ -s "$log" ] || { say "status 4 without a complete switch log: not tolerated"; exit 1; }

  # FAILED <name>: a failed user activation; UNIT <name>: a unit a failure line outside those blocks names;
  # OTHER <line>: a failure line outside those blocks that names no unit
  verdict="$($awk '
    function judge(line,   rest, n, i, parts) {
      if (line !~ fail) return
      if (line ~ /^warning: the following units failed: /) {
        rest = line; sub(/^warning: the following units failed: /, "", rest)
        n = split(rest, parts, /, /); for (i = 1; i <= n; i++) print "UNIT " parts[i]; return
      }
      if (line ~ /^Failed to [a-z]+ [^ ]+(: .*)?$/) {
        rest = line; sub(/^Failed to [a-z]+ /, "", rest); sub(/: .*$/, "", rest); print "UNIT " rest; return
      }
      print "OTHER " line
    }
    function flush(   i) { for (i = 1; i <= n; i++) judge(buf[i]); n = 0; cur = "" }
    BEGIN { fail = "^(Failed |Unable |warning: |Error|error|Caused by)"; n = 0; cur = "" }
    /^reloading user units for .*\.\.\.$/ {
      flush(); cur = $0; sub(/^reloading user units for /, "", cur); sub(/\.\.\.$/, "", cur); next
    }
    /^warning: user activation for .* failed$/ {
      u = $0; sub(/^warning: user activation for /, "", u); sub(/ failed$/, "", u)
      if (cur == u) { n = 0; cur = "" } else { flush() }
      print "FAILED " u; next
    }
    /^restarting sysinit-reactivation\.target$/ { flush(); next }
    cur != "" { buf[++n] = $0; next }
    { judge($0) }
    END { flush() }
  ' "$log")"
  users="$(printf '%s\n' "$verdict" | $sed -n 's/^FAILED //p' | $sort -u)"
  units="$(printf '%s\n' "$verdict" | $sed -n 's/^UNIT //p' | $sort -u)"
  others="$(printf '%s\n' "$verdict" | $sed -n 's/^OTHER //p')"

  if [ -n "$others" ]; then
    say "status 4 with failures that name no unit: $(printf '%s' "$others" | $head -n 3 | $tr '\n' ' ')"
    exit 1
  fi
  for unit in $units; do
    tolerated "$unit" || { say "status 4: $unit failed and is not a tolerated job instance"; exit 1; }
  done

  listing="$("$systemctl" list-units --failed --plain --no-legend --no-pager)" \
    || { say "status 4: systemctl list-units --failed failed, the failed units are unknown: not tolerated"; exit 1; }
  failed="$(printf '%s\n' "$listing" | $awk 'NF {print $1}')"
  for unit in $failed; do
    tolerated "$unit" || { say "status 4 with the failed unit $unit, which is not a tolerated job instance"; exit 1; }
  done

  gone=""
  if [ -n "$users" ] && ! $grep -qx 'complete' "$snapshot" 2>/dev/null; then
    say "user activations failed ($(printf '%s ' $users)) and the snapshot of the managers before the switch is incomplete: not tolerated"
    exit 1
  fi
  for user in $users; do
    uid="$("$id" -u "$user" 2>/dev/null)" || { say "user activation for $user failed and $user has no uid"; exit 1; }
    unit="user@$uid.service"
    shown="$("$systemctl" show -p ActiveState -p InvocationID "$unit")" \
      || { say "user activation for $user failed and systemctl show $unit failed: not tolerated"; exit 1; }
    state="$(printf '%s\n' "$shown" | $sed -n 's/^ActiveState=//p')"
    now="$(printf '%s\n' "$shown" | $sed -n 's/^InvocationID=//p')"
    [ -n "$state" ] || { say "user activation for $user failed and systemctl show $unit named no ActiveState: not tolerated"; exit 1; }
    before="$($awk -v u="$unit" '$1 == u {print $2}' "$snapshot")"
    case "$state" in
      inactive|deactivating) gone="$gone $user ($state)" ;;
      active|activating|reloading)
        if [ -n "$now" ] && [ "$now" != "$before" ]; then
          gone="$gone $user (a new manager)"
        else
          say "user activation for $user failed while its manager $unit kept running: a real failure"
          exit 1
        fi ;;
      *) say "user activation for $user failed and its manager $unit is $state"; exit 1 ;;
    esac
  done

  if [ -z "$users" ] && [ -z "$units" ] && [ -z "$failed" ]; then
    say "status 4 that neither the switch log nor the failed units explain: not tolerated"
    exit 1
  fi
  instances="$(printf '%s\n' $units $failed | $awk 'NF' | $sort -u | $tr '\n' ' ')"
  instances="''${instances% }" gone="''${gone# }"
  say "switch-to-configuration exited 4, and only tolerated job instances (''${instances:-none}) and user managers that stopped or were replaced during the switch (''${gone:-none}) failed -- counted as success"
  exit 0
''
