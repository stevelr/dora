{
  description = "Dora - A rust DHCP server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs =
    { self, ... }@inputs:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = inputs.nixpkgs.lib.genAttrs supportedSystems;
      pkgsFor =
        system:
        import inputs.nixpkgs {
          inherit system;
          overlays = [ (import inputs.rust-overlay) ];
        };
    in
    {
      nixosModules = forAllSystems (
        system:
        let
          dora = ./modules/default.nix;
        in
        {
          inherit dora;
          default = dora;
        }
      );
      packages = forAllSystems (
        system:
        let
          dora = (pkgsFor system).callPackage ./package.nix { };
        in
        {
          inherit dora;
          default = dora;
        }
      );
      devShells = forAllSystems (system: {
        default = (pkgsFor system).callPackage ./shell.nix { };
      });
      formatter = forAllSystems (system: (pkgsFor system).formatter);
    };
}
