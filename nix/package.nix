{ lib, rustPlatform, jq }:

let
  cargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = "ipclue";
  version = cargoToml.package.version;
  src = lib.cleanSource ../.;
  cargoLock.lockFile = ../Cargo.lock;

  buildInputs = [ jq ];

  # ipclue looks up jq via PATH=/usr/bin:/bin, which does not exist on NixOS.
  postPatch = ''
    substituteInPlace src/parser/jq.rs \
      --replace-fail 'Command::new("jq")' 'Command::new("${lib.getExe jq}")'
  '';

  postInstall = ''
    install -Dm644 etc/ipclue/config.toml $out/share/ipclue/config.toml
    install -d $out/share/ipclue/presets
    install -m644 etc/ipclue/presets/*.toml $out/share/ipclue/presets/
    install -Dm644 etc/systemd/ipclue.service $out/lib/systemd/system/ipclue.service
    install -Dm644 dbus/org.freedesktop.GeoClue2.conf $out/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf
    install -Dm644 dbus/org.freedesktop.GeoClue2.service $out/share/dbus-1/system-services/org.freedesktop.GeoClue2.service
  '';

  # Network/D-Bus integration tests run in the main CI workflow.
  doCheck = false;

  meta = with lib; {
    description = "GeoClue2-compatible IP location service";
    homepage = "https://github.com/lingdiansr/ipclue";
    license = licenses.gpl3Plus;
    mainProgram = "ipclue";
    platforms = platforms.linux;
  };
}
