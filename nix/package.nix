{
  lib,
  stdenv,
  rustPlatform,
  buildPackages,
  # Check deps
  dbus,
  versionCheckHook,
}: let
  cargoTOML = lib.importTOML ../Cargo.toml;
in
  rustPlatform.buildRustPackage (finalAttrs: {
    pname = "watt";
    version = cargoTOML.workspace.package.version;
    __structuredAttrs = true;

    src = let
      fs = lib.fileset;
      s = ../.;
    in
      fs.toSource {
        root = s;
        fileset = fs.unions [
          (s + /.cargo)
          (s + /crates)
          (s + /xtask)
          (s + /dbus)

          (s + /Cargo.lock)
          (s + /Cargo.toml)
        ];
      };

    cargoBuildFlags = ["-p" "watt" "-p" "xtask"];
    cargoLock.lockFile = "${finalAttrs.src}/Cargo.lock";
    enableParallelBuilding = true;
    useNextest = true;

    # xtask doesn't support passing --target
    # but nix hooks expect the folder structure from when it's set
    env.CARGO_BUILD_TARGET = stdenv.hostPlatform.rust.cargoShortTarget;

    nativeCheckInputs = [dbus];
    nativeInstallCheckInputs = [versionCheckHook];
    versionCheckProgram = "${placeholder "out"}/bin/${finalAttrs.meta.mainProgram}";
    versionCheckProgramArg = "--version";
    doInstallCheck = true;

    postInstall = let
      emulator = stdenv.hostPlatform.emulator buildPackages;
    in
      lib.optionalString (stdenv.hostPlatform.emulatorAvailable buildPackages) ''
        # Install required files with the 'dist' task
        ${emulator} $out/bin/xtask dist \
          --completions-dir $out/share/completions
      ''
      + ''
        # Install Watt's dbus
        install -Dm644 dbus/net.hadess.PowerProfiles.conf \
          $out/share/dbus-1/system.d/net.hadess.PowerProfiles.conf
        install -Dm644 dbus/dev.notashelf.watt.policy \
          $out/share/polkit-1/actions/dev.notashelf.watt.policy

        # Avoid populating PATH with an 'xtask' command.
        rm $out/bin/xtask
      '';

    meta = {
      description = "Automatic CPU speed & power optimizer for Linux";
      longDescription = ''
        Watt is a CPU speed & power optimizer for Linux. It uses
        the CPU frequency scaling driver to set the CPU frequency
        governor and the CPU power management driver to set the CPU
        power management mode.
      '';
      homepage = "https://github.com/NotAShelf/watt";
      mainProgram = "watt";
      maintainers = [lib.maintainers.NotAShelf];
      license = lib.licenses.mpl20;
      platforms = lib.platforms.linux;
    };
  })
