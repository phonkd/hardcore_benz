{
  description = "hardcore_benz: userspace video driver for a USB dock";

  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      evdi = pkgs.linuxPackages_latest.evdi;
    in
    {
      packages.${system}.default = pkgs.callPackage ./nix/package.nix { inherit evdi; };

      nixosModules.default = ./nix/module.nix;

      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          cargo
          rustc
          clippy
          rustfmt
          rust-analyzer
        ];
        EVDI_LIB_DIR = "${evdi}/lib";
      };

      formatter.${system} = pkgs.nixfmt;
    };
}
