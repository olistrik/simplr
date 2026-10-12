{
  system ? builtins.currentSystem,
}:

let
  sources = import ./npins;
  pkgs = import sources.nixpkgs { inherit system; };
in

pkgs.mkShell {
  packages = with pkgs; [
    git
    cargo
    rustc
    rust-analyzer
    clippy
    rustfmt
  ];

  RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";

  shellHook = ''
    echo "simplr dev shell"
    echo "  $(rustc --version)"
  '';
}
