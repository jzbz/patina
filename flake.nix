{
  description = "Media player powered by mpv, with Jellyfin and YouTube clients";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = nixpkgs.lib.importTOML ./Cargo.toml;

      runtimeLibsFor =
        pkgs: with pkgs; [
          fontconfig
          libGL
          libx11
          libxcursor
          libxi
          libxkbcommon
          libxrandr
          mpv-unwrapped
          wayland
        ];

      mkPatina =
        pkgs:
        let
          inherit (pkgs) lib;
          runtimeLibs = runtimeLibsFor pkgs;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "patina";
          version = cargoToml.package.version;

          src = self;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = with pkgs; [
            makeWrapper
            pkg-config
          ];

          buildInputs = [ pkgs.freetype ] ++ runtimeLibs;

          nativeCheckInputs = with pkgs; [
            cacert
            procps
            tzdata
          ];

          # cacert's setup hook exports a CA bundle for the Jellyfin TLS tests, the
          # history tests need a time zone database, and the download tests use ps.
          preCheck = ''
            export TZDIR="${pkgs.tzdata}/share/zoneinfo"
          '';

          postInstall = ''
            install -Dm644 packaging/linux/video.patina.Patina.desktop \
              $out/share/applications/video.patina.Patina.desktop
            install -Dm644 packaging/linux/video.patina.Patina.metainfo.xml \
              $out/share/metainfo/video.patina.Patina.metainfo.xml
            for size in 16 24 32 48 64 128 256 512; do
              install -Dm644 "packaging/icons/patina-''${size}.png" \
                "$out/share/icons/hicolor/''${size}x''${size}/apps/video.patina.Patina.png"
            done
            install -Dm644 ui/icons/patina.svg \
              $out/share/icons/hicolor/scalable/apps/video.patina.Patina.svg
          '';

          postFixup = ''
            wrapProgram $out/bin/patina \
              --suffix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs} \
              --suffix PATH : ${
                lib.makeBinPath (
                  with pkgs;
                  [
                    deno
                    ffmpeg
                    yt-dlp
                  ]
                )
              }
          '';

          nativeInstallCheckInputs = [ pkgs.versionCheckHook ];
          doInstallCheck = true;

          meta = {
            description = "Media player powered by mpv, with Jellyfin and YouTube clients";
            homepage = "https://patina.video/";
            license = lib.licenses.mit;
            mainProgram = "patina";
            platforms = lib.platforms.linux;
          };
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        patina = mkPatina pkgs;
        default = patina;
      });

      overlays.default = final: _prev: {
        patina = mkPatina final;
      };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.patina ];
          packages = with pkgs; [
            clippy
            deno
            ffmpeg
            rustfmt
            yt-dlp
          ];
          env.LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (runtimeLibsFor pkgs);
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
