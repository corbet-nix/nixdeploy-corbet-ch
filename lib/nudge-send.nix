# UDP publication nudge sender: one data-free datagram per target address.
#
# Uses bash builtins only (/dev/udp) with `inheritPath = false` and no
# runtimeInputs, so the script's PATH is intentionally empty. A systemd unit's
# default PATH carries no bash, and a command added here without its package
# fails immediately in the check rather than silently at publication time.
{ lib, pkgs }:
{ addresses, port, payload ? "published", name ? "nixdeploy-nudge" }:
pkgs.writeShellApplication {
  inherit name;
  inheritPath = false;
  text = ''
    # Advisory: a datagram that cannot be sent never fails the unit
    # (the receivers' fallback timers deliver anyway).
    addresses=(${lib.escapeShellArgs addresses})
    for address in "''${addresses[@]}"; do
      if err=$({ printf %s ${lib.escapeShellArg payload} > "/dev/udp/$address/${toString port}"; } 2>&1); then
        echo "nixdeploy-nudge: announced the publication to $address"
      else
        echo "nixdeploy-nudge: could not send to $address: $err" >&2
      fi
    done
  '';
}
