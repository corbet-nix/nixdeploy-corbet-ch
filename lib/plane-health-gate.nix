# The baseline health gate of a nixdeploy plane: "the plane's service manager is usable".
#
# After an activation, and also on every already-current run, the question is whether the
# manager's healthy target is active (multi-user.target for the system planes,
# default.target for Home Manager). That question has a boot window in which the honest
# answer is "not yet": a timer counted from firmware start can fire before the target is
# reached on a slow boot, and failing there is worse than a red unit -- after an activation
# the caller would roll back and pin the target as rejected.
#
# So the gate waits, and only for that window: it polls while the manager reports
# "initializing" or "starting" and the target is not yet active. It is not weakened:
#   - a manager that finished starting (running, degraded, ...) without the target fails at once;
#   - the wait is bounded (bootWaitSeconds), so a boot that never reaches the target fails too;
#   - bootWaitSeconds = 0 restores the immediate answer.
#
# `systemctl` is a parameter so checks can drive the gate with a scripted manager.
{ pkgs
, backend
, bootWaitSeconds ? 300
, pollSeconds ? 2
, systemctl ? "${pkgs.systemd}/bin/systemctl"
}:

if !builtins.elem backend [ "nixos" "system-manager" "home-manager" ] then
  throw "nixdeploy: health gate backend '${backend}' is not one of nixos, system-manager or home-manager -- a backend without systemd cannot report a manager target"
else if bootWaitSeconds < 0 then
  throw "nixdeploy: health gate bootWaitSeconds must not be negative (got ${toString bootWaitSeconds})"
else if pollSeconds <= 0 then
  throw "nixdeploy: health gate pollSeconds must be positive (got ${toString pollSeconds})"
else
  let
    isHomeManager = backend == "home-manager";
    managerFlag = if isHomeManager then "--user" else "--system";
    healthyTarget = if isHomeManager then "default.target" else "multi-user.target";
    maxPolls =
      if bootWaitSeconds == 0 then 0 else pkgs.lib.max 1 (bootWaitSeconds / pollSeconds);
  in
  pkgs.writeShellApplication {
    name = "nixdeploy-${backend}-health-gate";
    runtimeInputs = [ pkgs.coreutils ];
    text = ''
      manager=${managerFlag}
      target=${healthyTarget}
      max_polls=${toString maxPolls}

      target_active() {
        ${systemctl} "$manager" is-active --quiet "$target"
      }

      polls=0
      state=""
      while ! target_active; do
        state=$(${systemctl} "$manager" is-system-running 2>/dev/null || true)
        case "$state" in
          initializing | starting) ;;
          *) break ;;
        esac
        if (( polls >= max_polls )); then
          break
        fi
        polls=$(( polls + 1 ))
        sleep ${toString pollSeconds}
      done

      if target_active; then
        exit 0
      fi

      echo "nixdeploy: ${backend} manager target $target is not active (manager state: ''${state:-unknown}, polled $polls times, ${toString pollSeconds} s apart)" >&2
      ${systemctl} "$manager" --no-pager --full status "$target" >&2 || true
      exit 1
    '';
  }
