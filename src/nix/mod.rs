//! The parts of Nix ren speaks natively, so Windows needs no Nix installed:
//! NAR unpacking (here: written for Windows, since Cachix's nix-archive
//! restores through `std::os::unix`) and binary-cache metadata (Cachix's
//! nix-narinfo and nix-derivation crates).

pub mod nar;
