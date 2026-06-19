{
  lib,
  config,
  pkgs,
  ...
}:
let
  cfg = config.services.dora;

  renderedConfig =
    if cfg.configFile != null then
      cfg.configFile
    else
      pkgs.writeText "dora-config.json" (builtins.toJSON cfg.settings);
in
lib.mkIf cfg.enable {
  assertions = [
    {
      assertion = (cfg.settings == null) != (cfg.configFile == null);
      message = "services.dora: set exactly one of `settings` or `configFile`.";
    }
  ];

  systemd.services.dora = {
    description = "Dora - A Rust DHCP server";
    documentation = [ "https://github.com/bluecatengineering/dora" ];
    after = [ "network.target" ];
    wantedBy = [ "multi-user.target" ];

    serviceConfig = {
      Type = "simple";
      ExecStart = "${lib.getExe cfg.package} -c ${renderedConfig} -d ${cfg.dbPath}";
      WorkingDirectory = cfg.workingDirectory;

      Environment = cfg.extraEnvironment;

      User = cfg.user;
      Group = cfg.group;

      AmbientCapabilities = cfg.ambientCapabilities;

      StateDirectory = cfg.stateDirectory;
      StateDirectoryMode = "0750";

      StandardOutput = "journal";
      StandardError = "journal";

      Restart = cfg.restartPolicy;
      RestartSec = cfg.restartSec;
    };
  };

  environment.systemPackages = [ cfg.package ];
}
