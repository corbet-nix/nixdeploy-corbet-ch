import ./nudge-listener.nix {
  defaultSystemctl = _: "/usr/bin/systemctl";
  defaultRunuser = _: "/usr/bin/runuser";
  defaultEnv = _: "/usr/bin/env";
}
