{
  lib,
  pkgs,
  ...
}:
with lib; {
  options.services.dora = {
    enable = mkEnableOption "Dora DHCP service";

    package = mkOption {
      type = types.package;
      default = pkgs.callPackage ../package.nix { };
      description = "Dora package to run.";
    };

    settings = mkOption {
      type = types.nullOr types.attrs;
      default = null;
      example = literalExpression ''
        {
          interfaces = [ "eth0" ];
          networks."10.197.0.0/24" = {
            server_id = "10.197.0.30";
            ranges = [
              {
                start = "10.197.0.130";
                end = "10.197.0.130";
              }
            ];
          };
        }
      '';
      description = "Dora configuration rendered to JSON at build time.";
    };

    configFile = mkOption {
      type = types.nullOr types.path;
      default = null;
      description = "Path to a Dora config file to pass to `dora -c`.";
    };

    dbPath = mkOption {
      type = types.str;
      default = "/var/lib/dora/leases.db";
      description = "Path to Dora leases sqlite database.";
    };

    stateDirectory = mkOption {
      type = types.str;
      default = "dora";
      description = "Systemd StateDirectory for Dora.";
    };

    workingDirectory = mkOption {
      type = types.str;
      default = "/var/lib/dora";
      description = "Working directory for Dora.";
    };

    user = mkOption {
      type = types.str;
      default = "root";
      description = "Systemd user for Dora service.";
    };

    group = mkOption {
      type = types.str;
      default = "root";
      description = "Systemd group for Dora service.";
    };

    extraEnvironment = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "RUST_LOG=dora=debug" ];
      description = "Additional environment variables in KEY=VALUE form.";
    };

    ambientCapabilities = mkOption {
      type = types.listOf types.str;
      default = [
        "CAP_NET_BIND_SERVICE"
        "CAP_NET_RAW"
      ];
      description = "Ambient Linux capabilities for Dora.";
    };

    restartPolicy = mkOption {
      type = types.enum [
        "no"
        "on-success"
        "on-failure"
        "on-abnormal"
        "on-watchdog"
        "on-abort"
        "always"
      ];
      default = "on-failure";
      description = "Systemd restart policy for Dora.";
    };

    restartSec = mkOption {
      type = types.int;
      default = 5;
      description = "Seconds to wait before restarting Dora.";
    };
  };
}
