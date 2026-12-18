# The `activation.pending` probe of the NixOS adapter: has an interrupted switch left work behind that
# THIS receiver should complete? Three answers, as exit statuses (src/receive.rs, `PENDING_BUSY`):
#   0   yes: one of ng's work lists holds units
#   75  a switch is running right now (ng's own lock is held): not ours, the receiver holds the run
#   1   nothing is pending
#
# Why not `test -e`: switch-to-configuration-ng removes the reload list only when its in-memory set is
# non-empty, so an EMPTY list can outlive a finished switch (a `test -e` probe is then true until the next boot and the
# receiver re-switches the machine on every tick). And while somebody else's `nixos-rebuild switch` runs, the lists exist
# too; completing them would activate the old closure over the operator's newer system. ng holds an exclusive
# non-blocking flock on /run/nixos/switch-to-configuration.lock for the whole switch, so the lock says "running".
#
# NIXDEPLOY_NIXOS_RUN_DIR overrides /run/nixos (tests).
{ pkgs }:
pkgs.writeShellScript "nixdeploy-nixos-pending-switch" ''
  set -u
  dir="''${NIXDEPLOY_NIXOS_RUN_DIR:-/run/nixos}"
  [ -d "$dir" ] || exit 1
  if [ -e "$dir/switch-to-configuration.lock" ] \
    && ! ${pkgs.util-linux}/bin/flock -n "$dir/switch-to-configuration.lock" true; then
    exit 75
  fi
  for list in start-list restart-list reload-list; do
    [ -s "$dir/$list" ] && exit 0
  done
  exit 1
''
