{
  description = "TotalMix Wayland autonome en Rust pour RME HDSP 9652";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      
      libPath = with pkgs; lib.makeLibraryPath [
        wayland
        libxkbcommon
        libGL
        alsa-lib
      ];
      
      binPath = with pkgs; lib.makeBinPath [
        alsa-utils
        pipewire
        pulseaudio
      ];
    in {
      devShells.${system}.default = pkgs.mkShell {
        buildInputs = with pkgs; [
          cargo
          rustc
          pkg-config
          alsa-lib
          alsa-utils
          pipewire
          pulseaudio
          wayland
          libxkbcommon
          libGL
        ];
        LD_LIBRARY_PATH = libPath;
      };

      packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
        pname = "rme9652-totalmix";
        version = "0.1.0";
        src = ./.;
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = with pkgs; [ pkg-config makeWrapper ];
        buildInputs = with pkgs; [ alsa-lib wayland libxkbcommon libGL ];
        postInstall = ''
          wrapProgram $out/bin/rme9652-totalmix \
            --prefix LD_LIBRARY_PATH : "${libPath}" \
            --prefix PATH : "${binPath}"
        '';
      };
    };
}