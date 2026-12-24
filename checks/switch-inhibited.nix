# The NixOS adapter's `inhibited` command against real files: 0 = switch live, 10 = only a restart reaches the target,
# 2 = a list is there and cannot be judged. An empty or cut file must never read as "nothing inhibits".
{ pkgs, lib, nixdeployModule, backendAdapters }:

let
  inherit ((lib.evalModules {
    specialArgs = { inherit pkgs; };
    modules = [
      nixdeployModule
      backendAdapters.nixos
      {
        options = lib.genAttrs [ "assertions" "nix" "system" "systemd" "users" ] (_: lib.mkOption {
          type = lib.types.anything;
          default = { };
        });
        config.nixdeploy.backend = "nixos";
      }
    ];
  }).config.nixdeploy.receiver.activation) inhibited;
in
pkgs.runCommand "nixdeploy-switch-inhibited" { inherit inhibited; } ''
  mkdir current target
  sed "s|/run/current-system|$PWD/current|g" "$inhibited" > script
  grep -q "$PWD/current/switch-inhibitors" script

  # $1: the running system's list, $2: the target's ("-": no file), $3: the expected exit, $4: the case
  want() {
    rm -f current/switch-inhibitors target/switch-inhibitors
    [ "$1" = - ] || printf '%s' "$1" > current/switch-inhibitors
    [ "$2" = - ] || printf '%s' "$2" > target/switch-inhibitors
    status=0
    ${pkgs.runtimeShell} script "$PWD/target" || status=$?
    [ "$status" = "$3" ] || { echo "$4: exit $status, want $3" >&2; exit 1; }
  }

  want '{"a":"1","b":"1"}' '{"a":"1","b":"1"}' 0 "equal lists"
  want '{"a":"1"}' '{"a":"1","b":"2"}' 0 "a key only one side has"
  want '{"a":"1","b":"1"}' '{"a":"1","b":"2"}' 10 "another value"
  want - '{"a":"1"}' 0 "no list on the running system"
  want '{"a":"1"}' - 0 "no list in the target"
  want '{"a":"1"}' "" 2 "an empty file in the target"
  want "" '{"a":"1"}' 2 "an empty file on the running system"
  want '{"a":"1"}' '{"a":' 2 "a cut file in the target"
  want '{"a":' '{"a":"1"}' 2 "a cut file on the running system"
  want '{"a":"1"}' '[]' 2 "a list that is no object"
  touch $out
''
