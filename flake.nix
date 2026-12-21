{
  description = "Transcriber: press a hotkey, speak, and the text lands in the window you were in";

  inputs = {
    # A release channel, so a standalone build is cached. It has to be 26.05 or
    # newer: the settings app needs libadwaita 1.9. (Not staging-next, which is
    # uncached and at times doesn't evaluate.) Consumers that set
    # `inputs.nixpkgs.follows` override this.
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

        # Same pinned toolchain (MSRV + clippy and the formatter) that rustup,
        # CI and the release build use. The fallback only matters while the
        # file is untracked (flakes can't see untracked files).
        rustToolchain =
          if builtins.pathExists ./rust-toolchain.toml
          then pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml
          else pkgs.rust-bin.stable.latest.default;

        # Single source of truth for the version: the workspace Cargo.toml.
        cargoVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

        inherit (pkgs) lib;

        # Only what the build reads, so editing docs doesn't rebuild it.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.difference
            (lib.fileset.unions [
              ./Cargo.toml ./Cargo.lock ./core ./client ./cli ./daemon ./app ./overlay ./extension
            ])
            (lib.fileset.maybeMissing ./extension/tests);
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        # Native tools needed to *build* the workspace.
        # - pkg-config: locate system libs (gtk4, alsa, …)
        # - wrapGAppsHook4: wraps installed GTK4 binaries so they can find GSettings
        #   schemas, GDK-pixbuf loaders, libadwaita styling, etc. at runtime.
        nativeBuildInputs = with pkgs; [
          pkg-config
          wrapGAppsHook4
        ];

        # C libraries the binaries need between them; each links only what it
        # uses.
        buildInputs = with pkgs; [
          # daemon: audio capture via cpal → ALSA backend.
          alsa-lib
          # daemon: rusqlite. Its `bundled` feature no longer applies under
          # NixOS 26.11, whose cargo setup hook sets
          # LIBSQLITE3_SYS_USE_PKG_CONFIG=1 and so links the system library.
          sqlite

          # overlay + settings: GTK4 stack.
          gtk4
          glib
          libadwaita
          graphene
          gdk-pixbuf
          pango
          cairo

          # overlay: wlr-layer-shell window placement.
          gtk4-layer-shell

          # overlay: Wayland client.
          wayland
        ];

        transcriber = rustPlatform.buildRustPackage {
          pname = "transcriber";
          version = cargoVersion;

          inherit src;
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.installShellFiles pkgs.makeWrapper ];
          inherit buildInputs;

          # The tests need no display, network or sound, so they run in the
          # Nix sandbox.
          cargoBuildFlags = [ "--workspace" ];
          cargoTestFlags = [ "--workspace" ];
          # The HTTPS client won't start without certificates, even to talk to
          # the tests' own servers.
          nativeCheckInputs = [ pkgs.cacert ];

          postInstall = ''
            # Only for the home-manager module, so not on PATH.
            mkdir -p $out/libexec
            mv $out/bin/transcriber-config-upgrade $out/libexec/

            # pw-play, for playing recordings from the history. A suffix, so
            # the system's own PipeWire tools win.
            wrapProgram $out/bin/transcriber-settings \
              --suffix PATH : ${lib.makeBinPath [ pkgs.pipewire ]}

            ext=$out/share/gnome-shell/extensions/transcriber@local
            mkdir -p $ext
            cp -r extension/. $ext/
            glib-compile-schemas $ext/schemas
          '' + lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
            for shell in bash zsh fish; do
              $out/bin/transcriber completions $shell > completion.$shell || true
              if [ -s completion.$shell ]; then
                installShellCompletion --cmd transcriber --$shell completion.$shell
              fi
            done
          '';

          meta = with pkgs.lib; {
            description = "Voice-to-text for Linux desktops, on a global hotkey";
            homepage = "https://github.com/Craig-StJean/transcriber";
            license = licenses.mit;
            platforms = platforms.linux;
            mainProgram = "transcriber";
          };
        };

        # Just the helper the merge script needs, so its check takes seconds.
        configUpgrade = rustPlatform.buildRustPackage {
          pname = "transcriber-config-upgrade";
          version = cargoVersion;
          inherit src;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "transcriber-core" ];
          cargoTestFlags = [ "-p" "transcriber-core" ];
        };

        # A check that runs `script` in a copy of everything that isn't
        # compiled.
        check = name: tools: script: pkgs.runCommand "transcriber-${name}" {
          nativeBuildInputs = tools;
          files = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./install.sh ./install-remote.sh ./update.sh ./scripts ./nix ./deploy ./extension ./Cargo.toml
              # The extension's tests compare it with these.
              ./core ./client
            ];
          };
        } ''
          cd $files
          ${script}
          touch $out
        '';
      in {
        packages = {
          default = transcriber;
          transcriber = transcriber;
        };

        checks = {
          package = transcriber;

          merge-config = check "merge-config" [ configUpgrade pkgs.jq ] ''
            bash nix/tests/merge-config.sh nix/merge-config.sh
          '';

          module = import ./nix/tests/module.nix { inherit self pkgs; };

          installer = check "installer" [ pkgs.glib.dev pkgs.curl ] ''
            bash scripts/tests/installer.sh
          '';

          shellcheck = check "shellcheck" [ pkgs.shellcheck ] ''
            shellcheck install.sh install-remote.sh update.sh scripts/*.sh scripts/tests/*.sh nix/*.sh nix/tests/*.sh
          '';
        } // lib.optionalAttrs (builtins.pathExists ./extension/tests/run.js) {
          # On a bus that can't start services, so never near a real daemon.
          extension = check "extension" [ pkgs.gjs pkgs.dbus ] ''
            export HOME=$TMPDIR
            dbus-run-session --config-file=extension/tests/bus.conf -- gjs -m extension/tests/run.js
          '';
        };

        # `nix develop` — full build environment for `cargo build` locally.
        devShells.default = pkgs.mkShell {
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ [
            rustToolchain
            pkgs.rust-analyzer
          ];
        };

        # `nix run` defaults to opening the settings GUI.
        apps.default = {
          type = "app";
          program = "${transcriber}/bin/transcriber-settings";
        };
      }
    ) // {
      # System-agnostic outputs. The HM module is curried with `self` so it can
      # default `programs.transcriber.package` to this flake's build of
      # the workspace.
      homeManagerModules.default = import ./nix/hm-module.nix self;
      homeManagerModules.transcriber = import ./nix/hm-module.nix self;
    };
}
