# Behavioural proof of lib/plane-health-gate.nix and lib/health-dispatch.nix.
#
# The plane gate is driven by a scripted manager (fixture-systemctl below, which answers
# is-active / is-system-running from files in $GATE_FIXTURE and logs every call), so the
# boot-window polling, its bound, and the finished-manager refusal are exercised exactly.
# The dispatch proof uses neutral example names and a two-generation fixture tree, proving
# the dispatcher follows a generation swap and propagates an unhealthy or missing gate.
{ pkgs, healthGate }:
let
  # A scripted service manager: answers is-active and is-system-running from files in
  # $GATE_FIXTURE and logs every call (the --system / --user flag stays in the log only).
  fixtureSystemctl = pkgs.writeShellScript "fixture-systemctl" ''
    set -eu
    dir=$GATE_FIXTURE
    echo "$*" >>"$dir/argv.log"
    shift
    case "$1" in
      is-active)
        calls=$(( $(cat "$dir/active-calls") + 1 ))
        echo "$calls" >"$dir/active-calls"
        [ "$calls" -gt "$(cat "$dir/active-after")" ]
        ;;
      is-system-running)
        cat "$dir/state"
        [ "$(cat "$dir/state")" = running ]
        ;;
      *) echo "fixture manager: $*" ;;
    esac
  '';

  fixtureGate = args: healthGate.plane ({
    inherit pkgs;
    systemctl = "${fixtureSystemctl}";
    pollSeconds = 1;
  } // args);

  fixtureGateWaiting = fixtureGate { backend = "system-manager"; bootWaitSeconds = 2; };
  fixtureGateNotWaiting = fixtureGate { backend = "system-manager"; bootWaitSeconds = 0; };
  fixtureGateUser = fixtureGate { backend = "home-manager"; bootWaitSeconds = 2; };
  fixtureGateNixos = fixtureGate { backend = "nixos"; bootWaitSeconds = 2; };

  fixtureDispatch = healthGate.currentSystemDispatch {
    inherit pkgs;
    gateCommand = "nixdeploy-example-health-gate";
    name = "nixdeploy-example-health-dispatch";
    currentSystem = "./current-system";
  };
in
pkgs.runCommand "nixdeploy-health-gate" { } ''
  set -eu
  fail() { echo "health-gate FAILED: $1" >&2; exit 1; }

  wait_gate=${fixtureGateWaiting}/bin/nixdeploy-system-manager-health-gate
  nowait_gate=${fixtureGateNotWaiting}/bin/nixdeploy-system-manager-health-gate
  user_gate=${fixtureGateUser}/bin/nixdeploy-home-manager-health-gate
  nixos_gate=${fixtureGateNixos}/bin/nixdeploy-nixos-health-gate

  fixture=$TMPDIR/health-gate-fixture
  mkdir -p "$fixture"
  trap 'rm -rf "$fixture"' EXIT
  export GATE_FIXTURE=$fixture

  # setup <state> <is-active calls that fail before the target turns active>
  setup() {
    printf '%s\n' "$1" >"$fixture/state"
    printf '%s\n' "$2" >"$fixture/active-after"
    printf '0\n' >"$fixture/active-calls"
    : >"$fixture/argv.log"
  }
  count() { grep -c -- "$1" "$fixture/argv.log" || true; }

  # 1. The target is already active: pass at once, without asking is-system-running.
  setup running 0
  "$wait_gate" 2>"$fixture/stderr"
  [ "$(count is-system-running)" -eq 0 ] || fail "an already-active target still polled is-system-running"

  # 2. The manager is still starting and the target arrives on the third look: wait, then pass.
  setup starting 2
  "$wait_gate" 2>"$fixture/stderr"
  [ "$(count is-system-running)" -ge 1 ] || fail "a starting manager was not waited for"

  # 3. The manager is "initializing" (very early) and the target arrives later: the same.
  setup initializing 2
  "$wait_gate" 2>"$fixture/stderr"

  # 4. The target never arrives while the manager keeps "starting": fail after the bound, and say so.
  setup starting 1000
  if "$wait_gate" 2>"$fixture/stderr"; then
    fail "gate accepted a boot that never reached the target"
  fi
  grep -Fq 'manager target multi-user.target is not active' "$fixture/stderr" || fail "the failure message lost the target: $(cat "$fixture/stderr")"
  grep -Fq 'manager state: starting' "$fixture/stderr" || fail "the failure message lost the manager state: $(cat "$fixture/stderr")"
  # max_polls = 2 -> the third look breaks out
  [ "$(count is-system-running)" -eq 3 ] || fail "a never-active starting manager was polled $(count is-system-running) times, expected exactly 3"

  # 5. The manager finished starting without the target: fail on the first look.
  for finished in running degraded maintenance; do
    setup "$finished" 1000
    if "$wait_gate" 2>"$fixture/stderr"; then
      fail "gate waited for or accepted a finished manager in state $finished"
    fi
    grep -Fq "manager state: $finished" "$fixture/stderr" || fail "the failure message lost the finished state $finished: $(cat "$fixture/stderr")"
    [ "$(count is-system-running)" -eq 1 ] || fail "a finished manager in state $finished was polled $(count is-system-running) times, expected exactly 1"
  done

  # 6. bootWaitSeconds = 0 is the immediate answer, even while the manager is starting.
  setup starting 1000
  if "$nowait_gate" 2>"$fixture/stderr"; then
    fail "bootWaitSeconds = 0 still waited"
  fi
  [ "$(count is-system-running)" -eq 1 ] || fail "bootWaitSeconds = 0 polled $(count is-system-running) times, expected exactly 1"

  # 7. The Home Manager plane asks the user manager about default.target, never the system one.
  setup starting 1
  "$user_gate" 2>"$fixture/stderr"
  grep -Fq -- '--user is-active --quiet default.target' "$fixture/argv.log" || fail "the home-manager gate did not ask --user is-active --quiet default.target: $(cat "$fixture/argv.log")"
  ! grep -Fq -- '--system' "$fixture/argv.log" || fail "the home-manager gate asked the system manager"
  ! grep -Fq 'multi-user.target' "$fixture/argv.log" || fail "the home-manager gate asked about multi-user.target"

  # 8. A NixOS plane asks the system manager about multi-user.target, never the user one.
  setup starting 1
  "$nixos_gate" 2>"$fixture/stderr"
  grep -Fq -- '--system is-active --quiet multi-user.target' "$fixture/argv.log" || fail "the nixos gate did not ask --system is-active --quiet multi-user.target: $(cat "$fixture/argv.log")"
  ! grep -Fq -- '--user' "$fixture/argv.log" || fail "the nixos gate asked the user manager"
  ! grep -Fq 'default.target' "$fixture/argv.log" || fail "the nixos gate asked about default.target"

  # Current-system dispatch: the same command must select the new generation's gate after a
  # swap, and must propagate an unhealthy or absent target gate.
  work=$fixture/dispatch
  mkdir -p "$work"
  cd "$work"
  for generation in a b; do
    mkdir -p "generation-$generation/sw/bin"
    printf '%s\n' "$generation" >"generation-$generation/version"
    printf '#!%s\nset -eu\n[ "$(cat ./current-system/version)" = "%s" ]\n' \
      "${pkgs.bash}/bin/bash" "$generation" >"generation-$generation/sw/bin/nixdeploy-example-health-gate"
    chmod +x "generation-$generation/sw/bin/nixdeploy-example-health-gate"
  done
  dispatcher=${fixtureDispatch}/bin/nixdeploy-example-health-dispatch
  ln -s generation-a current-system
  "$dispatcher"

  ln -sfn generation-b current-system
  if generation-a/sw/bin/nixdeploy-example-health-gate; then
    fail "old generation's gate unexpectedly accepted the new generation"
  fi
  "$dispatcher"

  printf '%s\n' unhealthy >generation-b/version
  if "$dispatcher"; then
    fail "dispatcher accepted an unhealthy target"
  fi

  rm generation-b/sw/bin/nixdeploy-example-health-gate
  if "$dispatcher" 2>missing.stderr; then
    fail "dispatcher accepted a target with no health gate"
  fi

  echo "plane health gate waits only for a starting manager, within its bound, and still fails; health dispatcher follows generation changes and preserves gate failures"
  touch $out
''
