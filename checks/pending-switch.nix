# modules/adapters/pending-switch.nix against a fake /run/nixos: work in a list -> 0, an empty list that outlived a
# finished switch -> 1, no directory -> 1, the switch lock held by another process -> 75 (whatever the lists say).
{ pkgs, ... }:
let
  probe = import ../modules/adapters/pending-switch.nix { inherit pkgs; };
in
pkgs.runCommand "nixdeploy-pending-switch" { nativeBuildInputs = [ pkgs.util-linux ]; } ''
  export NIXDEPLOY_NIXOS_RUN_DIR=$PWD/run
  expect() {
    want=$1; shift
    status=0; ${probe} || status=$?
    [ "$status" = "$want" ] || { echo "$*: want $want, got $status"; exit 1; }
  }
  expect 1 "no run directory"
  mkdir run
  expect 1 "empty run directory"
  : > run/reload-list
  expect 1 "an EMPTY reload list that survived a finished switch"
  echo "foo.service" > run/start-list
  expect 0 "units in the start list"
  rm run/start-list; echo "bar.service" > run/restart-list
  expect 0 "units in the restart list"
  : > run/switch-to-configuration.lock
  expect 0 "the lock file exists but nobody holds it"
  flock run/switch-to-configuration.lock sleep 5 &
  holder=$!
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    flock -n run/switch-to-configuration.lock true 2>/dev/null || break
    sleep 0.2
  done
  expect 75 "another switch holds the lock (the lists are not ours)"
  kill $holder 2>/dev/null || true
  touch $out
''
