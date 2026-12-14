# ren

One config, three OSes: `ren switch` builds and activates a machine's
configuration from one Nix flake on NixOS, nix-darwin and native Windows.

On Linux and macOS ren hands the work to [nh](https://github.com/nix-community/nh).
On Windows, where there is no Nix, it builds `windowsConfigurations.<host>`
on a machine that has Nix (over SSH), downloads the result (from a binary
cache first if one is configured, checking its signature and hash), unpacks it
as a numbered generation and activates it: files, merged settings, profile
includes and apps.

| Command | |
| --- | --- |
| `ren init` | Write `config.toml`: the host, the flake, the SSH builder, an optional cache. |
| `ren switch` | Build and activate. `--dry-run` shows what would change. |
| `ren build` | Build (and on Windows download) without activating. |
| `ren update [INPUT...]` | Update the flake's inputs: only `flake.lock` changes. |
| `ren upgrade` | `update`, then `switch`. |
| `ren rollback [N]` | Activate the previous generation, or generation N. |
| `ren generations` / `ren gc` | List generations; delete old ones (`--keep N`). |
| `ren apps apply` / `drift` | Windows: install declared apps, remove retired ones; report the difference from what is installed. |
| `ren hub` | Your own commands, declared in Nix (below). |

A command line goes to the first of: ren's own commands, your hub's, and
`nix` (with flakes on): `ren search nixpkgs ripgrep`, `ren develop`, `ren
repl`. `passthrough` in `config.toml` changes the last.

## Your hub, in Nix

ren's Home Manager module (`homeModules.default`) declares commands and a
theme; `ren <name>` runs one, `ren hub` lists them, `ren --help` shows them.

```nix
programs.ren = {
  enable = true;
  title = "my hub";
  theme = { header = "bold #ff79c6"; accent = "bright-cyan"; muted = "dim"; prefix = "» "; };
  commands.deploy = { description = "Deploy a machine"; exec = [ "hub" "deploy" ]; group = "Fleet"; };
  commands.hello = { description = "Greet"; script = ''echo "hello ''${1:-world}"''; };
};
```

Styles are words: `bold`, `dim`, `italic`, `underline`, a colour (`cyan`,
`bright-magenta`, `#rrggbb`) and `on <colour>`. The theme colours all of
ren's output.

## Build

```
nix build github:desu-renai/ren                 # this OS
nix build github:desu-renai/ren#ren-windows     # ren.exe, from Linux
```

`nix develop` has the toolchains for every target, Wine to run Windows tests,
and cargo-xwin for the MSVC target.

## nix-archive

`nix-archive/` is a fork of [cachix/nix-archive](https://github.com/cachix/nix-archive)
(Apache-2.0, its licence is in that directory) that adds restoring NARs on
Windows. It is a git subtree with its history; `git subtree split
--prefix=nix-archive` gives it back as a branch of its own.

## Licence

GPL-3.0-or-later; see [LICENSE](LICENSE). `nix-archive/` is Apache-2.0.
