# AGENTS.md

Rules for anyone changing ren, people and coding agents alike. The first two
are hard rules: a change that breaks them is not done.

## 1. No Rust file over 400 lines

Every `.rs` file under `src/` and `tests/` stays at 400 lines or fewer,
tests included. `tests/policy.rs` checks this in `cargo test`, so it fails
on every OS in CI.

- When a file would go over, split it along a real seam: a submodule for one
  concern (`src/switch.rs` came out of `main.rs`), or the unit tests into
  `<module>/tests.rs` (as `src/activate/tests.rs`).
- Don't squeeze code under the limit: no longer lines, no merged statements,
  no deleted comments or tests. `rustfmt.toml` sets the width (120).
- `nix-archive/` is upstream code (a git subtree) and is exempt.

## 2. Every ren command works on every OS, the same way

ren is one config for NixOS, nix-darwin and native Windows. A user who knows
`ren <command>` on one OS must be able to rely on it on the others.

- **The same command line.** Every subcommand and flag exists on all three
  OSes. Never put `#[cfg(...)]` on a `Cmd` variant, an argument or a hub
  feature. Platform code lives below the command, in leaf modules
  (`apps/sys.rs`, `unix.rs`, the `sys` modules), and `main.rs` picks the
  implementation at run time.
- **The same meaning.** `switch` builds and activates; `update` changes only
  the lock file; `upgrade` is `update` then `switch`; `rollback` returns to
  the previous generation; `gc` keeps the newest N. How each OS does it can
  differ, but not what happens to the user's machine.
- **The same result.** The same exit codes (0 for success, the child's code
  when ren hands off), the same `--dry-run` promise (nothing changes), and
  output in the same shape through `ui` (headers, sections, `error:`).
- **Fail out loud, never differently.** If an OS cannot do something yet,
  say so: an error naming the command, the OS and what is missing. Never
  silently do something else or nothing.
- **The resolution order is the same everywhere:** ren's own commands, then
  the hub's (declared in Nix), then `nix`. Adding a native command also adds
  its name to `nix/native-commands.json` (a unit test checks this; the Home
  Manager module refuses hub commands with those names).
- **Tested on all three.** A behaviour test goes in the shared suite, which
  CI runs on Linux, macOS, Windows under Wine (mingw and MSVC) and real
  Windows. A test is `#[cfg]`-gated only when what it tests is.

### Known gaps (close them; add no new ones)

- `rollback` and `generations` read ren's own generation store, which only
  Windows fills. On NixOS and nix-darwin they should use the system's
  generations (through nh or the profile).
- `gc` without `--keep` hands off to `nh clean all` on Linux and macOS,
  which uses nh's retention rather than ren's `keep`.
- `build` prints the unpacked generation on Windows but nh's output
  elsewhere.
- `apps` is Windows-only in effect (winget, MSI, the registry); elsewhere it
  should report "no applications declared" in the same form.
- `diff` prints nh's closure diff on Linux and macOS but the file-level
  preview of a switch on Windows.
- Windows generations made by evaluating (no `[ssh]` builder) hold text
  only: nothing is built, so a configuration that needs a build (a compiled
  app, a binary file) still needs the builder.

## Nix on Windows

ren uses Nix on the machine itself (`nix.exe` beside `ren.exe`, else on
PATH): no SSH and no second machine. The flake's `nix-windows` package is
Nix cross-built for Windows, plus a CA bundle (OpenSSL there does not
read the Windows certificate store), with `nix/patches/nix-windows.patch`:

- the evaluator writes a store path as `/C:\…`, the store as `C:\…`; both
  are accepted as the same store path, in both directions;
- a temporary directory in the store is not locked, as Windows has
  byte-range locks on files only.

Keep the patch small and Windows-only (`#ifdef _WIN32`), so it can go
upstream. The `windows-native` check runs `ren switch` with it under Wine.

## Building and checking

```
nix develop                        # toolchains, mingw, Wine, cargo-xwin
cargo test                         # native
cargo test --target x86_64-pc-windows-gnu          # under Wine
XWIN_ACCEPT_LICENSE=1 cargo xwin test --target x86_64-pc-windows-msvc
nix flake check -L                 # what CI runs on Linux and macOS
```

Before you're done: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`
(native and `--target x86_64-pc-windows-gnu`), and `nix flake check`. Format
Nix with `nix fmt`.

## Conventions

- Errors: `anyhow` with context that names the file, command or host.
  Output goes through `ui`, which applies the hub's theme. Don't print
  colours directly.
- Untrusted input (generations, caches, manifests) is checked before use:
  paths stay inside their root, hashes and signatures are verified, unknown
  JSON fields are errors (`deny_unknown_fields`).
- The hub file and the generation manifest are versioned (`"ren": 1`). A
  change that older ren can't read bumps the version.
- `nix-archive/`: changes go in their own commits, in upstream's style (its
  own `rustfmt.toml`) and with its tests, so `git subtree split
  --prefix=nix-archive` stays a clean series to offer upstream.
- CI runs untrusted pull-request code: no secrets, read-only token, actions
  pinned to a commit.
