{
  lib,
  pkgs,
  ...
}:

# Built by CI, not by consumers: the resulting binary is published as the
# release asset that package.nix fetches. pkgsStatic gives a fully static musl
# binary with no /nix/store references.
let
  data = builtins.fromJSON (builtins.readFile ./version.json);
in
pkgs.pkgsStatic.rustPlatform.buildRustPackage {
  pname = "nvim-ai-complete";
  version = data.version;

  src = lib.cleanSourceWith {
    src = ./.;
    filter = path: type:
      let base = baseNameOf (toString path); in
      type == "directory" || base == "Cargo.toml" || base == "Cargo.lock" || lib.hasPrefix "src" (toString path);
  };
  cargoLock.lockFile = ./Cargo.lock;

  meta = with lib; {
    description = "Inline code completion daemon for Neovim";
    homepage = "https://github.com/atomic-235/nvim-ai-complete-flake";
    license = licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "nvim-ai-complete";
  };
}
