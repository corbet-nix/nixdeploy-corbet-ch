# modules/adapters/user-managers.nix against a fake systemctl: the switch runs, its status comes through, its stderr lands
# in the log file and afterwards on stderr, its stdout stays stdout, the user managers are noted before it, and without a
# writable log the switch still runs (and no log exists). What a status 4 is judged by is checked in
# checks/tolerate-failed-units.nix.
{ pkgs, ... }:
let
  managers = import ../modules/adapters/user-managers.nix { inherit pkgs; };
  tolerate = import ../modules/adapters/tolerate-failed-units.nix { inherit pkgs; };
  ng = pkgs.lib.getExe pkgs.switch-to-configuration-ng;

  # what ng's user child prints when the user's bus refuses: "Error: Failed to open dbus connection", "Caused by:" and the
  # indented cause; checked here so that a changed message shows up as a failing build, not as a silently stale fixture
  ngChildRefused = pkgs.runCommand "ng-user-switch-bus-refused" { nativeBuildInputs = [ pkgs.python3 ]; } ''
    mkdir rt
    python3 -I -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' rt/bus
    status=0
    env -i XDG_RUNTIME_DIR=$PWD/rt __NIXOS_SWITCH_TO_CONFIGURATION_PARENT_EXE="$(readlink -f ${ng})" \
      TOPLEVEL=/nix/store/x OLD_TOPLEVEL=/nix/store/y NIXOS_ACTION=switch ${ng} > /dev/null 2> $out || status=$?
    [ "$status" != 0 ] || { echo "ng's user child succeeded against a refusing bus"; exit 1; }
    grep -qx 'Error: Failed to open dbus connection' $out || { echo "ng's message changed:"; cat $out; exit 1; }
    grep -q 'Connection refused' $out || { echo "ng's cause changed:"; cat $out; exit 1; }
  '';

  # state in $FAKE: units (list-units of user@), failed (list-units --failed), show-<unit> (show output)
  fakeSystemctl = pkgs.writeShellScript "fake-systemctl" ''
    case "$*" in
      *"--failed"*) cat "$FAKE/failed" 2>/dev/null ;;
      list-units*) cat "$FAKE/units" 2>/dev/null ;;
      show*) for u; do :; done; cat "$FAKE/show-$u" 2>/dev/null || printf 'ActiveState=inactive\nInvocationID=\n' ;;
    esac
  '';
  # a NixOS closure stand-in: its switch prints ng's parent lines around ng's real child output on stderr, one line on
  # stdout, and exits with $FAKE_STATUS (4 by default)
  fakeTarget = pkgs.runCommand "fake-target" { } ''
    mkdir -p $out/bin
    cat > $out/bin/switch-to-configuration <<'EOF'
    #!${pkgs.bash}/bin/bash
    echo "to stdout"
    printf '%s\n' "activating the configuration..." "setting up /etc..." "reloading user units for root..." >&2
    cat ${ngChildRefused} >&2
    printf '%s\n' "warning: user activation for root failed" "restarting sysinit-reactivation.target" >&2
    exit "''${FAKE_STATUS:-4}"
    EOF
    chmod +x $out/bin/switch-to-configuration
  '';
in
pkgs.runCommand "nixdeploy-user-managers" { } ''
  export NIXDEPLOY_SYSTEMCTL=${fakeSystemctl} FAKE=$TMPDIR/fake
  fail() { echo "FAIL: $*"; exit 1; }
  reset() { rm -rf "$FAKE"; mkdir -p "$FAKE"; : > "$FAKE/failed"; : > "$FAKE/units"; }
  manager() { printf 'ActiveState=%s\nInvocationID=%s\n' "$2" "$3" > "$FAKE/show-user@$1.service"; }

  # switch: the status comes through; stderr lands in the log AND (afterwards) on stderr; stdout stays stdout
  reset; manager 0 active aaaa; printf 'user@0.service loaded active running x\n' > "$FAKE/units"
  mkdir work; status=0
  ${managers} switch ${fakeTarget} work > out 2> err || status=$?
  [ "$status" = 4 ] || fail "switch: status $status, want 4"
  grep -qx 'Error: Failed to open dbus connection' work/switch.log || fail "switch: the child's stderr is not in the log"
  grep -qx 'warning: user activation for root failed' err || fail "switch: stderr not passed on"
  grep -qx 'to stdout' out || fail "switch: stdout not passed on"
  ! grep -q 'to stdout' work/switch.log || fail "switch: stdout must not be judged"
  grep -qx 'user@0.service aaaa' work/managers || fail "switch: snapshot missing"
  # the two halves fit: what this switch wrote is what the judgement reads (root's manager gone meanwhile)
  manager 0 inactive ""
  ${tolerate} "" work/switch.log work/managers 2>/dev/null || fail "switch then judge: a gone manager is tolerated"
  manager 0 active aaaa
  ! ${tolerate} "" work/switch.log work/managers 2>/dev/null || fail "switch then judge: the same manager is not"
  FAKE_STATUS=0 ${managers} switch ${fakeTarget} work > /dev/null 2>&1 || fail "switch: status 0 must come through"
  rm -f work/switch.log; chmod a-w work; status=0
  ${managers} switch ${fakeTarget} work > /dev/null 2>&1 || status=$?
  [ "$status" = 4 ] && [ ! -e work/switch.log ] || fail "switch without a writable log: the switch runs, no log"
  chmod u+w work

  echo ok; touch $out
''
