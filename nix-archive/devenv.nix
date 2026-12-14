{ pkgs, ... }:

{
  languages.rust.enable = true;

  # Used as the live differential oracles by the compatibility tests: Nix for
  # NAR and Git object hashing, Git for the Git objects themselves.
  packages = [ pkgs.nix pkgs.git ];
}
