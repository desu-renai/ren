# programs.ren (Home Manager): ren, its config.toml, and the hub: your own
# commands and theme. `ren <command>` runs one, `ren hub` lists them, and
# anything that is neither ren's nor yours goes to nix.
#
#   programs.ren = {
#     enable = true;
#     title = "desu's hub";
#     theme = { header = "bold #ff79c6"; accent = "bright-cyan"; prefix = "» "; };
#     commands.deploy = { description = "Deploy a machine"; exec = [ "hub" "deploy" ]; group = "Fleet"; };
#     commands.hello = { description = "Greet"; script = ''echo "hello $1"''; };
#   };
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.programs.ren;
  native = lib.importJSON ./native-commands.json;
  isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
  style = mkOption {
    type = types.nullOr types.str;
    default = null;
    description = "Words: bold, dim, italic, underline, a colour (cyan, bright-magenta, #ff79c6) and `on <colour>`.";
  };

  command =
    { name, ... }:
    {
      options = {
        description = mkOption {
          type = types.str;
          default = "";
        };
        exec = mkOption {
          type = types.nullOr (types.listOf types.str);
          default = null;
          example = [
            "hub"
            "deploy"
          ];
          description = "The program and its first arguments; the arguments given to `ren ${name}` follow.";
        };
        script = mkOption {
          type = types.nullOr types.lines;
          default = null;
          description = "A shell script instead of exec (strict mode, the arguments in $@).";
        };
        runtimeInputs = mkOption {
          type = types.listOf types.package;
          default = [ ];
          description = "Put on the script's PATH.";
        };
        env = mkOption {
          type = types.attrsOf types.str;
          default = { };
        };
        group = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "The heading it is listed under (default Commands).";
        };
      };
    };

  hub = {
    ren = 1;
    theme = lib.filterAttrs (_: v: v != null) cfg.theme;
    commands = lib.mapAttrs (
      name: c:
      {
        inherit (c) description env;
        exec =
          if c.script != null then
            [
              (lib.getExe (
                pkgs.writeShellApplication {
                  name = "ren-${name}";
                  text = c.script;
                  inherit (c) runtimeInputs;
                }
              ))
            ]
          else
            c.exec;
      }
      // lib.optionalAttrs (c.group != null) { inherit (c) group; }
    ) cfg.commands;
  }
  // lib.optionalAttrs (cfg.title != null) { inherit (cfg) title; };
in
{
  options.programs.ren = {
    enable = lib.mkEnableOption "ren";
    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
    };
    title = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Shown above the command list by `ren hub`.";
    };
    theme = mkOption {
      type = types.submodule {
        options = {
          header = style;
          section = style;
          success = style;
          warning = style;
          error = style;
          accent = style // {
            description = "Command names in `ren hub`.";
          };
          muted = style // {
            description = "Descriptions in `ren hub`.";
          };
          prefix = mkOption {
            type = types.nullOr types.str;
            default = null;
            description = "What starts a header line (default `== `).";
          };
        };
      };
      default = { };
    };
    commands = mkOption {
      type = types.attrsOf (types.submodule command);
      default = { };
    };
    settings = mkOption {
      type = (pkgs.formats.toml { }).type;
      default = { };
      description = "config.toml (see `ren init`); managed here, `ren init` cannot write it.";
    };
    hubFile = mkOption {
      type = types.path;
      readOnly = true;
      description = "The hub as ren reads it ($REN_HUB).";
    };
    finalPackage = mkOption {
      type = types.package;
      readOnly = true;
      description = "ren with $REN_HUB set to the hub.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        assertions = lib.flatten (
          lib.mapAttrsToList (name: c: [
            {
              assertion = (c.exec == null) != (c.script == null);
              message = "programs.ren.commands.${name}: set exactly one of exec and script.";
            }
            {
              assertion = !lib.elem name native;
              message = "programs.ren.commands.${name}: ren has a command of that name.";
            }
            {
              assertion = builtins.match "[a-z][a-z0-9-]*" name != null;
              message = "programs.ren.commands.${name}: names are lowercase letters, digits and dashes.";
            }
            {
              assertion = c.exec != [ ];
              message = "programs.ren.commands.${name}: exec is empty.";
            }
          ]) cfg.commands
        );
        programs.ren.hubFile = (pkgs.formats.json { }).generate "ren-hub.json" hub;
        programs.ren.finalPackage =
          pkgs.runCommand "ren-${cfg.package.version or "hub"}"
            {
              nativeBuildInputs = [ pkgs.makeWrapper ];
              meta.mainProgram = "ren";
            }
            ''
              makeWrapper ${lib.getExe cfg.package} $out/bin/ren --set REN_HUB ${cfg.hubFile}
            '';
        home.packages = [ cfg.finalPackage ];
      }
      (lib.mkIf (cfg.settings != { }) (
        let
          file = (pkgs.formats.toml { }).generate "ren-config.toml" cfg.settings;
        in
        # mkIf, not `if`: which options this sets must not depend on pkgs,
        # which Home Manager takes from config (infinite recursion otherwise).
        lib.mkMerge [
          (lib.mkIf isDarwin { home.file."Library/Application Support/ren/config.toml".source = file; })
          (lib.mkIf (!isDarwin) { xdg.configFile."ren/config.toml".source = file; })
        ]
      ))
    ]
  );
}
