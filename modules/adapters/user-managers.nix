# The switch-to-configuration run of the nixos adapter, with what a status 4 is judged by afterwards
# (tolerate-failed-units.nix): the switch's stderr in a file, and the user managers that ran before it. The case behind it
# (2026-11-05, Vultr): a root ssh session ended, logind stopped user@0 while switch-to-configuration was "reloading user
# units for root", the child could not reach /run/user/0/bus, "warning: user activation for root failed", status 4; the
# system's activation was complete, and a manager that starts again reads the new configuration by itself.
#
#   switch <target> <work>   runs `<target>/bin/switch-to-configuration switch` and exits with its status. Before it
#                            writes the snapshot to <work>/managers; the switch's stderr goes to the FILE <work>/switch.log
#                            only and is passed to stderr (the journal) after the switch returned. A file, not a pipe:
#                            nothing waits for an end of file that a descendant still holding stderr would keep away, and
#                            the log is complete when the switch is. If the file cannot be made, the switch runs with its
#                            stderr as before and no log exists (a status 4 is then not tolerated). stdout stays stdout.
#   snapshot                 "<unit> <InvocationID>" of every running user@ manager
# NIXDEPLOY_SYSTEMCTL overrides systemctl (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-user-managers" ''
  set -u
  systemctl="''${NIXDEPLOY_SYSTEMCTL:-${pkgs.systemd}/bin/systemctl}"
  awk=${pkgs.gawk}/bin/awk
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
    *) say "user-managers: usage: switch <target> <work> | snapshot"; exit 2 ;;
  esac
''
