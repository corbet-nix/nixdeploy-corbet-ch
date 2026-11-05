# modules/adapters/user-managers.nix against a fake systemctl and id. The switch output it judges is built from the REAL
# switch-to-configuration-ng: its user-scope child is run at build time against a bus socket that refuses connections (the
# state of /run/user/<uid>/bus while logind stops that user's manager), and the parent's own lines around it are the
# strings ng prints (`reloading user units for <name>...`, `warning: user activation for <name> failed`,
# `restarting sysinit-reactivation.target`). A switch output that no real ng prints proves nothing (RV1, 2026-11-05).
{ pkgs, ... }:
let
  managers = import ../modules/adapters/user-managers.nix { inherit pkgs; };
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
  fakeId = pkgs.writeShellScript "fake-id" ''
    case "$2" in root) echo 0 ;; alice) echo 1000 ;; *) exit 1 ;; esac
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
  export NIXDEPLOY_SYSTEMCTL=${fakeSystemctl} NIXDEPLOY_ID=${fakeId} FAKE=$TMPDIR/fake
  fail() { echo "FAIL: $*"; exit 1; }
  reset() { rm -rf "$FAKE"; mkdir -p "$FAKE"; : > "$FAKE/failed"; : > "$FAKE/units"; }
  manager() { printf 'ActiveState=%s\nInvocationID=%s\n' "$2" "$3" > "$FAKE/show-user@$1.service"; }
  log=$TMPDIR/switch.log snap=$TMPDIR/managers
  # block <name> [failed]: ng's lines for one user activation, the failed one with the real child output
  block() {
    echo "reloading user units for $1..."
    if [ "''${2:-}" = failed ]; then cat ${ngChildRefused}; echo "warning: user activation for $1 failed"; fi
  }
  judge() { ${managers} judge "$log" "$snap" "''${1:-}" 2>/dev/null; }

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
  cp work/switch.log real.log
  FAKE_STATUS=0 ${managers} switch ${fakeTarget} work > /dev/null 2>&1 || fail "switch: status 0 must come through"
  rm -f work/switch.log; chmod a-w work; status=0
  ${managers} switch ${fakeTarget} work > /dev/null 2>&1 || status=$?
  [ "$status" = 4 ] && [ ! -e work/switch.log ] || fail "switch without a writable log: the switch runs, no log"
  chmod u+w work

  # judge, on the real output the switch above wrote
  reset; echo 'user@0.service aaaa' > "$snap"; cp real.log "$log"
  manager 0 inactive ""; judge || fail "the real ng output, the manager gone: success"
  manager 0 deactivating aaaa; judge || fail "the manager stopping: success"
  manager 0 active bbbb; judge || fail "a new manager (another InvocationID): success"
  manager 0 active aaaa; judge && fail "the same manager still running: a real failure"
  : > "$snap"; manager 0 active cccc; judge || fail "a manager started during the switch: success"
  echo 'user@0.service aaaa' > "$snap"; manager 0 inactive ""

  { block root failed; echo "restarting sysinit-reactivation.target"; echo "Failed to restart foo.service: Unit foo.service failed."; } > "$log"
  judge && fail "a system unit that failed to restart after the user phase: a real failure"
  { block root failed; echo "restarting sysinit-reactivation.target"; echo "warning: the following units failed: foo.service"; } > "$log"
  judge && fail "failed units in the summary: a real failure"
  { block alice; echo "Failed to reload user unit x.service: boom"; block root failed; } > "$log"
  judge && fail "a failure line in a block that did not fail (alice): counted as a system line"
  { echo "warning: failed to stat /run/user/1000 for user alice; skipping: EIO"; block root failed; } > "$log"
  judge && fail "a failure before any block: a real failure"
  { echo "reloading user units for root..."; cat ${ngChildRefused}; } > "$log"
  judge && fail "a block cut off by the end of the log (no warning): not this case"
  { echo "reloading user units for alice..."; cat ${ngChildRefused}; echo "warning: user activation for root failed"; } > "$log"
  judge && fail "a warning for another user than the open block: the block's lines are system lines"
  : > "$log"; judge && fail "an empty log: refused"
  rm -f "$log"; judge && fail "no log: refused"

  { block root failed; echo "restarting sysinit-reactivation.target"; } > "$log"
  printf 'foo.service loaded failed failed x\n' > "$FAKE/failed"
  judge && fail "a failed system unit: a real failure"
  judge '^foo\.service$' || fail "a failed system unit that is tolerated: success"
  : > "$FAKE/failed"
  printf '%s\n' "Failed to start foo.service" > "$log"; judge && fail "no user activation failed at all: not this case"
  block nobody failed > "$log"; judge && fail "a user without uid: a real failure"
  { block root failed; block alice failed; } > "$log"
  echo 'user@1000.service dddd' >> "$snap"; manager 1000 active dddd
  judge && fail "root gone but alice's manager still the same: a real failure"
  manager 1000 inactive ""; judge || fail "both managers gone: success"
  echo ok; touch $out
''
