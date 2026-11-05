# modules/adapters/tolerate-failed-units.nix, the one judgement of a status 4, against a fake systemctl and id. The user
# activation output is the REAL switch-to-configuration-ng's: its user-scope child runs at build time against a bus socket
# that refuses connections (the state of /run/user/<uid>/bus while logind stops that manager); the parent's lines around it
# and the system lines are the strings ng prints (main.rs: "reloading user units for <name>...", "warning: user activation
# for <name> failed", "restarting sysinit-reactivation.target", "Failed to <verb> <unit>[: err]", "warning: the following
# units failed: a, b"). A switch output no real ng prints proves nothing (RV1, 2026-11-05).
{ pkgs, ... }:
let
  tolerate = import ../modules/adapters/tolerate-failed-units.nix { inherit pkgs; };
  ng = pkgs.lib.getExe pkgs.switch-to-configuration-ng;
  # "Error: Failed to open dbus connection", "", "Caused by:", the indented cause; a changed message fails the build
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
  # state in $FAKE: failed (list-units --failed), show-<unit> (show output; absent = inactive); FAKE_BROKEN=failed|show
  # makes that call fail the way systemctl does when the bus does not answer (exit 1, a message, no output)
  fakeSystemctl = pkgs.writeShellScript "fake-systemctl" ''
    case "$*" in
      *"--failed"*)
        [ "''${FAKE_BROKEN:-}" != failed ] || { echo "Failed to connect to bus: Connection timed out" >&2; exit 1; }
        cat "$FAKE/failed" 2>/dev/null ;;
      show*)
        [ "''${FAKE_BROKEN:-}" != show ] || { echo "Failed to connect to bus: Connection timed out" >&2; exit 1; }
        for u; do :; done; cat "$FAKE/show-$u" 2>/dev/null || printf 'ActiveState=inactive\nInvocationID=\n' ;;
    esac
  '';
  fakeId = pkgs.writeShellScript "fake-id" ''
    case "$2" in root) echo 0 ;; alice) echo 1000 ;; *) exit 1 ;; esac
  '';
in
pkgs.runCommand "nixdeploy-tolerate-failed-units" { } ''
  export NIXDEPLOY_SYSTEMCTL=${fakeSystemctl} NIXDEPLOY_ID=${fakeId} FAKE=$TMPDIR/fake
  re='^fleet-(publish|render)@[0-9a-f]{40}\.service$'
  a=fleet-publish@$(printf 'a%.0s' $(seq 40)).service
  b=fleet-render@$(printf 'b%.0s' $(seq 40)).service
  log=$TMPDIR/switch.log snap=$TMPDIR/managers
  fail() { echo "FAIL: $*"; exit 1; }
  reset() { rm -rf "$FAKE"; mkdir -p "$FAKE"; : > "$FAKE/failed"; printf '%s\n' 'user@0.service aaaa' complete > "$snap"; }
  manager() { printf 'ActiveState=%s\nInvocationID=%s\n' "$2" "$3" > "$FAKE/show-user@$1.service"; }
  failed() { printf '%s loaded failed failed x\n' "$@" > "$FAKE/failed"; }
  head_() { printf '%s\n' "activating the configuration..." "setting up /etc..."; }
  tail_() { echo "restarting sysinit-reactivation.target"; }
  # block <name> [failed]: ng's lines of one user activation, the failed one with the real child output
  block() { echo "reloading user units for $1..."; if [ "''${2:-}" = failed ]; then cat ${ngChildRefused}; echo "warning: user activation for $1 failed"; fi; }
  ok() { ${tolerate} "''${2-$re}" "$log" "$snap" 2>/dev/null || fail "$1"; }
  no() { ! ${tolerate} "''${2-$re}" "$log" "$snap" 2>/dev/null || fail "$1"; }

  # tolerated job instances (EN1's cases, now with the switch's report as well)
  reset; { head_; tail_; echo "warning: the following units failed: $a"; } > "$log"; failed "$a"
  ok "a failed tolerated instance, reported and failed"
  ${tolerate} "$re" "$log" "$snap" 2> said
  grep -q "tolerated job instances ($a) and user managers .* (none)" said || fail "the success line names the instance once and no user: $(cat said)"
  no "an empty regex tolerates nothing" ""
  { head_; tail_; echo "warning: the following units failed: $a, sshd.service"; } > "$log"; failed "$a" sshd.service
  no "one failed unit that is not tolerated"
  { head_; tail_; echo "warning: the following units failed: $a"; } > "$log"; failed "$a" sshd.service
  no "a failed host unit the log does not name"
  { head_; tail_; echo "Failed to start $b"; } > "$log"; : > "$FAKE/failed"
  ok "a tolerated instance that failed to start (no unit left failed)"
  { head_; tail_; } > "$log"; : > "$FAKE/failed"
  no "a status 4 that nothing explains"

  # the gap this closes: a tolerated failed instance no longer hides another cause of the 4
  { head_; tail_; echo "Failed to restart nginx.service: Unit nginx.service failed."; } > "$log"; failed "$a"
  no "a failed restart of a host unit, beside a failed tolerated instance"
  { head_; echo "Failed to restart sysinit-reactivation.target: Transaction is destructive"; } > "$log"; failed "$a"
  no "sysinit-reactivation.target that failed to restart"
  { head_; echo "Unable to list users with logind: timeout"; tail_; } > "$log"; failed "$a"
  no "a failure line that names no unit"
  { head_; block root failed; tail_; } > "$log"; failed "$a"; manager 0 active aaaa
  no "a user activation that failed while its manager kept running, beside a failed tolerated instance"
  { head_; echo "Failed to stop swapping to /dev/vda2: Device busy"; tail_; } > "$log"; failed "$a"
  no "a failure that is not a unit"

  # user managers that went away during the switch, on the real ng output
  reset; { head_; block root failed; tail_; } > "$log"
  manager 0 inactive ""; ok "the real ng output, the manager gone"
  ${tolerate} "$re" "$log" "$snap" 2> said
  grep -q 'tolerated job instances (none) and user managers .* (root (inactive))' said || fail "the success line names none and the user: $(cat said)"
  manager 0 deactivating aaaa; ok "the manager stopping"
  manager 0 active bbbb; ok "a new manager (another InvocationID)"
  manager 0 active aaaa; no "the same manager still running"
  echo complete > "$snap"; manager 0 active cccc; ok "a manager started during the switch"
  printf '%s\n' 'user@0.service aaaa' complete > "$snap"; manager 0 inactive ""
  failed "$a"; ok "a gone manager and a failed tolerated instance"
  failed sshd.service; no "a gone manager and a failed host unit"
  : > "$FAKE/failed"
  { head_; block root failed; tail_; echo "Failed to restart foo.service: Unit foo.service failed."; } > "$log"
  no "a host unit that failed to restart after the user phase"
  { head_; block root failed; tail_; echo "warning: the following units failed: foo.service"; } > "$log"
  no "failed host units in the summary"
  { head_; block alice; echo "Failed to reload user unit x.service: boom"; block root failed; tail_; } > "$log"
  no "a failure line in a block that did not fail (alice): a system line, and it names no unit"
  { head_; echo "warning: failed to stat /run/user/1000 for user alice; skipping: EIO"; block root failed; tail_; } > "$log"
  no "a failure before any block"
  { head_; echo "reloading user units for root..."; cat ${ngChildRefused}; } > "$log"
  no "a block cut off by the end of the log"
  { head_; echo "reloading user units for alice..."; cat ${ngChildRefused}; echo "warning: user activation for root failed"; } > "$log"
  no "a warning for another user than the open block"
  block nobody failed > "$log"; no "a user without uid"
  { head_; block root failed; block alice failed; tail_; } > "$log"
  printf '%s\n' 'user@0.service aaaa' 'user@1000.service dddd' complete > "$snap"; manager 1000 active dddd
  no "root gone but alice's manager still the same"
  manager 1000 inactive ""; ok "both managers gone"
  # systemd that does not answer is never read as "nothing failed" or "the manager is gone" (RV1 review 2)
  printf '%s\n' 'user@0.service aaaa' complete > "$snap"; { head_; block root failed; tail_; } > "$log"
  manager 0 active aaaa
  FAKE_BROKEN=show no "the same manager, but systemctl show fails"
  manager 0 inactive ""
  FAKE_BROKEN=show no "a gone manager, but systemctl show fails"
  printf 'InvocationID=\n' > "$FAKE/show-user@0.service"; no "systemctl show names no ActiveState"
  manager 0 active aaaa; : > "$snap"; no "an empty snapshot (it could not be taken)"
  echo 'user@0.service aaaa' > "$snap"; no "a snapshot without its completion line"
  printf '%s\n' 'user@0.service aaaa' complete > "$snap"; manager 0 inactive ""; failed nginx.service
  FAKE_BROKEN=failed no "a gone manager, nginx failed, and list-units --failed fails"
  : > "$FAKE/failed"; FAKE_BROKEN=failed no "a gone manager and list-units --failed fails"
  ok "the same without the broken call: tolerated"
  { head_; tail_; echo "warning: the following units failed: $a"; } > "$log"; failed "$a"
  FAKE_BROKEN=failed no "a tolerated instance, but list-units --failed fails"
  : > "$log"; no "an empty log"
  rm -f "$log"; no "no log"
  echo ok; touch $out
''
