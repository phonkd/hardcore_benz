{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.services.hardcore_benz;
  # udev gives the dock this alias (see the rule below), so the service can be bound to it.
  dockUnit = "sys-subsystem-usb-devices-hardcore_benz.device";
in
{
  options.services.hardcore_benz = {
    enable = lib.mkEnableOption "hardcore_benz, the userspace video driver for the dock";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { evdi = config.boot.kernelPackages.evdi; };
      defaultText = lib.literalExpression ''
        pkgs.callPackage ./package.nix { evdi = config.boot.kernelPackages.evdi; }
      '';
      description = ''
        The daemon. Built against the running kernel's evdi by default, so that libevdi and the
        loaded evdi module are the same version.
      '';
    };

    vendorId = lib.mkOption {
      type = lib.types.str;
      default = "17e9";
      description = "USB vendor id (lowercase hex) of the dock the service is started for.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "--debug" ];
      description = "Extra command-line arguments for the daemon.";
    };
  };

  config = lib.mkIf cfg.enable {
    boot.extraModulePackages = [ config.boot.kernelPackages.evdi ];
    boot.kernelModules = [ "evdi" ];

    # Start the service when the dock appears; BindsTo below stops it when the dock goes away.
    # Not limited to "add": a "change" event re-runs the rules and must keep the systemd tag, or
    # the device unit would vanish and take the service with it.
    services.udev.extraRules = ''
      ACTION!="remove", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="${cfg.vendorId}", TAG+="systemd", ENV{SYSTEMD_ALIAS}="/sys/subsystem/usb/devices/hardcore_benz", ENV{SYSTEMD_WANTS}+="hardcore_benz.service"
    '';

    systemd.services.hardcore_benz = {
      description = "hardcore_benz dock video driver";
      bindsTo = [ dockUnit ];
      after = [ dockUnit ];
      # A dock that is still settling refuses the first claim; retry a few times, then give up
      # until the next plug.
      startLimitIntervalSec = 60;
      startLimitBurst = 5;
      serviceConfig = {
        ExecStart = lib.escapeShellArgs ([ (lib.getExe cfg.package) ] ++ cfg.extraArgs);
        Restart = "always";
        RestartSec = 3;
        # Runs as root: libevdi creates the evdi cards through /sys/devices/evdi/add.
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectHome = true;
        ProtectSystem = "strict";
      };
    };
  };
}
