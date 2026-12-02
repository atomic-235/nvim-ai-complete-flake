{
  description = "nvim-ai-complete, built static and published as a release binary";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        rec {
          default = pkgs.callPackage ./package.nix { };
          static = pkgs.callPackage ./static.nix { };
          nvim-ai-complete = default;
          nvim-plugin = pkgs.runCommand "nvim-ai-complete-nvim" { } ''
            mkdir -p $out
            cp -r ${./nvim}/. $out/
          '';
        }
      );

      overlays.default = final: _prev: {
        nvim-ai-complete = final.callPackage ./package.nix { };
        nvim-ai-complete-nvim = final.callPackage ./nvim-plugin.nix { };
      };
    };
}
