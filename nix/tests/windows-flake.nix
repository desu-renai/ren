# The flake the windows-native check switches to, with Nix and ren under Wine.
{
  outputs = { self }: {
    windowsConfigurations.desktop.ren = {
      manifest = {
        ren = 1;
        revision = self.rev or self.dirtyRev or null;
        files = [
          {
            src = "zed.json";
            dst = "%APPDATA%\\Zed\\settings.json";
          }
        ];
      };
      files."zed.json" = builtins.toJSON {
        theme = "One Dark";
        vim_mode = true;
      };
    };
  };
}
