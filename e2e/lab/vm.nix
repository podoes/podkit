# The NixOS lab for prova (lab "vm"): podkit's server and a local agent on `server`, two remote
# hosts to enroll over SSH (`rootless` as user podkit, `rootful` as root), `acme`, a pebble ACME
# CA, and `forgejo`, a git host with one administrator. The runner VM trusts the same CA.
{ pkgs, args }:
let
  bins = args.bins;
  setupToken = "e2e-setup-token-0123456789abcdef0123";
  ca = nodes: nodes.acme.test-support.acme.caCert;

  # Podkit clones over https or ssh only, so Forgejo serves https with a certificate the test CA
  # (which every node trusts) signs for its name.
  acmeCerts = "${pkgs.path}/nixos/tests/common/acme/server";
  forgejoCert = pkgs.runCommand "forgejo-cert" { nativeBuildInputs = [ pkgs.minica ]; } ''
    minica --ca-key ${acmeCerts}/ca.key.pem --ca-cert ${acmeCerts}/ca.cert.pem --domains forgejo
    mkdir $out
    cp forgejo/cert.pem forgejo/key.pem $out/
  '';

  common = { nodes, ... }: {
    virtualisation = {
      memorySize = 2048;
      cores = 2;
      diskSize = 8192;
      podman.enable = true;
      # A container made through the API gets a hosts file without the host's entries, so the
      # test network's names (acme.test) would not resolve inside podgate.
      containers.containersConf.settings.containers.base_hosts_file = "/etc/hosts";
    };
    environment.systemPackages = with pkgs; [
      git
      curl
      nftables
      jq
    ];
    users.users.podkit = {
      isNormalUser = true;
      uid = 1000;
      linger = true;
    };
    boot.kernel.sysctl."net.ipv4.ip_unprivileged_port_start" = 53;
    systemd.user.sockets.podman.wantedBy = [ "sockets.target" ];
    security.pki.certificateFiles = [ (ca nodes) ];
    environment.etc."podkit-e2e/pebble-ca.pem".source = ca nodes;
    # podkit refuses a custom domain that does not resolve.
    networking.hosts.${nodes.rootless.networking.primaryIPAddress} = [ "whoami.e2e.test" ];
    # Containers have no IPv6 route: leave the test network's IPv6 addresses out of /etc/hosts.
    systemd.services.hosts-ipv4-only = {
      wantedBy = [ "multi-user.target" ];
      before = [ "user@1000.service" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        grep -v '^2001:db8' /etc/hosts > /etc/hosts.ipv4 || true
        mv -f /etc/hosts.ipv4 /etc/hosts
      '';
    };
  };

  agentPath = with pkgs; [
    coreutils
    git
    podman
    nftables
    iproute2
    openssh
  ];
in
{
  nodes = {
    server = { lib, ... }: {
      imports = [ common ];
      services.postgresql = {
        enable = true;
        package = pkgs.postgresql_18;
        ensureDatabases = [ "podkit" ];
        ensureUsers = [
          {
            name = "podkit";
            ensureDBOwnership = true;
          }
        ];
        authentication = lib.mkForce ''
          local all all trust
          host all all 127.0.0.1/32 trust
          host all all ::1/128 trust
        '';
      };

      systemd.services.podkit-e2e-install = {
        wantedBy = [ "multi-user.target" ];
        before = [ "user@1000.service" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          home=/home/podkit
          mkdir -p $home/podkit/agents $home/.podkit/bin $home/.config/podkit
          install -m 755 ${bins}/podkit $home/podkit/podkit
          for f in ${bins}/podkit-agent-* ${bins}/podkit-firewall-*; do
            install -m 755 "$f" $home/podkit/agents/"$(basename "$f")"
          done
          install -m 755 ${bins}/podkit-agent-x86_64 $home/.podkit/bin/podkit-agent
          chown -R podkit:users $home/podkit $home/.podkit $home/.config
        '';
      };

      systemd.user.services.podkit-e2e-env = {
        unitConfig.ConditionUser = "podkit";
        wantedBy = [ "default.target" ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          f=$HOME/.config/podkit/server.env
          [ -e "$f" ] && exit 0
          umask 077
          cat > "$f" <<ENV
          DATABASE_URL=postgres://podkit@127.0.0.1:5432/podkit
          AGE_SECRET_KEY=$($HOME/podkit/podkit generate-key)
          HOST=0.0.0.0
          PORT=8080
          DATA_DIR=$HOME/.local/share/podkit
          LOCAL_AGENT_SOCKET=$HOME/.podkit/agent.sock
          AGENT_BINARIES_DIR=$HOME/podkit/agents
          SETUP_TOKEN=${setupToken}
          ACME_EMAIL=e2e@example.test
          ACME_DIRECTORY_URL=https://acme.test/dir
          ACME_CA_FILE=/etc/podkit-e2e/pebble-ca.pem
          OUTBOUND_PRIVATE=allow
          PUBLIC_URL=http://server:8080
          INGRESS_PROXY=podgate
          ENV
        '';
      };

      systemd.user.services.podkit-agent = {
        unitConfig = {
          ConditionUser = "podkit";
          Wants = [ "podman.socket" ];
          After = [ "podman.socket" ];
        };
        wantedBy = [ "default.target" ];
        path = agentPath;
        serviceConfig = {
          ExecStart = "/home/podkit/.podkit/bin/podkit-agent --data-dir /home/podkit/.podkit --podman-socket /run/user/1000/podman/podman.sock";
          Restart = "always";
          RestartSec = 2;
        };
      };

      systemd.user.services.podkit-server = {
        unitConfig = {
          ConditionUser = "podkit";
          Wants = [
            "podkit-agent.service"
            "podkit-e2e-env.service"
          ];
          After = [
            "podkit-agent.service"
            "podkit-e2e-env.service"
          ];
        };
        wantedBy = [ "default.target" ];
        path = agentPath;
        serviceConfig = {
          EnvironmentFile = "/home/podkit/.config/podkit/server.env";
          ExecStart = "/home/podkit/podkit/podkit";
          Restart = "always";
          RestartSec = 3;
        };
      };
    };

    rootless = { ... }: { imports = [ common ]; };

    rootful = { ... }: {
      imports = [ common ];
      systemd.sockets.podman.wantedBy = [ "sockets.target" ];
      # podkit writes its unit to /etc/systemd/system, which is a read-only link on NixOS.
      systemd.services.writable-units = {
        wantedBy = [ "multi-user.target" ];
        before = [ "sshd.service" ];
        path = [ pkgs.util-linux ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          real=$(readlink -f /etc/systemd/system)
          mkdir -p /var/lib/writable-units/up /var/lib/writable-units/work
          mount -t overlay overlay \
            -o lowerdir=$real,upperdir=/var/lib/writable-units/up,workdir=/var/lib/writable-units/work \
            "$real"
        '';
      };
    };

    forgejo = { config, ... }:
      let
        cfg = config.services.forgejo;
      in
      {
        virtualisation.memorySize = 1536;
        services.forgejo = {
          enable = true;
          database.type = "sqlite3";
          settings = {
            server = {
              DOMAIN = "forgejo";
              PROTOCOL = "https";
              HTTP_PORT = 3000;
              ROOT_URL = "https://forgejo:3000/";
              CERT_FILE = "${forgejoCert}/cert.pem";
              KEY_FILE = "${forgejoCert}/key.pem";
            };
            service.DISABLE_REGISTRATION = true;
            # Forgejo refuses to call a private address unless told it may: podkit's webhook
            # is one.
            webhook.ALLOWED_HOST_LIST = "*";
          };
        };
        systemd.services.forgejo-e2e-admin = {
          wantedBy = [ "multi-user.target" ];
          after = [ "forgejo.service" ];
          requires = [ "forgejo.service" ];
          path = [ cfg.package ];
          environment = {
            HOME = cfg.stateDir;
            FORGEJO_WORK_DIR = cfg.stateDir;
            FORGEJO_CUSTOM = cfg.customDir;
          };
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            User = cfg.user;
            Group = cfg.group;
          };
          script = ''
            forgejo admin user list | grep -q e2e-admin && exit 0
            forgejo admin user create --admin --username e2e-admin \
              --password e2e-password-0123456789 --email admin@e2e.test \
              --must-change-password=false
          '';
        };
      };

    acme = { nodes, ... }: {
      imports = [ "${pkgs.path}/nixos/tests/common/acme/server" ];
      # pebble finds the application's host name through /etc/hosts.
      networking.hosts.${nodes.rootless.networking.primaryIPAddress} = [ "whoami.e2e.test" ];
    };
  };

  driver = { nodes, ... }: {
    security.pki.certificateFiles = [ (ca nodes) ];
    environment.etc."podkit-e2e/pebble-ca.pem".source = ca nodes;
  };
}
