{
  description = "ipclue: GeoClue2-compatible IP location service";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forAllSystems (pkgs:
        let ipclue = pkgs.callPackage ./nix/package.nix { };
        in {
          inherit ipclue;
          default = ipclue;
        });

      overlays.default = final: prev: {
        ipclue = final.callPackage ./nix/package.nix { };
      };

      nixosModules.default = import ./nix/module.nix;
      nixosModules.ipclue = self.nixosModules.default;
    };
}
