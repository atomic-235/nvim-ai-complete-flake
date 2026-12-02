{
  lib,
  stdenvNoCC,
  fetchurl,
}:

let
  data = builtins.fromJSON (builtins.readFile ./version.json);
  system = stdenvNoCC.hostPlatform.system;
  asset =
    {
      x86_64-linux = "nvim-ai-complete-linux-x86_64";
    }
    .${system} or (throw "nvim-ai-complete: unsupported system ${system}");
in
stdenvNoCC.mkDerivation {
  pname = "nvim-ai-complete";
  version = data.version;

  # Static musl binary with zero /nix/store references (built by CI), so a
  # plain fixed-output fetch is enough.
  src = fetchurl {
    url = "https://github.com/atomic-235/nvim-ai-complete-flake/releases/download/v${data.version}/${asset}";
    hash = data.assets.${system};
  };

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 "$src" "$out/bin/nvim-ai-complete"
    runHook postInstall
  '';

  meta = with lib; {
    description = "Inline code completion daemon for Neovim";
    homepage = "https://github.com/atomic-235/nvim-ai-complete-flake";
    license = licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "nvim-ai-complete";
  };
}
