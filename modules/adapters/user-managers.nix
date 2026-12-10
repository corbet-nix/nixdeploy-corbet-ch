# The switch-to-configuration run of the nixos adapter, with what a status 4 is judged by afterwards
# (tolerate-failed-units.nix): the switch's stderr in a file, and the user managers that ran before it. The case behind it
# (an earlier failure on a small cloud node): a root ssh session ended, logind stopped user@0 while switch-to-configuration was "reloading user
# units for root", the child could not reach /run/user/0/bus, "warning: user activation for root failed", status 4; the
# system's activation was complete, and a manager that starts again reads the new configuration by itself.
#
#   switch <target> <work>   runs `<target>/bin/switch-to-configuration switch` and exits with its status. Before it
#                            writes the snapshot to <work>/managers; the switch's stderr goes to the FILE <work>/switch.log,
#                            and `tail -f --pid=<switch>` follows that file onto stderr (the journal) while the switch runs,
#                            so a wedged switch is visible and a killed run keeps what it printed. A file, not a pipe:
#                            nothing waits for an end of file that a descendant still holding stderr would keep away (tail
#                            ends with the switch's pid), and the log is complete when the switch is. If the file cannot be
#                            made, the switch runs with its stderr as before and no log exists (a status 4 is then not
#                            tolerated). stdout stays stdout.
#   snapshot                 "<unit> <InvocationID>" of every running user@ manager, then the line "complete"; a
#                            systemctl call that fails (or a manager whose ActiveState is not reported) ends it without
#                            that line and with status 1, and the judgement refuses an incomplete snapshot
# NIXDEPLOY_SYSTEMCTL overrides systemctl (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-user-managers" ''
  set -u
  systemctl="''${NIXDEPLOY_SYSTEMCTL:-${pkgs.systemd}/bin/systemctl}"
  awk=${pkgs.gawk}/bin/awk
  say() { echo "nixdeploy: nixos: $*" >&2; }
  # every running user@ manager as "<unit> <InvocationID>", then "complete"; status 1 (and no "complete") when systemd
  # does not answer a question
  snapshot() {
    local listing unit shown state invocation
    listing="$("$systemctl" list-units --type=service --all --plain --no-legend --no-pager 'user@*.service')" || return 1
    for unit in $(printf '%s\n' "$listing" | $awk 'NF {print $1}'); do
      shown="$("$systemctl" show -p ActiveState -p InvocationID "$unit")" || return 1
      state="$(printf '%s\n' "$shown" | ${pkgs.gnused}/bin/sed -n 's/^ActiveState=//p')"
      invocation="$(printf '%s\n' "$shown" | ${pkgs.gnused}/bin/sed -n 's/^InvocationID=//p')"
      [ -n "$state" ] || return 1
      if [ "$state" = active ] && [ -n "$invocation" ]; then echo "$unit $invocation"; fi
    done
    echo complete
  }

  case "''${1:-}" in
    snapshot) snapshot; exit $? ;;
    switch)
      target="''${2:?switch needs the target}"
      work="''${3:?switch needs the work directory}"
      # an incomplete snapshot only costs the user-manager judgement later (no "complete" line); the switch runs anyway
      snapshot > "$work/managers" || say "the snapshot of the user managers is incomplete: a failed user activation will not be tolerated"
      if : > "$work/switch.log" 2>/dev/null; then
        "$target/bin/switch-to-configuration" switch 2> "$work/switch.log" &
        switch=$!
        ${pkgs.coreutils}/bin/tail -n +1 -f --pid="$switch" "$work/switch.log" >&2 &
        follower=$!
        wait "$switch"
        status=$?
        # tail notices the pid's end within a second and prints what is left; if it could not follow, print the log now
        wait "$follower" || ${pkgs.coreutils}/bin/cat "$work/switch.log" >&2 || true
      else
        say "cannot write $work/switch.log: the switch runs without it, a status 4 is not judged"
        ${pkgs.coreutils}/bin/rm -f -- "$work/switch.log"
        "$target/bin/switch-to-configuration" switch
        status=$?
      fi
      exit "$status" ;;
    *) say "user-managers: usage: switch <target> <work> | snapshot"; exit 2 ;;
  esac
''
