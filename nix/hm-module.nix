flake:
{ config, lib, pkgs, ... }:

let
  cfg = config.programs.transcriber;
  system = pkgs.stdenv.hostPlatform.system;
  json = pkgs.formats.json { };

  # Where the daemon keeps its files. Passed to the units explicitly so the
  # daemon's paths and its sandbox's ReadWritePaths can't disagree.
  configDir = "${config.xdg.configHome}/transcriber";
  dataDir = "${config.xdg.dataHome}/transcriber";
  xdgEnvironment = [
    "XDG_CONFIG_HOME=${config.xdg.configHome}"
    "XDG_DATA_HOME=${config.xdg.dataHome}"
  ];

  # DBus activation file content. Exec= is required by the spec but ignored
  # when SystemdService= is set, so we point at coreutils' `true` so the path
  # is valid on NixOS (where /bin/false does not exist).
  dbusServiceText = ''
    [D-BUS Service]
    Name=org.transcriber.Daemon
    Exec=${pkgs.coreutils}/bin/true
    SystemdService=transcriber-daemon.service
  '';

  # The daemon's sandbox (ProtectSystem=strict) leaves $HOME read-only except
  # its two ReadWritePaths, so create those — and carry over the pre-rename
  # "voice-transcriber" dirs — outside the sandbox ("+" prefix) before start.
  prepareDirs = pkgs.writeShellScript "transcriber-prepare-dirs" ''
    set -eu
    for d in ${lib.escapeShellArg config.xdg.configHome} ${lib.escapeShellArg config.xdg.dataHome}; do
      if [ -d "$d/voice-transcriber" ] && [ ! -e "$d/transcriber" ]; then
        ${pkgs.coreutils}/bin/mv "$d/voice-transcriber" "$d/transcriber"
      fi
      ${pkgs.coreutils}/bin/mkdir -p "$d/transcriber"
    done
  '';

  # Unset key files are left out, so they don't blank one set in the GUI.
  declared = cfg.config // {
    providers = lib.mapAttrs
      (_: p: lib.filterAttrs (n: v: !(n == "api_key_file" && v == null)) p)
      cfg.config.providers;
  };
  declaredFile = pkgs.writeText "transcriber-config.json" (builtins.toJSON declared);
  mergeConfig = pkgs.writeShellApplication {
    name = "transcriber-merge-config";
    runtimeInputs = with pkgs; [ coreutils diffutils gnugrep jq ];
    text = ''
      PATH="${cfg.package}/libexec:$PATH"
    '' + builtins.readFile ./merge-config.sh;
  };

  sections = [
    "version" "providers" "transcription" "polish" "vocabulary" "recording"
    "delivery" "history" "overlay"
  ];
  oldKeys = lib.subtractLists sections (lib.attrNames cfg.config);
  keyFiles = lib.filter (f: f != null)
    (lib.mapAttrsToList (_: p: p.api_key_file) cfg.config.providers);
  isSet = v: v != null && v != "";
  inlineKeys =
    map (id: "providers.${id}.api_key")
      (lib.attrNames (lib.filterAttrs (_: p: isSet (p.api_key or null)) cfg.config.providers))
    ++ lib.filter (k: lib.hasSuffix "api_key" k && isSet cfg.config.${k}) oldKeys;
in {

  options.programs.transcriber = {
    enable = lib.mkEnableOption "transcriber (voice-to-text daemon + Wayland overlay)";

    package = lib.mkOption {
      type = lib.types.package;
      default = flake.packages.${system}.default;
      defaultText = lib.literalExpression "transcriber.packages.\${system}.default";
      description = ''
        The transcriber package providing the daemon, overlay, and
        settings binaries. Defaults to this flake's build of the workspace.
      '';
    };

    enableOverlay = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Run the overlay, which shows the recording and delivers the text on
        Hyprland, Sway and KDE. Without it nothing puts the text anywhere, unless
        you use the GNOME extension.
      '';
    };

    enableSettingsApp = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Install a .desktop entry for the GTK settings GUI.";
    };

    autostart = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Start the daemon and overlay with graphical-session.target. GNOME, KDE,
        uwsm and home-manager's Hyprland and Sway modules all start that
        target. If your compositor doesn't, have it run
        `systemctl --user start transcriber-overlay.service`; the daemon starts
        on first use either way.
      '';
    };

    waylandDisplay = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      visible = false;
      description = ''
        Deprecated and ignored. The units now inherit WAYLAND_DISPLAY from
        the session environment that the compositor imports into the systemd
        user manager (home-manager's Hyprland/Sway modules, uwsm and KDE all
        do this).
      '';
    };

    offline = {
      enable = lib.mkEnableOption "offline transcription with whisper.cpp (models are downloaded separately)";

      package = lib.mkPackageOption pkgs "whisper-cpp" {
        extraDescription = "Override it for GPU support, e.g. `pkgs.whisper-cpp-vulkan`.";
      };
    };

    config = lib.mkOption {
      type = lib.types.nullOr (lib.types.submodule {
        freeformType = json.type;
        options.providers = lib.mkOption {
          default = { };
          description = "Transcription and polishing services, by id.";
          type = lib.types.attrsOf (lib.types.submodule {
            freeformType = json.type;
            options.api_key_file = lib.mkOption {
              type = lib.types.nullOr lib.types.str;
              default = null;
              example = lib.literalExpression "config.sops.secrets.groq-api-key.path";
              description = ''
                File to read this provider's API key from when it is needed.
                Takes precedence over a key entered in the settings app.
              '';
            };
          });
        };
      });
      default = null;
      example = lib.literalExpression ''
        {
          providers.groq.api_key_file = config.sops.secrets.groq-api-key.path;
          transcription.language = "en";
          delivery.mode = "paste";
          polish.enabled = true;
        }
      '';
      description = ''
        Settings to merge into `''${xdg.configHome}/transcriber/config.json` on every
        home-manager switch. Objects merge key by key and declared values win;
        whatever you don't declare keeps its value on disk, so settings changed
        in the GUI survive. Lists are replaced as a whole. The file stays a
        regular, writable file (mode 0600). A file that can't be parsed is left
        alone, with a warning.

        Leave null to leave the file entirely to the daemon and the GUI.

        These values are copied into the world-readable Nix store: use
        `providers.<id>.api_key_file` for API keys, never `api_key`.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];

    warnings =
      lib.optional (cfg.waylandDisplay != null) ''
        programs.transcriber.waylandDisplay is deprecated and ignored: the
        services now inherit WAYLAND_DISPLAY from the session environment.
        Remove it from your configuration.
      ''
      ++ lib.optionals (cfg.config != null) (
        lib.optional (inlineKeys != [ ]) ''
          programs.transcriber.config contains API keys (${lib.concatStringsSep ", " inlineKeys}).
          They end up in the Nix store, which every user of this machine can
          read. Use providers.<id>.api_key_file instead.
        ''
        ++ lib.optional (oldKeys != [ ]) ''
          programs.transcriber.config: ${lib.concatStringsSep ", " oldKeys} are not sections of
          the current config format. Version 1 keys still work; anything else is
          ignored. See the README for the current names.
        ''
      );

    assertions = lib.optional (cfg.config != null) {
      assertion = lib.all (f: lib.hasPrefix "/" f && !lib.hasPrefix builtins.storeDir f) keyFiles;
      message = ''
        programs.transcriber.config.providers.<id>.api_key_file must be the
        absolute path of a file outside the Nix store, as sops-nix and agenix
        provide. Write it as a string, not a path literal, which would copy the
        key into the store.
      '';
    };

    # DBus activation: the first call (e.g. a hotkey running `transcriber
    # toggle`) starts the daemon if it isn't running yet.
    xdg.dataFile."dbus-1/services/org.transcriber.Daemon.service".text = dbusServiceText;

    # ── Daemon ──────────────────────────────────────────────────────────────
    systemd.user.services.transcriber-daemon = {
      Unit = {
        Description = "Transcriber Daemon";
        Documentation = "https://github.com/Craig-StJean/transcriber";
        After = [ "graphical-session.target" ];
        PartOf = [ "graphical-session.target" ];
      };
      Service = {
        Type = "dbus";
        BusName = "org.transcriber.Daemon";
        ExecStartPre = "+${prepareDirs}";
        ExecStart = "${cfg.package}/bin/transcriber-daemon";
        Restart = "on-failure";
        RestartSec = 3;
        # Time to finish writing a recording that a stop interrupts.
        TimeoutStopSec = 15;
        Environment = [ "RUST_LOG=info" ] ++ xdgEnvironment
          ++ lib.optional cfg.offline.enable
            "TRANSCRIBER_WHISPER_CLI=${lib.getExe' cfg.offline.package "whisper-cli"}";

        # Hardening. No ProtectHome: audio goes through PipeWire/PulseAudio
        # sockets under $XDG_RUNTIME_DIR, and the config/data dirs are in $HOME.
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ReadWritePaths = [ configDir dataDir ];
        RestrictAddressFamilies = "AF_UNIX AF_INET AF_INET6 AF_NETLINK";
      };
      Install = lib.mkIf cfg.autostart {
        WantedBy = [ "graphical-session.target" ];
      };
    };

    # ── Overlay ─────────────────────────────────────────────────────────────
    systemd.user.services.transcriber-overlay = lib.mkIf cfg.enableOverlay {
      Unit = {
        Description = "Transcriber Overlay (wlroots/KDE)";
        Documentation = "https://github.com/Craig-StJean/transcriber";
        After = [ "graphical-session.target" "transcriber-daemon.service" ];
        PartOf = [ "graphical-session.target" ];
      };
      Service = {
        Type = "simple";
        ExecStart = "${cfg.package}/bin/transcriber-overlay";
        # Exits 0 without wlr-layer-shell, so this can't restart-loop on GNOME.
        Restart = "on-failure";
        RestartSec = 3;
        # XDG dirs as for the daemon: the overlay reads config.json too.
        Environment = [ "RUST_LOG=info" ] ++ xdgEnvironment;
        # Kept minimal: it needs the Wayland socket, the session bus and the
        # virtual keyboard.
        NoNewPrivileges = true;
      };
      Install = lib.mkIf cfg.autostart {
        WantedBy = [ "graphical-session.target" ];
      };
    };

    # ── Settings GUI .desktop entry ─────────────────────────────────────────
    xdg.desktopEntries = lib.mkIf cfg.enableSettingsApp {
      transcriber-settings = {
        name = "Transcriber Settings";
        comment = "Configure voice transcription and view history";
        exec = "${cfg.package}/bin/transcriber-settings";
        icon = "audio-input-microphone";
        terminal = false;
        type = "Application";
        categories = [ "Utility" "AudioVideo" ];
        settings = {
          Keywords = "voice;transcription;microphone;speech;whisper;";
          StartupWMClass = "org.transcriber.Settings";
        };
      };
    };

    # ── Optional declarative config.json ───────────────────────────────────
    # Merged onto the live file rather than linked from the store, so the
    # settings GUI can keep saving to it. See the `config` option.
    home.activation.transcriberMergeConfig = lib.mkIf (cfg.config != null)
      (lib.hm.dag.entryAfter [ "writeBoundary" ] ''
        run ${lib.getExe mergeConfig} ${lib.escapeShellArg configDir} ${declaredFile}
        # A running daemon picks the change up; a stopped one isn't started. On
        # an upgrade from 0.1 the old daemon is still the one running, and it
        # must not look: it would replace the new format with its own defaults.
        # It has no Toggle, and systemd is about to restart it anyway.
        if ${pkgs.systemd}/bin/busctl --user --auto-start=no introspect \
            org.transcriber.Daemon /org/transcriber/Daemon org.transcriber.Daemon 2>/dev/null \
            | ${pkgs.gnugrep}/bin/grep '^\.Toggle ' >/dev/null; then
          run --silence ${pkgs.systemd}/bin/busctl --user --auto-start=no call \
            org.transcriber.Daemon /org/transcriber/Daemon org.transcriber.Daemon ReloadConfig || true
        fi
      '');
  };
}
