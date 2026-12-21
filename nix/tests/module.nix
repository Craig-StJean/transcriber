# Evaluates the home-manager module against stand-ins for the options it sets,
# which saves this flake a home-manager input.
{ self, pkgs }:

let
  inherit (pkgs) lib;

  any = lib.mkOption { type = lib.types.attrsOf lib.types.anything; default = { }; };
  list = lib.mkOption { type = lib.types.listOf lib.types.anything; default = [ ]; };

  eval = settings: (lib.evalModules {
    specialArgs = {
      inherit pkgs;
      lib = lib.extend (_: _: { hm.dag.entryAfter = after: data: { inherit after data; }; });
    };
    modules = [
      self.homeManagerModules.default
      {
        options = {
          home = { packages = list; activation = any; };
          xdg = {
            configHome = lib.mkOption { default = "/home/u/.config"; };
            dataHome = lib.mkOption { default = "/home/u/.local/share"; };
            dataFile = any;
            desktopEntries = any;
          };
          systemd.user.services = any;
          warnings = list;
          assertions = list;
        };
        # Any package will do; the real one takes minutes to build.
        config.programs.transcriber = { enable = true; package = pkgs.emptyDirectory; } // settings;
      }
    ];
  }).config;

  fails = c: lib.any (a: !a.assertion) c.assertions;
  daemon = c: c.systemd.user.services.transcriber-daemon.Service;

  plain = eval { };
  full = eval {
    offline.enable = true;
    config = {
      providers.groq.api_key_file = "/run/secrets/groq";
      providers.custom.url = "http://localhost:8000/v1";
      transcription.language = null;
    };
  };
  inline = eval { config.providers.groq.api_key = "k"; };
  old = eval { config = { groq_api_key = "k"; language = "en"; }; };
  storeKey = eval { config.providers.groq.api_key_file = "${builtins.storeDir}/x/key"; };

  results = {
    "nothing declared: the file is left alone" = !(plain.home.activation ? transcriberMergeConfig);
    "nothing declared: no warnings" = plain.warnings == [ ] && !(fails plain);
    "the sandbox lets the daemon write its files" =
      (daemon plain).ReadWritePaths == [ "/home/u/.config/transcriber" "/home/u/.local/share/transcriber" ];
    "whisper.cpp only when asked for" =
      !(lib.any (lib.hasPrefix "TRANSCRIBER_WHISPER_CLI=") (daemon plain).Environment)
      && lib.any (lib.hasPrefix "TRANSCRIBER_WHISPER_CLI=${builtins.storeDir}/") (daemon full).Environment;
    "a full config is accepted" = full.warnings == [ ] && !(fails full);
    "inline keys are warned about" = lib.length inline.warnings == 1;
    "version 1 keys are warned about" = lib.length old.warnings == 2;
    "a key file in the store is refused" = fails storeKey;
  };
  failed = lib.attrNames (lib.filterAttrs (_: ok: !ok) results);

  # Read from the activation script itself, without building what it runs.
  script = full.home.activation.transcriberMergeConfig.data;
  declared = lib.findFirst (lib.hasInfix "transcriber-config.json") null (lib.splitString " " (lib.replaceStrings [ "\n" ] [ " " ] script));
in
assert lib.assertMsg (failed == [ ]) "module checks failed: ${lib.concatStringsSep "; " failed}";
pkgs.runCommand "transcriber-module" { nativeBuildInputs = [ pkgs.jq ]; inherit declared; } ''
  jq -e '. == {"providers":{"groq":{"api_key_file":"/run/secrets/groq"},"custom":{"url":"http://localhost:8000/v1"}},"transcription":{"language":null}}' "$declared"
  touch $out
''
