{ stdenvNoCC }:

let
  data = builtins.fromJSON (builtins.readFile ./version.json);
in
# Pure-Lua client installed into Neovim's data dir (pack/*/start), so it loads
# without touching lazy.nvim's plugin spec.
stdenvNoCC.mkDerivation {
  pname = "nvim-ai-complete-nvim";
  version = data.version;
  src = ./nvim;
  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp -r . $out/
    runHook postInstall
  '';
}
