{
  description = "ren: one config, three OSes (NixOS, nix-darwin and native Windows from one flake)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = {
      url = "github:nix-community/fenix/ede7beb86fc1342d2d268cff54ca39b382058e11";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane/32daa78aa882b7a43c508d1d5a5ad18a7968d731"; # v0.24.0
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
      crane,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAll = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      windowsTarget = "x86_64-pc-windows-gnu";

      perSystem =
        pkgs:
        let
          rust = fenix.packages.${pkgs.stdenv.buildPlatform.system};
          # Native cargo/rustc plus the standard library of every target ren ships for.
          toolchain = rust.combine [
            rust.stable.cargo
            rust.stable.rustc
            rust.stable.clippy
            rust.stable.rustfmt
            rust.stable.rust-src
            rust.targets.x86_64-pc-windows-gnu.stable.rust-std
            rust.targets.x86_64-pc-windows-msvc.stable.rust-std
            rust.targets.aarch64-apple-darwin.stable.rust-std
            rust.targets.x86_64-unknown-linux-gnu.stable.rust-std
          ];
          craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;
          # Cargo and Rust files, the README nix-archive's lib.rs includes as its
          # docs, and the command names the Home Manager module shares with ren.
          src = lib.cleanSourceWith {
            src = ./.;
            name = "source";
            filter =
              path: type:
              craneLib.filterCargoSources path type
              || lib.hasSuffix "/nix-archive/README.md" path
              || lib.hasSuffix "/nix/native-commands.json" path;
          };
          common = {
            inherit src;
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly common;

          # The nix-archive fork, as its own crate with its own lock file; its
          # tests read fixtures, so the source is not reduced to Rust files.
          narArgs = {
            src = lib.cleanSource ./nix-archive;
            strictDeps = true;
            cargoExtraArgs = "--locked --all-features";
          };

          # Windows, cross-compiled with the mingw-w64 linker; tests run under Wine.
          mingw = pkgs.pkgsCross.mingw-msvcrt-x86_64;
          linker = "${mingw.stdenv.cc}/bin/${mingw.stdenv.cc.targetPrefix}cc";
          cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };
          windowsArgs = common // {
            inherit cargoVendorDir;
            pname = "ren";
            CARGO_BUILD_TARGET = windowsTarget;
            CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = linker;
            TARGET_CC = linker;
            depsBuildBuild = [ mingw.stdenv.cc ];
            # The exe carries no build or store path (panic locations included).
            preConfigure = ''
              export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="--remap-path-prefix=$NIX_BUILD_TOP=ren --remap-path-prefix=${cargoVendorDir}=crates -L native=${mingw.windows.pthreads}/lib"
            '';
          };
          windowsDeps = craneLib.buildDepsOnly (windowsArgs // { doCheck = false; });
          wine = pkgs.wineWow64Packages.minimal;

          # What cargo-xwin drives for the MSVC target, unwrapped: Nix's cc wrapper
          # would add host flags (-fPIC, Linux includes) to clang-cl's command line.
          # Only these three names, so the unwrapped `clang` stays off PATH.
          xwinTools = pkgs.runCommand "xwin-llvm-tools" { } ''
            mkdir -p $out/bin
            ln -s ${pkgs.llvmPackages.clang-unwrapped}/bin/clang-cl $out/bin/
            ln -s ${pkgs.llvmPackages.lld}/bin/lld-link $out/bin/
            ln -s ${pkgs.llvmPackages.llvm}/bin/llvm-lib $out/bin/
          '';
        in
        {
          packages = {
            default = craneLib.buildPackage (
              common
              // {
                inherit cargoArtifacts;
                meta.mainProgram = "ren";
              }
            );
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # ren.exe for native Windows.
            ren-windows = craneLib.buildPackage (
              windowsArgs
              // {
                cargoArtifacts = windowsDeps;
                doCheck = false;
                dontStrip = true;
                allowedReferences = [ ];
                postInstall = ''
                  if grep -a -o -E '(/nix/store|/build/|/home/|/Users/|/tmp/)[[:alnum:]_./+-]*' $out/bin/ren.exe | sort -u | grep .; then
                    echo "ren.exe embeds build paths" >&2
                    exit 1
                  fi
                '';
                meta.mainProgram = "ren";
              }
            );
          };

          checks = {
            test = craneLib.cargoTest (common // { inherit cargoArtifacts; });
            clippy = craneLib.cargoClippy (
              common
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );
            fmt = craneLib.cargoFmt { inherit src; };
            nix-archive-test = craneLib.cargoTest (
              narArgs // { cargoArtifacts = craneLib.buildDepsOnly narArgs; }
            );
            # programs.ren evaluated (stand-ins for Home Manager's own options)
            # and the ren it makes run: hub commands, `ren hub`, the help text.
            hub-module =
              let
                stub = {
                  options = {
                    assertions = lib.mkOption {
                      type = lib.types.listOf lib.types.unspecified;
                      default = [ ];
                    };
                    home.packages = lib.mkOption {
                      type = lib.types.listOf lib.types.package;
                      default = [ ];
                    };
                    home.file = lib.mkOption {
                      type = lib.types.attrsOf lib.types.anything;
                      default = { };
                    };
                    xdg.configFile = lib.mkOption {
                      type = lib.types.attrsOf lib.types.anything;
                      default = { };
                    };
                  };
                };
                eval =
                  ren:
                  lib.evalModules {
                    specialArgs = { inherit pkgs; };
                    modules = [
                      stub
                      self.homeModules.default
                      {
                        programs.ren = ren // {
                          enable = true;
                        };
                      }
                    ];
                  };
                failed = ren: map (a: a.message) (lib.filter (a: !a.assertion) (eval ren).config.assertions);
                good =
                  (eval {
                    title = "test hub";
                    theme.header = "bold #ff79c6";
                    commands.greet = {
                      description = "Say hello";
                      script = ''echo "hello $1"'';
                    };
                    commands.where = {
                      exec = [
                        "echo"
                        "from-exec"
                      ];
                      group = "Fleet";
                    };
                  }).config.programs.ren;
              in
              assert failed { } == [ ];
              assert
                lib.length (failed {
                  commands.switch.exec = [ "x" ];
                }) == 1;
              assert
                lib.length (failed {
                  commands.Bad.script = "x";
                }) == 1;
              assert
                lib.length (failed {
                  commands.both = {
                    exec = [ "x" ];
                    script = "x";
                  };
                }) == 1;
              pkgs.runCommand "ren-hub-module" { } ''
                export HOME=$TMPDIR
                ren=${lib.getExe good.finalPackage}
                $ren hub | tee hub.txt
                grep -q '== test hub' hub.txt
                grep -q 'Fleet:' hub.txt
                grep -q 'greet  Say hello' hub.txt
                test "$($ren greet world)" = "hello world"
                test "$($ren where x)" = "from-exec x"
                $ren --help | grep -q 'Fleet (hub):'
                touch $out
              '';
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # Where the Windows code (registry, UAC, NTFS restore) actually compiles.
            clippy-windows = craneLib.cargoClippy (
              windowsArgs
              // {
                cargoArtifacts = windowsDeps;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );
            # The test suite as Windows runs it, under Wine.
            test-windows = craneLib.cargoTest (
              windowsArgs
              // {
                cargoArtifacts = windowsDeps;
                nativeBuildInputs = [ wine ];
                CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER = "wine";
                preCheck = ''
                  export WINEPREFIX=$TMPDIR/wine WINEDEBUG=-all
                  wineboot --init >/dev/null 2>&1 || true
                '';
              }
            );
          };

          devShells.default = craneLib.devShell {
            packages = [
              pkgs.cargo-xwin
              xwinTools
              pkgs.cargo-nextest
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              mingw.stdenv.cc
              wine
            ];
            env = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = linker;
              CC_x86_64_pc_windows_gnu = linker;
              CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER = "wine";
              CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS = "-L native=${mingw.windows.pthreads}/lib";
              CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER = "wine";
              WINEDEBUG = "-all";
            };
          };
        };
      all = forAll perSystem;
    in
    {
      packages = lib.mapAttrs (_: s: s.packages) all;
      checks = lib.mapAttrs (_: s: s.checks) all;
      devShells = lib.mapAttrs (_: s: s.devShells) all;
      formatter = forAll (pkgs: pkgs.nixfmt);
      homeModules = {
        ren = import ./nix/home-module.nix self;
        default = self.homeModules.ren;
      };
    };
}
