# Whether a switch-to-configuration status 4 is only a per-user reload that failed because that
# user's manager went away during the switch (2026-11-05, Vultr: a root ssh session ended, logind
# stopped user@0 while switch-to-configuration was "reloading user units for root", the child
# could not reach /run/user/0/bus, "warning: user activation for root failed", status 4). The
# system's own activation was complete; the stopped manager has nothing left to reload, and a
# manager that starts again reads the new configuration by itself.
#
#   switch <target> <work>         runs `<target>/bin/switch-to-configuration switch` and exits with its status. Before it
#                                  writes the snapshot to <work>/managers; the switch's stderr goes to the FILE
#                                  <work>/switch.log only and is passed to stderr (the journal) after the switch returned.
#                                  A file, not a pipe: nothing waits for an end of file that a descendant still holding
#                                  stderr would keep away, and the log is complete when the switch is. If the file cannot
#                                  be made, the switch runs with its stderr as before and no log exists (judge refuses).
#                                  stdout stays stdout.
#   snapshot                       "<unit> <InvocationID>" of every running user@ manager
#   judge <log> <snapshot> [<ERE>] after a status 4 with the target selected: exit 0 (and one log line) iff
#     1. the log exists, and names at least one failed user activation ("warning: user activation for <name> failed");
#     2. every failure line of the log (one that starts "Failed ", "Unable ", "warning: ", "Error", "error",
#        "Caused by") belongs to a FAILED user activation, by position: switch-to-configuration-ng prints
#        "reloading user units for <name>..." and runs that user's child, whose output follows (e.g. "Error: Failed to
#        open dbus connection", "Caused by:", the indented cause), and closes it with "warning: user activation for
#        <name> failed". Lines of a block that is not closed by the warning for the same user (a user activation
#        that succeeded, the next block, "restarting sysinit-reactivation.target", the end of the log) count as
#        system lines like everything outside a block; any failure line among them decides against;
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
      if : > "$work/switch.log" 2>/dev/null; then
        "$target/bin/switch-to-configuration" switch 2> "$work/switch.log"
        status=$?
        ${pkgs.coreutils}/bin/cat "$work/switch.log" >&2 || true
      else
        say "cannot write $work/switch.log: the switch runs without it, a status 4 is not judged"
        ${pkgs.coreutils}/bin/rm -f -- "$work/switch.log"
        "$target/bin/switch-to-configuration" switch
        status=$?
      fi
      exit "$status" ;;
    judge) ;;
    *) say "user-managers: usage: switch <target> <work> | snapshot | judge <log> <snapshot> [<ERE>]"; exit 2 ;;
  esac

  log="''${2:?judge needs the switch log}"
  snapshot="''${3:?judge needs the snapshot}"
  re="''${4:-}"

  [ -s "$log" ] || { say "no complete switch log ($log): a status 4 is not judged"; exit 1; }

  # FAILED <name> for every user activation that failed; OTHER <line> for every failure line that is not inside the
  # block of a failed user activation (blocks are buffered until it is known how they end)
  verdict="$($awk '
    function flush(   i) { for (i = 1; i <= n; i++) if (buf[i] ~ fail) print "OTHER " buf[i]; n = 0; cur = "" }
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
    $0 ~ fail { print "OTHER " $0 }
    END { flush() }
  ' "$log")"
  users="$(printf '%s\n' "$verdict" | $sed -n 's/^FAILED //p' | $sort -u)"
  others="$(printf '%s\n' "$verdict" | $sed -n 's/^OTHER //p')"
  [ -n "$users" ] || exit 1
  if [ -n "$others" ]; then
    say "status 4 also has failures outside the failed user activations: $(printf '%s' "$others" | $head -n 3 | $tr '\n' ' ')"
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
