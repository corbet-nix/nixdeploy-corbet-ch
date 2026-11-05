# modules/adapters/user-managers.nix against a fake systemctl and id: the switch's stderr is kept and passed on
# while stdout stays stdout and the status comes through; a status 4 counts as success only when the failed user
# activations hit managers that stopped or were replaced and nothing else failed.
{ pkgs, ... }:
let
  managers = import ../modules/adapters/user-managers.nix { inherit pkgs; };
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
  # a NixOS closure stand-in whose switch prints to both streams and exits with $FAKE_STATUS
  fakeTarget = pkgs.runCommand "fake-target" { } ''
    mkdir -p $out/bin
    cat > $out/bin/switch-to-configuration <<'EOF'
    #!${pkgs.bash}/bin/bash
    echo "to stdout"
    echo "reloading user units for root..." >&2
    echo "Failed to connect to socket /run/user/0/bus: Connection refused" >&2
    echo "warning: user activation for root failed" >&2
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
  gone_log() { printf '%s\n' "reloading user units for root..." "Failed to connect to socket /run/user/0/bus: Connection refused" \
    "warning: user activation for root failed" "$@" > "$log"; }
  judge() { ${managers} judge "$log" "$snap" "''${1:-}" 2>/dev/null; }

  # switch: the status comes through, stderr is kept and passed on, stdout stays stdout, the snapshot is written
  reset; manager 0 active aaaa; printf 'user@0.service loaded active running x\n' > "$FAKE/units"
  mkdir work; status=0
  ${managers} switch ${fakeTarget} work > out 2> err || status=$?
  [ "$status" = 4 ] || fail "switch: status $status, want 4"
  grep -qx 'warning: user activation for root failed' work/switch.log || fail "switch: stderr not kept"
  grep -qx 'warning: user activation for root failed' err || fail "switch: stderr not passed on"
  grep -qx 'to stdout' out || fail "switch: stdout not passed on"
  ! grep -q 'to stdout' work/switch.log || fail "switch: stdout must not be judged"
  grep -qx 'user@0.service aaaa' work/managers || fail "switch: snapshot missing"
  FAKE_STATUS=0 ${managers} switch ${fakeTarget} work > /dev/null 2>&1 || fail "switch: status 0 must come through"

  # judge
  reset; echo 'user@0.service aaaa' > "$snap"
  gone_log
  manager 0 inactive ""; judge || fail "a manager that is gone: success"
  manager 0 deactivating aaaa; judge || fail "a manager that is stopping: success"
  manager 0 active bbbb; judge || fail "a new manager (another InvocationID): success"
  manager 0 active aaaa; judge && fail "the same manager still running: a real failure"
  : > "$snap"; manager 0 active cccc; judge || fail "a manager started during the switch: success"
  echo 'user@0.service aaaa' > "$snap"; manager 0 inactive ""
  gone_log "Failed to restart foo.service: Unit foo.service failed."; judge && fail "a system unit that failed to restart: a real failure"
  gone_log "warning: the following units failed: foo.service"; judge && fail "failed units in the summary: a real failure"
  gone_log; printf 'foo.service loaded failed failed x\n' > "$FAKE/failed"
  judge && fail "a failed system unit: a real failure"
  judge '^foo\.service$' || fail "a failed system unit that is tolerated: success"
  : > "$FAKE/failed"
  printf '%s\n' "Failed to start foo.service" > "$log"; judge && fail "no user activation failed at all: not this case"
  printf '%s\n' "warning: user activation for nobody failed" > "$log"; judge && fail "a user without uid: a real failure"
  printf '%s\n' "warning: user activation for root failed" "warning: user activation for alice failed" > "$log"
  echo 'user@1000.service dddd' >> "$snap"; manager 1000 active dddd
  judge && fail "root gone but alice's manager still the same: a real failure"
  manager 1000 inactive ""; judge || fail "both managers gone: success"
  echo ok; touch $out
''
