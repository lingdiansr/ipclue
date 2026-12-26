{ config, lib, pkgs, ... }:

let
  cfg = config.services.ipclue;
in
{
  options.services.ipclue = {
    enable = lib.mkEnableOption "ipclue GeoClue2 IP location service";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { }";
      description = "The ipclue package to use.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        Path to the ipclue TOML configuration. The default uses the
        distribution config shipped by the package.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.ipclue = { };
    users.users.ipclue = {
      isSystemUser = true;
      group = "ipclue";
      home = "/var/lib/ipclue";
      createHome = false;
      shell = "${pkgs.shadow}/bin/nologin";
    };

    environment.etc."ipclue/config.toml" = {
      source = if cfg.configFile != null then cfg.configFile else "${cfg.package}/share/ipclue/config.toml";
      user = "root";
      group = "ipclue";
      mode = "0640";
    };
    environment.etc."ipclue/presets".source = "${cfg.package}/share/ipclue/presets";
    environment.etc."dbus-1/system.d/org.freedesktop.GeoClue2.conf".source =
      "${cfg.package}/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf";
    environment.etc."dbus-1/system-services/org.freedesktop.GeoClue2.service".text = ''
      [D-BUS Service]
      Name=org.freedesktop.GeoClue2
      Exec=${cfg.package}/bin/ipclue --config /etc/ipclue/config.toml --bus system
      User=ipclue
      SystemdService=ipclue.service
    '';

    environment.systemPackages = [ cfg.package ];

    systemd.services.ipclue = {
      description = "ipclue GeoClue2 IP location service";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      serviceConfig = {
        Type = "simple";
        ExecStart = "${cfg.package}/bin/ipclue --config /etc/ipclue/config.toml --bus system";
        User = "ipclue";
        Group = "ipclue";
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        MemoryMax = "64M";
        CPUQuota = "10%";
        RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" "AF_NETLINK" ];
        ReadOnlyPaths = [ "/etc/ipclue" ];
        Restart = "on-failure";
      };
    };

    # ipclue owns the same system bus name as GeoClue.
    services.geoclue2.enable = lib.mkDefault false;
  };
}
