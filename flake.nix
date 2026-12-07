{
  description = "Myriad: native high-performance Coding & Cyber Swarm Agent in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          myriad = pkgs.rustPlatform.buildRustPackage {
            pname = "myriad";
            version = "0.1.0";
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.sqlite ];

            # Full test suite exercises Landlock sandboxing, loopback sockets, and git;
            # run it interactively via `nix develop -c cargo test --workspace`.
            doCheck = false;

            meta = with pkgs.lib; {
              description = "Native high-performance Coding & Cyber Swarm Agent";
              license = licenses.mit;
              mainProgram = "myriad";
              platforms = platforms.unix;
            };
          };
        in
        {
          default = myriad;
          inherit myriad;
        }
      );

      apps = forAllSystems (system:
        let
          pkg = self.packages.${system}.myriad;
        in
        {
          default = {
            type = "app";
            program = "${pkg}/bin/myriad";
          };
          myriadd = {
            type = "app";
            program = "${pkg}/bin/myriadd";
          };
        }
      );

      devShells = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              rustc
              cargo
              rustfmt
              clippy
              gcc
              git
              pkg-config
              sqlite
              python3
            ];
          };
        }
      );
    };
}
