# Whether a switch-to-configuration status 4 is only a per-user reload that failed because that
# user's manager went away during the switch (2026-11-05, Vultr: a root ssh session ended, logind
# stopped user@0 while switch-to-configuration was "reloading user units for root", the child
# could not reach /run/user/0/bus, "warning: user activation for root failed", status 4). The
# system's own activation was complete; the stopped manager has nothing left to reload, and a
# manager that starts again reads the new configuration by itself.
#
#   switch <target> <work>         runs `<target>/bin/switch-to-configuration switch` and exits with its status; before it
#                                  writes the snapshot to <work>/managers, and the switch's stderr goes to <work>/switch.log
#                                  as well as to stderr (`tee -p` keeps reading when its own stderr breaks, so the switch
#                                  never meets a broken pipe); stdout stays stdout
#   snapshot                       "<unit> <InvocationID>" of every running user@ manager
#   judge <log> <snapshot> [<ERE>] after a status 4 with the target selected: exit 0 (and one log line) iff
#     1. the switch's output names at least one failed user activation ("warning: user activation for <name> failed");
#     2. every other failure line of that output belongs to a user activation ("user unit ...", a path under
#        /run/user/<uid>, nixos-activation.service, the user manager's own unit): any other "Failed ..",
#        "Unable ..", "warning: ..", "Error .." line is a system failure and decides against;
#     3. the manager of each such user is gone (inactive or not loaded), stopping (deactivating), or a NEW one
#        (another InvocationID than in the snapshot, or none there): the manager the switch failed to reach is
#        not the one running now. A manager that is still the same one failed for real;
#     4. no system unit is failed, except units matching the tolerated regex (nixdeploy.nixos.tolerateFailedUnits).
# NIXDEPLOY_SYSTEMCTL and NIXDEPLOY_ID override systemctl and id (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-user-managers" ''
  set -u
  systemctl="''${NIXDEPLOY_SYSTEMCTL:-${pkgs.systemd}/bin/systemctl}"
  id="''${NIXDEPLOY_ID:-${pkgs.coreutils}/bin/id}"
  grep=${pkgs.gnugrep}/bin/grep
  sed=${pkgs.gnused}/bin/sed
  awk=${pkgs.gawk}/bin/awk
  sort=${pkgs.coreutils}/bin/sort
  head=${pkgs.coreutils}/bin/head
  tr=${pkgs.coreutils}/bin/tr
  say() { echo "nixdeploy: nixos: $*" >&2; }
  # "<unit> <ActiveState> <InvocationID>" of one unit (InvocationID may be empty)
  show() {
    "$systemctl" show -p ActiveState -p InvocationID "$1" 2>/dev/null \
      | $awk -F= -v u="$1" '$1 == "ActiveState" {s = $2} $1 == "InvocationID" {i = $2} END {print u, (s == "" ? "inactive" : s), i}'
  }

  snapshot() {
    "$systemctl" list-units --type=service --all --plain --no-legend --no-pager 'user@*.service' 2>/dev/null \
      | $awk '{print $1}' | while read -r unit; do
          [ -n "$unit" ] || continue
          set -- $(show "$unit")
          if [ "$2" = active ] && [ -n "''${3:-}" ]; then echo "$unit $3"; fi
        done
    return 0
  }

  case "''${1:-}" in
    snapshot) snapshot; exit 0 ;;
    switch)
      target="''${2:?switch needs the target}"
      work="''${3:?switch needs the work directory}"
      snapshot > "$work/managers" 2>/dev/null || true
      { "$target/bin/switch-to-configuration" switch 2>&1 1>&3 3>&- | ${pkgs.coreutils}/bin/tee -p "$work/switch.log" >&2; } 3>&1
      exit "''${PIPESTATUS[0]}" ;;
    judge) ;;
    *) say "user-managers: usage: switch <target> <work> | snapshot | judge <log> <snapshot> [<ERE>]"; exit 2 ;;
  esac

  log="''${2:?judge needs the switch log}"
  snapshot="''${3:?judge needs the snapshot}"
  re="''${4:-}"

  users="$($sed -n 's/^warning: user activation for \(.*\) failed$/\1/p' "$log" | $sort -u)"
  [ -n "$users" ] || exit 1

  others="$($grep -E '^(warning: |Failed |Unable |Error|error)' "$log" \
    | $grep -vE '^warning: user activation for .* failed$' \
    | $grep -vE 'user unit |/run/user/[0-9]+|nixos-activation\.service|user@[0-9]+\.service' || true)"
  if [ -n "$others" ]; then
    say "status 4 also has other failures than user activations: $(printf '%s' "$others" | $head -n 3 | $tr '\n' ' ')"
    exit 1
  fi

  gone=""
  for user in $users; do
    uid="$("$id" -u "$user" 2>/dev/null)" || { say "user activation for $user failed and $user has no uid"; exit 1; }
    unit="user@$uid.service"
    set -- $(show "$unit")
    state="$2" now="''${3:-}"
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

  failed="$("$systemctl" list-units --failed --plain --no-legend --no-pager | $awk '{print $1}')"
  if [ -n "$failed" ]; then
    if [ -z "$re" ] || printf '%s\n' "$failed" | $grep -qvE "$re"; then
      say "status 4 with failed system units: $(printf '%s' "$failed" | $tr '\n' ' ')"
      exit 1
    fi
  fi

  say "switch-to-configuration exited 4 only because user activations failed whose managers stopped or were replaced during the switch:$gone -- counted as success"
  exit 0
''
