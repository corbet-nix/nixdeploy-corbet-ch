# Resolve the plane's health gate from the now-current generation, so the gate that runs is
# the one the current generation's system profile carries, and a generation swap is picked
# up without restarting the caller. `gateCommand` is a bare binary name under `sw/bin`.
{ pkgs
, gateCommand
, name ? "nixdeploy-health-dispatch"
, currentSystem ? "/run/current-system"
}:

if gateCommand == "" || gateCommand == "." || gateCommand == ".." || builtins.match ".*[/].*" gateCommand != null then
  throw "nixdeploy: health dispatch gateCommand '${gateCommand}' must be a bare binary name -- not empty, not '.' or '..', and containing no '/'"
else if name == "" then
  throw "nixdeploy: health dispatch name must not be empty"
else if currentSystem == "" then
  throw "nixdeploy: health dispatch currentSystem must not be empty"
else
  pkgs.writeShellApplication {
    inherit name;
    text = ''
      exec ${pkgs.lib.escapeShellArg "${currentSystem}/sw/bin/${gateCommand}"}
    '';
  }
