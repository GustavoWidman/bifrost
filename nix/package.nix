{
  lib,
  craneLib,
  installShellFiles,
  upstreamer,
}:
let
  root = ../.;

  sources = craneLib.fileset.commonCargoSources root;

  args = {
    src = lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions [
        sources
        ../src/pages
      ];
    };
    strictDeps = true;
  };

  cargoVendorDir = craneLib.vendorCargoDeps args;

  # the dependency build sees the workspace's own crates at version 0.0.0, so a
  # release that only bumps the version reuses the cached dependency build
  locked = builtins.readFile ../Cargo.lock;
  workspace = builtins.filter (package: !(package ? source)) (builtins.fromTOML locked).package;
  entry = name: version: ''
    name = "${name}"
    version = "${version}"
  '';
  unversionedLock =
    let
      versioned = map (package: entry package.name package.version) workspace;
      unversioned = map (package: entry package.name "0.0.0") workspace;
    in
    assert lib.assertMsg (lib.all (lib.flip lib.hasInfix locked) versioned)
      "Cargo.lock lays out bifrost's own entry differently than expected";
    builtins.toFile "Cargo.lock" (builtins.replaceStrings versioned unversioned locked);

  # its name, version and vendored sources are given, so crane never reads
  # this generated source while evaluating
  cargoArtifacts = craneLib.buildDepsOnly (
    removeAttrs args [ "src" ]
    // {
      inherit cargoVendorDir;
      pname = "bifrost";
      version = "0.0.0";
      dummySrc = craneLib.mkDummySrc (
        args
        // {
          src = lib.fileset.toSource {
            inherit root;
            fileset = lib.fileset.difference sources ../Cargo.lock;
          };
          cargoLock = unversionedLock;
          cleanCargoTomlFilter =
            path:
            craneLib.filters.cargoTomlDefault path
            &&
              path != [
                "package"
                "version"
              ];
        }
      );
    }
  );
in
craneLib.buildPackage (
  args
  // {
    inherit cargoArtifacts;

    doCheck = false;

    nativeBuildInputs = [ installShellFiles ];

    # the skill tells a coding agent how to use the bifrost it's installed with
    postInstall = ''
      mkdir -p $out/share/bifrost
      cp -r --no-preserve=mode ${../skills} $out/share/bifrost/skills
      installShellCompletion --cmd bifrost \
        --bash <($out/bin/bifrost completions bash) \
        --fish <($out/bin/bifrost completions fish) \
        --zsh <($out/bin/bifrost completions zsh)
    '';

    passthru.checks = {
      # the tests run the keeper with a real proxy, on loopback, which darwin's
      # sandbox has to be asked for
      test = craneLib.cargoTest (
        args
        // {
          inherit cargoArtifacts;
          BIFROST_TEST_UPSTREAMER = lib.getExe upstreamer;
          __darwinAllowLocalNetworking = true;
        }
      );
      fmt = craneLib.cargoFmt { inherit (args) src; };
      clippy = craneLib.cargoClippy (
        args
        // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        }
      );
    };

    meta = {
      description = "Public previews of local ports, over your own tailnet and your own proxy";
      homepage = "https://github.com/GustavoWidman/bifrost";
      license = lib.licenses.mit;
      mainProgram = "bifrost";
    };
  }
)
