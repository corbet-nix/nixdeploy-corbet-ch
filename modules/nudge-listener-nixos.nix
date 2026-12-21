import ./nudge-listener.nix {
  defaultSystemctl = pkgs: "${pkgs.systemd}/bin/systemctl";
  defaultRunuser = pkgs: "${pkgs.util-linux}/bin/runuser";
  defaultEnv = pkgs: "${pkgs.coreutils}/bin/env";
}
