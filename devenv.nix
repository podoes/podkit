{ pkgs, ... }: {
  packages = with pkgs; [
    sqlx-cli
    resterm
    lazysql
    nixpacks
    python3
    # scripts/startup-order.sh profiles the server's start-up with callgrind.
    valgrind
    # scripts/build-bench.sh counts instructions with it.
    perf
    # webauthn-rs links OpenSSL.
    openssl
    # scripts/tlc.sh model-checks verification/tla.
    tlaplus18
    # The smoke test of the TypeScript client (sdk/ts) runs it with node.
    nodejs_24
  ];

  dotenv.enable = true;

  # A dev podkit (postgres, agent, server) in one terminal: see scripts/dev.sh.
  scripts.dev.exec = ''
    exec "$DEVENV_ROOT/scripts/dev.sh" "$@"
  '';

  languages.rust = {
    enable = true;
    # The version .github/workflows/ci.yml and the Dockerfile build with: rustfmt and clippy
    # change between releases, so another toolchain here passes the hooks and fails CI.
    channel = "stable";
    version = "1.100.0";
    components = [
      "rustc"
      "cargo"
      "clippy"
      "rustfmt"
      "rust-analyzer"
    ];
  };

  services = {
    postgres = {
      enable = true;
      package = pkgs.postgresql_18;
      initialDatabases = [
        {
          name = "podkit";
          user = "podkit";
          pass = "podkit";

          initialSQL = ''
            ALTER SCHEMA public OWNER TO podkit;
            GRANT ALL ON SCHEMA public TO podkit;
          '';
        }
      ];
      listen_addresses = "127.0.0.1";
      port = 5432;
    };
  };

  git-hooks.hooks = {
    rustfmt.enable = true;
    nixfmt.enable = true;

    clippy = {
      enable = true;
      entry = "env SQLX_OFFLINE=true cargo clippy --workspace --all-targets --all-features -- -D warnings";
      pass_filenames = false;
    };
  };
}
