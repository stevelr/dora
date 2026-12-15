{ pkgs, ... }:
pkgs.rustPlatform.buildRustPackage {
  pname = "dora";
  version = (fromTOML (pkgs.lib.readFile ./bin/Cargo.toml)).package.version;

  src = ./.;
  # Vendored with fetchCargoVendor: update this hash whenever Cargo.lock changes
  # (set it to `pkgs.lib.fakeHash`, build, and copy the `got:` hash).
  # `cargoLock.lockFile` cannot be used: Cargo.lock has two `dotenvy-0.15.7`
  # crates (ours from git, sqlx-macros' from crates.io), which collide in
  # importCargoLock's vendor directory.
  cargoHash = "sha256-+kTgdKv9e8XQChLnZ48qq5sa85Ti18r42TcDwrexKeg=";

  # disable tests
  checkType = "debug";
  doCheck = false;

  nativeBuildInputs = with pkgs; [
    installShellFiles
    pkg-config
  ];
  buildInputs = with pkgs; [
    # aws-lc-sys (via rustls) links the system AWS-LC under nixpkgs (AWS_LC_SYS_USE_SYSTEM=1)
    aws-lc
    openssl
    sqlite
    sqlx-cli
    (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
  ];

  # We need to create a testing database for the binary to compile
  # because of post-build tests.
  DATABASE_URL = "sqlite://./em.db?mode=rwc";
  preBuild = with pkgs; ''
    ${sqlx-cli}/bin/sqlx database create
    ${sqlx-cli}/bin/sqlx migrate run
  '';

  # postInstall = with lib; ''
  #   installShellCompletion --cmd ${pname}\
  #     --bash ./autocompletion/${pname}.bash \
  #     --fish ./autocompletion/${pname}.fish \
  #     --zsh  ./autocompletion/_${pname}
  # '';

  meta.mainProgram = "dora";
}
