# What developing chibitempo needs, at the versions of
# flake.lock:
#
#   nix develop          a shell with Blood, clang, Node.js, Python and the linters
#   nix develop .#lint   only the linters of `make lint-all` (CI)
#   nix flake update     newer versions
#
# Two versions are not in flake.lock. Blood's is the one in package.blood, with
# the checksums of scripts/blood.sha256, as for scripts/install-blood.sh. The
# SDK's npm packages are those of sdk/typescript/package-lock.json.
{
  description = "chibitempo: durable workflows on a single binary";

  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.xz";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;

      # The systems that Blood has releases for, as those name them.
      hosts = {
        x86_64-linux = "linux-x86_64";
        aarch64-linux = "linux-arm64";
        aarch64-darwin = "macos-arm64";
      };
      eachSystem = f: lib.mapAttrs (system: _: f nixpkgs.legacyPackages.${system}) hosts;

      # The first group of `pattern` in the line of `file` that matches it.
      find =
        file: pattern:
        let
          found = lib.filter (m: m != null) (
            map (builtins.match pattern) (lib.splitString "\n" (builtins.readFile file))
          );
        in
        if found == [ ] then
          throw "${toString file}: no line matches ${pattern}"
        else
          lib.head (lib.head found);

      bloodVersion = find ./package.blood ''[[:space:]]*toolchain: "([0-9.]+)".*'';

      bloodFor =
        pkgs:
        let
          archive = "blood-${bloodVersion}-${hosts.${pkgs.stdenv.hostPlatform.system}}.tar.gz";
          loaded = pkgs.buildFHSEnv {
            name = "with-loader";
            targetPkgs = _: [ ];
            runScript = "";
          };
          launcher = pkgs.writeScript "blood" ''
            #!/bin/sh
            blood=@out@/libexec/blood/blood
            if "$blood" --version >/dev/null 2>&1; then exec "$blood" "$@"; fi
            exec ${loaded}/bin/with-loader "$blood" "$@"
          '';
        in
        pkgs.stdenvNoCC.mkDerivation {
          pname = "blood";
          version = bloodVersion;
          src = pkgs.fetchurl {
            url = "https://github.com/anomalyco/blood/releases/download/v${bloodVersion}/${archive}";
            sha256 = find ./scripts/blood.sha256 "([0-9a-f]{64})  ${lib.escapeRegex archive}";
          };
          sourceRoot = ".";
          # Blood accepts its standard library only from the unmodified
          # program, so this is no place for patchelf (nor strip). Without the
          # usual dynamic loader, as on NixOS, it runs in an environment that
          # has one.
          dontFixup = true;
          installPhase = ''
            runHook preInstall
            mkdir -p $out/libexec/blood $out/bin
            cp -r . $out/libexec/blood
            ${
              if pkgs.stdenv.hostPlatform.isLinux then
                "install -m 0755 ${launcher} $out/bin/blood && substituteInPlace $out/bin/blood --subst-var out"
              else
                "ln -s ../libexec/blood/blood $out/bin/blood"
            }
            runHook postInstall
          '';
          meta = {
            description = "Compiler of the Blood programming language";
            homepage = "https://github.com/anomalyco/blood";
            license = lib.licenses.mit;
            platforms = lib.attrNames hosts;
            mainProgram = "blood";
          };
        };

      # Blood calls clang, which links with lld.
      stdenvFor =
        pkgs:
        if pkgs.stdenv.hostPlatform.isLinux then
          pkgs.overrideCC pkgs.llvmPackages.stdenv (
            pkgs.llvmPackages.clang.override { inherit (pkgs.llvmPackages) bintools; }
          )
        else
          pkgs.llvmPackages.stdenv;

      lintersFor =
        pkgs: with pkgs; [
          actionlint
          editorconfig-checker
          gnumake
          hadolint
          nixfmt
          shellcheck
          typos
          zizmor
        ];
    in
    {
      packages = eachSystem (pkgs: {
        blood = bloodFor pkgs;
      });

      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell.override { stdenv = stdenvFor pkgs; } {
          packages = [
            self.packages.${pkgs.stdenv.hostPlatform.system}.blood
            pkgs.git
            pkgs.nodejs_24
            pkgs.python3
          ]
          ++ lintersFor pkgs;
          # For `make static`.
          buildInputs = lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.glibc.static;
          # Blood never fetches the packages of package.lock by itself.
          shellHook = ''
            if [ -f package.lock ]; then blood pkg fetch >/dev/null; fi
          '';
        };
        lint = pkgs.mkShellNoCC { packages = lintersFor pkgs; };
      });

      formatter = eachSystem (pkgs: pkgs.nixfmt);
    };
}
