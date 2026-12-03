{ pkgs, ... }:

{
  packages = [
    pkgs.sqlx-cli
    pkgs.pkg-config
    pkgs.openssl
    pkgs.jq
    pkgs.gawk
    pkgs.rsync
  ];

  dotenv.enable = true;

  languages.rust = {
    enable = true;
  };

  languages.javascript = {
    enable = true;
    package = pkgs.nodejs_26;
    pnpm.enable = true;
  };

  services.postgres = {
    enable = true;
    package = pkgs.postgresql_17;
    initialDatabases = [{ name = "libris"; }];
    listen_addresses = "127.0.0.1";
  };

  processes = {
    api.exec = "cd services/api && cargo run --bin api -- serve";
    worker.exec = "cd services/api && cargo run --bin api -- worker";
    scheduler.exec = "cd services/api && cargo run --bin api -- scheduler";
    watcher.exec = "cd services/api && cargo run --bin api -- inbox-watch";
    web.exec = "cd apps/web && pnpm dev";
  };
}
