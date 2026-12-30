# The NixOS lab for prova (lab "vm"): podkit's server and a local agent on `server`, two remote
# hosts to enroll over SSH (`rootless` as user podkit, `rootful` as root), `acme`, a pebble ACME
# CA, and `forgejo`, a git host with one administrator. The runner VM trusts the same CA.
{ pkgs, args }:
let
  bins = args.bins;
  setupToken = "e2e-setup-token-0123456789abcdef0123";
  ca = nodes: nodes.acme.test-support.acme.caCert;

  # Names served from `rootless` over HTTP-01: pebble finds them in the hosts file of `acme`.
  rootlessHosts = [
    "whoami.e2e.test"
    "tpl.e2e.test"
    "stack.e2e.test"
    "iac.e2e.test"
  ];

  # The zone BIND on `acme` holds. A host in it has no address for pebble, so only a TXT record
  # written over RFC 2136 (the TSIG key `acme.`) can prove it. podgate asks the zone's name
  # servers, found by an NS lookup through the resolver of the node it runs on, before it tells
  # the CA to look.
  dnsZone = "dns.e2e.test";
  dnsHost = "paths.${dnsZone}";
  tsigSecret = "cG9ka2l0LXRzaWctc2VjcmV0LWZvci10aGUtdGVzdA==";

  # podkit takes a backup target that is plain http only on localhost, so Garage's S3 API is
  # served over https by nginx on `garage`, with a certificate from a CA that only `server` trusts.
  s3 = {
    host = "garage.test";
    bucket = "podkit-pitr";
    accessKey = "GK0123456789abcdef01234567";
    secretKey = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
  };
  s3Certs = pkgs.runCommand "e2e-s3-certs" { nativeBuildInputs = [ pkgs.minica ]; } ''
    minica --ca-key ca.key.pem --ca-cert ca.cert.pem --domains ${s3.host}
    mkdir $out
    cp ca.cert.pem $out/ca.pem
    cp ${s3.host}/cert.pem ${s3.host}/key.pem $out/
  '';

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
      diskSize = 24576; # sparse: a shard pulls every image of its scenarios onto one node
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
    # Docker Hub limits anonymous pulls per address, and CI runners share theirs. Podman asks
    # Docker Hub itself for what the mirror lacks.
    environment.etc."containers/registries.conf.d/50-docker-hub-mirror.conf".text = ''
      [[registry]]
      location = "docker.io"
      [[registry.mirror]]
      location = "mirror.gcr.io"
    '';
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
    networking.hosts.${nodes.rootless.networking.primaryIPAddress} = rootlessHosts ++ [ dnsHost ];
    networking.hosts.${nodes.server.networking.primaryIPAddress} = [ "failover.e2e.test" ];
    networking.hosts.${nodes.acme.networking.primaryIPAddress} = [ "ns.${dnsZone}" ];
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
    server = { lib, nodes, ... }: {
      imports = [ common ];
      # Two Postgres containers run side by side while a database is restored.
      virtualisation.memorySize = lib.mkForce 3072;
      security.pki.certificateFiles = [ "${s3Certs}/ca.pem" ];
      networking.hosts.${nodes.garage.networking.primaryIPAddress} = [ s3.host ];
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
          SMTP_HOST=acme
          SMTP_PORT=1025
          SMTP_SECURITY=none
          SMTP_FROM=podkit@server.e2e.test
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
        environment.SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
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
        environment.SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
        serviceConfig = {
          EnvironmentFile = "/home/podkit/.config/podkit/server.env";
          ExecStart = "/home/podkit/podkit/podkit";
          Restart = "always";
          RestartSec = 3;
        };
      };
    };

    rootless = { nodes, ... }: {
      imports = [ common ];
      # Runs an agent of its own for `fleet.game_panel`, apart from the one podkit installs.
      users.users.panel = {
        isNormalUser = true;
        uid = 1001;
        linger = true;
      };
      # gVisor, so that the `runsc` runtime class can be tried on a rootless host.
      virtualisation.containers.containersConf.settings.engine.runtimes.runsc = [
        "${pkgs.gvisor}/bin/runsc"
      ];
      # Containers resolve through this node's resolver. BIND on `acme` answers for the zone and
      # forwards every other name to the user-mode network's resolver.
      networking.nameservers = [ nodes.acme.networking.primaryIPAddress ];
    };

    rootful = { ... }: {
      imports = [ common ];
      # The agent clones from Forgejo, whose certificate the test CA signed: git needs the bundle
      # that holds it, and a system service gets no login shell's variables.
      systemd.globalEnvironment = {
        SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
        GIT_SSL_CAINFO = "/etc/ssl/certs/ca-certificates.crt";
      };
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

    forgejo =
      { config, ... }:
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

    acme =
      { nodes, ... }:
      let
        zoneFile = pkgs.writeText "${dnsZone}.zone" ''
          $TTL 60
          @ IN SOA ns.${dnsZone}. admin.${dnsZone}. 1 3600 600 86400 60
          @ IN NS ns.${dnsZone}.
          ns IN A ${nodes.acme.networking.primaryIPAddress}
        '';
      in
      {
        imports = [ "${pkgs.path}/nixos/tests/common/acme/server" ];

        # Where podkit's own mail goes (`SMTP_HOST` on the server): a sink that keeps what it is
        # sent and lists it over HTTP, which the password reset scenario reads.
        systemd.services.mailpit = {
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            ExecStart = "${pkgs.mailpit}/bin/mailpit --smtp 0.0.0.0:1025 --listen 0.0.0.0:8025";
            DynamicUser = true;
            Restart = "always";
          };
        };
        # pebble finds the application's host name through /etc/hosts.
        networking.hosts = {
          ${nodes.rootless.networking.primaryIPAddress} = rootlessHosts;
          ${nodes.server.networking.primaryIPAddress} = [ "failover.e2e.test" ];
        };

        # The name server of `dnsZone`, which takes TSIG-signed updates. It resolves everything
        # else through the user-mode network (10.0.2.3), so nodes can use it as their only resolver
        # and pebble, which asks the local resolver, finds the TXT records.
        services.bind = {
          enable = true;
          forwarders = [ "10.0.2.3" ];
          cacheNetworks = [ "any" ];
          extraOptions = ''
            dnssec-validation no;
            empty-zones-enable no;
          '';
          extraConfig = ''
            key "acme" { algorithm hmac-sha256; secret "${tsigSecret}"; };
          '';
          zones.${dnsZone} = {
            master = true;
            file = "${dnsZone}.zone";
            extraConfig = ''
              allow-update { key "acme"; };
            '';
          };
          # named works in /run/named, where the zone and its journal are writable; the check
          # builds the configuration in a fake directory.
          preCheckConfig = ''
            mkdir -p /tmp/test-fake-directory-for-named-checkconf
            cp ${zoneFile} /tmp/test-fake-directory-for-named-checkconf/${dnsZone}.zone
          '';
        };
        systemd.services.bind.preStart = ''
          [ -e /run/named/${dnsZone}.zone ] || install -m 644 ${zoneFile} /run/named/${dnsZone}.zone
        '';
      };

    garage = { ... }: {
      virtualisation.memorySize = 768;
      virtualisation.diskSize = 4096;
      services.garage = {
        enable = true;
        package = pkgs.garage_2;
        settings = {
          replication_factor = 1;
          db_engine = "sqlite";
          rpc_bind_addr = "127.0.0.1:3901";
          rpc_public_addr = "127.0.0.1:3901";
          rpc_secret = "5c1915fa04d0b6739675c61bf5907eb0fe3d9c69850c83820f51b4d25d13868c";
          s3_api = {
            s3_region = "garage";
            api_bind_addr = "127.0.0.1:3900";
          };
        };
      };
      services.nginx = {
        enable = true;
        virtualHosts.${s3.host} = {
          onlySSL = true;
          sslCertificate = "${s3Certs}/cert.pem";
          sslCertificateKey = "${s3Certs}/key.pem";
          locations."/" = {
            proxyPass = "http://127.0.0.1:3900";
            # The request is signed for this host name and streamed: a base backup is one upload.
            extraConfig = ''
              proxy_http_version 1.1;
              proxy_set_header Host $host;
              proxy_request_buffering off;
              proxy_buffering off;
              client_max_body_size 0;
            '';
          };
        };
      };
      systemd.services.garage-e2e-init = {
        wantedBy = [ "multi-user.target" ];
        after = [ "garage.service" ];
        requires = [ "garage.service" ];
        path = [
          pkgs.garage_2
          pkgs.coreutils
        ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          for _ in $(seq 120); do garage status >/dev/null 2>&1 && break; sleep 1; done
          garage status >/dev/null
          if ! garage bucket info ${s3.bucket} >/dev/null 2>&1; then
            garage layout assign -z e2e -c 1G "$(garage node id -q 2>/dev/null | head -1 | cut -d@ -f1)"
            garage layout apply --version 1
            garage key import --yes -n e2e ${s3.accessKey} ${s3.secretKey}
            garage bucket create ${s3.bucket}
            garage bucket allow --read --write --owner ${s3.bucket} --key e2e
          fi
        '';
      };
    };
  };

  driver = { nodes, ... }: {
    security.pki.certificateFiles = [ (ca nodes) ];
    environment.etc."podkit-e2e/pebble-ca.pem".source = ca nodes;
    # The git providers smoke section signs a certificate for its stand-in with the test CA.
    environment.etc."podkit-e2e/ca.key.pem".source = "${acmeCerts}/ca.key.pem";
  };
}
