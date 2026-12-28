-- The estate of `rich::seed`: team 1 holds every kind of resource, the first of each kind has
-- id 1 (the tests fill every path parameter with it). A bytea value `seal:<text>` is replaced
-- by `<text>` encrypted. Times are relative to now, so "3 days ago" stays true tomorrow.

-- `:password` is the hash of every account's password.
INSERT INTO users (id, name, email, password_hash, instance_admin, created_at, updated_at) VALUES
  (1, 'alice', 'alice@example.com', ':password', TRUE, now() - interval '60 days', now() - interval '60 days'),
  (2, 'bob', 'bob@example.com', ':password', FALSE, now() - interval '50 days', now() - interval '50 days'),
  (3, 'vera', 'vera@example.com', ':password', FALSE, now() - interval '45 days', now() - interval '45 days');
INSERT INTO teams (id, name, slug, logo, created_at, updated_at) VALUES
  (1, 'alice', 'alice', '', now() - interval '60 days', now() - interval '60 days'),
  (2, 'bob', 'bob', '', now() - interval '50 days', now() - interval '50 days'),
  (4, 'empty', 'empty', '', now() - interval '5 days', now() - interval '5 days');
INSERT INTO team_members (id, team_id, user_id, role_id, joined_at) VALUES
  (1, 1, 1, 1, now() - interval '60 days'),
  (2, 2, 2, 1, now() - interval '50 days'),
  (3, 1, 3, 5, now() - interval '45 days'),
  (4, 4, 1, 1, now() - interval '5 days');
INSERT INTO servers (id, team_id, name, hostname, podman_socket_path, is_local, status, created_at)
VALUES (1, 1, 'local', 'localhost', '/run/podman.sock', TRUE, 'active', now() - interval '60 days');
UPDATE servers SET agent_version = '0.99.0', arch = 'x86_64', podman_version = '5.4.0', podman_rootless = TRUE, last_seen_at = now() WHERE team_id = 1;

INSERT INTO ssh_keys (id, team_id, name, algorithm, public_key, fingerprint, private_key, created_by, created_at)
VALUES (1, 1, 'deploy', 'ed25519', 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPublic', 'SHA256:abcdef', 'seal:private', 1, now() - interval '30 days');
INSERT INTO servers (id, team_id, name, hostname, ssh_port, ssh_user, ssh_key_id, podman_socket_path, is_local, status, status_message, created_at)
VALUES (10, 1, 'edge-fra', '10.0.0.10', 22, 'podkit', 1, '/run/podman.sock', FALSE, 'unreachable', 'ssh: connection refused', now() - interval '20 days'),
       (11, 1, 'new-box', '10.0.0.11', 22, 'root', 1, '/run/podman.sock', FALSE, 'pending', NULL, now() - interval '1 days');
INSERT INTO server_firewalls (server_id, enabled, ssh_sources) VALUES (1, TRUE, '{10.0.0.0/8}');
INSERT INTO server_firewall_rules (id, server_id, proto, port, source, note) VALUES (1, 1, 'tcp', 8080, '10.0.0.0/8', 'admin panel');

INSERT INTO projects (id, team_id, name, slug, created_at) VALUES
  (1, 1, 'Shop', 'shop', now() - interval '40 days'),
  (2, 1, 'Blog', 'blog', now() - interval '10 days');
-- Each project was born with its `production` environment, under the project's id.
INSERT INTO environments (id, project_id, name, slug, position) VALUES (3, 1, 'Staging', 'staging', 1);
INSERT INTO registries (id, team_id, name, url, username, password, created_at)
VALUES (1, 1, 'ghcr', 'ghcr.io', 'shop-bot', 'seal:token', now() - interval '9 days');
INSERT INTO git_providers (id, team_id, kind, name, base_url, credentials, created_by, created_at)
VALUES (1, 1, 'gitea', 'forge', 'https://forge.example.com', 'seal:{"type":"token","token":"t"}', 1, now() - interval '9 days');
INSERT INTO dns_providers (id, team_id, name, config, zones, secret)
VALUES (1, 1, 'hooks', '{"kind":"webhook","url":"https://dns.example.com/hook"}', '{example.com}', 'seal:secret');
INSERT INTO cloudflare_accounts (id, team_id, name, account_id, api_token)
VALUES (1, 1, 'shop-cf', '0123456789abcdef0123456789abcdef', 'seal:cf-token');
INSERT INTO secret_providers (id, team_id, name, kind, config, checked_at, check_failure)
VALUES (1, 1, 'vault', 'vault', 'seal:{"kind":"vault","address":"https://vault.example.com","auth":{"method":"token","token":"t"}}', now() - interval '1 hours', NULL);
INSERT INTO secret_provider_assignments (provider_id, project_id) VALUES (1, 1);

INSERT INTO applications (id, project_id, environment_id, server_id, name, slug, repo_url, git_ref, container_port, source_kind, image, registry_id, webhook_secret, memory_limit_mb, cpu_limit, sleeping, created_at) VALUES
  (1, 1, 1, 1, 'storefront', 'storefront', 'https://forge.example.com/shop/storefront', 'main', 8080, 'git', NULL, NULL, 'seal:hook', 512, 1.5, FALSE, now() - interval '30 days'),
  (2, 1, 1, 1, 'worker', 'worker', NULL, 'main', 9000, 'image', 'ghcr.io/shop/worker:1.2', 1, 'seal:hook', NULL, NULL, FALSE, now() - interval '20 days'),
  (3, 1, 3, 10, 'preview', 'preview', 'https://github.com/traefik/whoami', 'master', 80, 'git', NULL, NULL, NULL, NULL, NULL, TRUE, now() - interval '2 days'),
  (4, 1, 1, 1, 'tools', 'tools', NULL, 'main', 8000, 'image', 'ghcr.io/shop/mcp:2', NULL, NULL, NULL, NULL, FALSE, now() - interval '4 days');
INSERT INTO deployments (id, application_id, status, commit_sha, image_tag, container_id, error_message, triggered_by, created_at, started_at, finished_at) VALUES
  (1, 1, 'running', '0123456789abcdef0123456789abcdef01234567', 'storefront:1', 'c-storefront', NULL, 1, now() - interval '3 days', now() - interval '3 days', now() - interval '3 days' + interval '90 seconds'),
  (2, 1, 'failed', 'fedcba9876543210fedcba9876543210fedcba98', NULL, NULL, 'build failed: exit status 1', 1, now() - interval '2 days', now() - interval '2 days', now() - interval '2 days' + interval '40 seconds'),
  (3, 2, 'crashed', NULL, 'ghcr.io/shop/worker:1.2', 'c-worker', 'container exited with code 137', 1, now() - interval '5 days', now() - interval '5 days', now() - interval '5 days' + interval '30 seconds'),
  (4, 3, 'queued', NULL, NULL, NULL, NULL, 1, now() - interval '5 hours', NULL, NULL),
  (5, 4, 'running', NULL, 'ghcr.io/shop/mcp:2', 'c-tools', NULL, 1, now() - interval '4 days', now() - interval '4 days', now() - interval '4 days' + interval '20 seconds');
INSERT INTO env_vars (id, application_id, key, value) VALUES (1, 1, 'DATABASE_URL', 'seal:postgres://x'), (2, 1, 'LOG_LEVEL', 'seal:info');
INSERT INTO shared_env_vars (id, team_id, project_id, environment_id, key, value, is_secret, created_by) VALUES
  (1, 1, NULL, NULL, 'REGION', 'seal:eu', FALSE, 1),
  (2, 1, 1, 1, 'API_KEY', 'seal:key', TRUE, 1);
INSERT INTO custom_domains (id, application_id, hostname) VALUES (1, 1, 'shop.example.com');
INSERT INTO access_rules (application_id, allow_cidrs, security_headers, redirect_https) VALUES (1, '{10.0.0.0/8}', TRUE, TRUE);
INSERT INTO access_users (application_id, username, password_hash) VALUES (1, 'qa', 'x');
INSERT INTO autodeploy_settings (application_id, enabled, branch_patterns) VALUES (1, TRUE, '{main}');
-- Far ahead: a weekly one is active for part of its day, and the page says so.
INSERT INTO autodeploy_freezes (application_id, kind, utc_offset_minutes, starts_at, ends_at, note, created_by) VALUES (1, 'once', 0, '2099-01-03 00:00+00', '2099-01-05 00:00+00', 'weekend', 1);
INSERT INTO application_health (application_id, kind, path, expect_status) VALUES (1, 'http', '/healthz', 200);
INSERT INTO application_replicas (application_id, replicas, max_surge, max_unavailable) VALUES (2, 2, 1, 0);
INSERT INTO preview_settings (application_id, enabled) VALUES (1, TRUE);
INSERT INTO previews (id, team_id, project_id, application_id, number, title, head_ref, head_sha, state, detail, from_fork, approved, created_at, last_activity_at)
VALUES (1, 1, 1, 1, 7, 'Add cart', 'cart', 'abcdef0', 'awaiting_approval', '', TRUE, FALSE, now() - interval '2 days', now() - interval '2 days');
INSERT INTO mcp_servers (application_id, transport, path) VALUES (4, 'http', '/mcp');
INSERT INTO application_mcp_links (application_id, mcp_application_id, key_hash, key) VALUES (1, 4, 'hash', 'seal:mcp-key');

INSERT INTO databases (id, project_id, environment_id, server_id, name, engine, version, credentials, public_port, status, status_message, container_id, memory_limit_mb, created_at) VALUES
  (1, 1, 1, 1, 'orders', 'postgres', '17', 'seal:{"username":"podkit","password":"pw","database":"podkit"}', 15432, 'running', NULL, 'c-orders', 1024, now() - interval '30 days'),
  (2, 1, 1, 1, 'cache', 'redis', '8', 'seal:{"username":"podkit","password":"pw","database":"podkit"}', NULL, 'stopped', NULL, NULL, NULL, now() - interval '12 days'),
  (3, 1, 3, 10, 'legacy', 'mysql', '8.4', 'seal:{"username":"podkit","password":"pw","database":"podkit"}', NULL, 'failed', 'image pull failed', NULL, NULL, now() - interval '6 days');

INSERT INTO backup_targets (id, team_id, name, endpoint, region, bucket, path_style, prefix, access_key_id, secret_access_key)
VALUES (1, 1, 'offsite', 'https://s3.example.com', 'eu-1', 'backups', TRUE, 'podkit', 'AKIA', 'seal:s3-secret');
UPDATE databases SET backup_target_id = 1, backup_schedule = '0 3 * * *', backup_keep = 7, backup_next_run_at = now() + interval '1 days' WHERE id = 1;
INSERT INTO backups (id, database_id, target_id, status, object_key, size_bytes, sha256, error, triggered_by, created_at, finished_at) VALUES
  (1, 1, 1, 'succeeded', 'podkit/orders-1', 1048576, repeat('a', 64), NULL, 1, now() - interval '1 days', now() - interval '1 days'),
  (2, 1, 1, 'failed', NULL, NULL, NULL, 'upload failed: 403', 1, now() - interval '2 days', now() - interval '2 days');
INSERT INTO restore_drills (id, database_id, backup_id, status, tables_found, source_tables, created_at, finished_at, duration_ms)
VALUES (1, 1, 1, 'passed', 12, 12, now() - interval '1 days', now() - interval '1 days', 4200);

INSERT INTO model_files (id, team_id, server_id, repo, revision, selection, total_bytes, downloaded_bytes, status, volume_name, error) VALUES
  (1, 1, 1, 'acme/small-gguf', 'main', '{"files":["small.gguf"]}', 1000000000, 1000000000, 'ready', 'models-1', NULL),
  (2, 1, 1, 'acme/big-gguf', 'main', '{"files":["big.gguf"]}', 9000000000, 100000000, 'failed', 'models-2', 'disk full');
INSERT INTO models (id, project_id, environment_id, server_id, model_files_id, name, slug, engine, image, port, served_name, context_size, gpu, status, error, container_id, memory_limit_mb, created_at) VALUES
  (1, 1, 1, 1, 1, 'assistant', 'assistant', 'llama_cpu', 'ghcr.io/ggml-org/llama.cpp:server', 8080, 'assistant', 4096, FALSE, 'running', NULL, 'c-assistant', 2048, now() - interval '8 days'),
  (2, 1, 1, 1, 1, 'coder', 'coder', 'llama_cpu', 'ghcr.io/ggml-org/llama.cpp:server', 8080, 'coder', 8192, TRUE, 'failed', 'out of memory', NULL, NULL, now() - interval '3 days');
INSERT INTO application_models (application_id, model_id, is_default) VALUES (1, 1, TRUE);

INSERT INTO stacks (id, project_id, environment_id, server_id, name, slug, compose_yaml, env, status, status_message, created_at) VALUES
  (1, 1, 1, 1, 'observability', 'observability', E'services:\n  grafana:\n    image: grafana/grafana\n    volumes: [data:/var/lib/grafana]\nvolumes:\n  data:\n', 'seal:{"GF_PASSWORD":"pw"}', 'running', NULL, now() - interval '15 days'),
  (2, 1, 1, 1, 'broken', 'broken', E'services:\n  web:\n    image: nginx\n', 'seal:{}', 'failed', 'port already in use', now() - interval '1 days');
INSERT INTO stack_services (id, stack_id, name, image, container_id, status, domain, domain_port) VALUES
  (1, 1, 'grafana', 'grafana/grafana', 'c-grafana', 'running', 'grafana.example.com', 3000),
  (2, 2, 'web', 'nginx', NULL, 'failed', NULL, NULL);

INSERT INTO volumes (id, environment_id, server_id, name, label, kind, content, content_size, standalone, size_mb, created_at) VALUES
  (1, 1, 1, 'podkit-vol-1', 'uploads', 'data', '', 0, TRUE, NULL, now() - interval '25 days'),
  (2, 1, NULL, 'podkit-vol-2', 'nginx.conf', 'file', 'seal:server {}', 9, FALSE, NULL, now() - interval '25 days'),
  (3, 1, NULL, 'podkit-vol-3', 'scratch', 'tmpfs', '', 0, FALSE, 64, now() - interval '25 days'),
  (4, 1, 1, 'podkit-vol-4', 'bucket-data', 'data', '', 0, FALSE, NULL, now() - interval '7 days');
INSERT INTO volume_mounts (volume_id, application_id, mount_path, read_only) VALUES
  (1, 1, '/app/uploads', FALSE), (2, 1, '/etc/nginx/nginx.conf', TRUE), (3, 1, '/tmp/scratch', FALSE);
INSERT INTO volume_backup_policies (id, volume_id, volume_name, label, target_id, schedule, next_run_at, keep, consistency)
VALUES (1, 1, 'podkit-vol-1', 'uploads', 1, '0 4 * * *', now() + interval '1 days', 5, 'live');
INSERT INTO volume_backups (id, policy_id, target_id, status, consistency, object_key, size_bytes, raw_bytes, entries, triggered_by, created_at, finished_at)
VALUES (1, 1, 1, 'succeeded', 'live', 'podkit/uploads-1', 2048, 4096, 3, 1, now() - interval '1 days', now() - interval '1 days');

INSERT INTO buckets (id, environment_id, server_id, volume_id, name, size_limit_mb, access_key_id, secret_key, rpc_secret, web_alias, status, status_message, used_bytes, public, container_id, created_at) VALUES
  (1, 1, 1, 4, 'assets', 1024, 'GK0123', 'seal:bucket-secret', 'seal:rpc', 'assets', 'running', NULL, 524288, 'off', 'c-assets', now() - interval '7 days');

INSERT INTO external_resources (id, environment_id, name, preset, detail, created_at)
VALUES (1, 1, 'payments', 'custom', 'Payment provider', now() - interval '6 days');
INSERT INTO external_vars (resource_id, key, source, value) VALUES (1, 'PAY_URL', 'literal', 'seal:https://pay.example.com'), (1, 'PAY_TOKEN', 'secret', 'seal:t');

INSERT INTO cron_tasks (id, project_id, environment_id, server_id, application_id, name, kind, image, command, schedule, timezone, timeout_s, concurrency, max_retries, retry_backoff_s, enabled, next_run_at, last_outcome) VALUES
  (1, 1, 1, 1, 1, 'nightly-report', 'exec', NULL, 'bin/report', '0 2 * * *', 'UTC', 300, 'skip', 2, 30, TRUE, now() + interval '1 days', 'succeeded'),
  (2, 1, 1, 1, NULL, 'cleanup', 'container', 'alpine:3', 'true', '*/5 * * * *', 'UTC', 60, 'queue', 0, 30, FALSE, NULL, 'failed');
INSERT INTO cron_runs (id, task_id, status, trigger, attempt, created_at, started_at, finished_at, exit_code, error) VALUES
  (1, 1, 'succeeded', 'schedule', 1, now() - interval '1 days', now() - interval '1 days', now() - interval '1 days' + interval '12 seconds', 0, NULL),
  (2, 2, 'failed', 'manual', 1, now() - interval '2 days', now() - interval '2 days', now() - interval '2 days' + interval '3 seconds', 1, 'exit status 1');

INSERT INTO sandboxes (id, team_id, server_id, created_by, via_token, name, image, runtime, network, memory_mb, cpu_millis, pids_limit, idle_s, lifetime_s, workspace, status, created_at, expires_at, last_activity_at, ended_at) VALUES
  (1, 1, 1, 1, FALSE, 'scratchpad', 'python:3.13', 'crun', 'none', 512, 1000, 256, 600, 3600, '{"kind":"none"}', 'running', now() - interval '1 hours', now() + interval '1 hours', now() - interval '1 hours', NULL),
  (2, 1, 1, 1, FALSE, 'old-run', 'node:24', 'crun', 'open', 512, 1000, 256, 600, 3600, '{"kind":"none"}', 'expired', now() - interval '3 days', now() - interval '3 days', now() - interval '3 days', now() - interval '3 days');

INSERT INTO networks (id, team_id, server_id, name, slug, kind, environment_id, podman_name, internal, imported) VALUES
  (1, 1, 1, 'backplane', 'backplane', 'user', NULL, 'podkit-net-backplane', TRUE, FALSE);
INSERT INTO resource_networks (network_id, resource_kind, resource_id, aliases) VALUES (1, 'application', 1, '{web}');

INSERT INTO notification_channels (id, team_id, name, kind, config, hint, secret, enabled, last_test_at, last_test_ok, last_test_error)
VALUES (1, 1, 'ops', 'webhook', '{}', 'hooks.example.com', 'seal:{"url":"https://hooks.example.com/x"}', TRUE, now() - interval '1 days', FALSE, 'HTTP 500');
INSERT INTO notification_rules (id, team_id, name, kinds, min_severity, enabled) VALUES (1, 1, 'failures', '{deploy_failed}', 1, TRUE);
INSERT INTO notification_rule_channels (rule_id, channel_id) VALUES (1, 1);
INSERT INTO notification_events (id, team_id, kind, severity, event_key, title, body, link, created_at, last_at)
VALUES (1, 1, 'deploy_failed', 2, 'deploy:2', 'Deploy of storefront failed', 'exit status 1', NULL, now() - interval '2 days', now() - interval '2 days');
INSERT INTO metric_alerts (id, team_id, name, scope, server_id, metric, threshold, duration_minutes, severity, enabled, state)
VALUES (1, 1, 'hot server', 'server', 1, 'cpu', 90, 5, 2, TRUE, 'ok');

INSERT INTO uptime_checks (id, team_id, application_id, name, kind, url, host, port, method, expected_status, timeout_secs, interval_secs, tls_warn_days, enabled, status_visible, state, state_since, last_checked_at, last_latency_ms, last_error, next_check_at) VALUES
  (1, 1, 1, 'storefront', 'http', 'https://shop.example.com', NULL, NULL, 'GET', 200, 10, 60, 14, TRUE, TRUE, 'up', now() - interval '3 days', now() - interval '2 hours', 42, NULL, now() + interval '1 days'),
  (2, 1, NULL, 'smtp', 'tcp', NULL, 'mail.example.com', 25, 'GET', 200, 10, 60, 14, FALSE, FALSE, 'down', now() - interval '1 days', now() - interval '2 hours', NULL, 'connection refused', now() + interval '1 days');
INSERT INTO uptime_incidents (id, check_id, started_at, ended_at, error) VALUES (1, 2, now() - interval '1 days', NULL, 'connection refused');
INSERT INTO uptime_status_pages (team_id, enabled, title) VALUES (1, TRUE, 'Shop status');

INSERT INTO api_tokens (id, team_id, user_id, name, prefix, hash, scopes, created_at) VALUES
  (1, 1, 1, 'ci', 'pk_abcd', '\x01', '{read,deploy}', now() - interval '11 days');
INSERT INTO presets (id, team_id, slug, name, description, origin, file, created_by) VALUES
  (1, 1, 'web-and-db', 'Web and database', 'Starter', 'saved', E'version = 1\n\n[projects.shop]\nname = "Shop"\n\n[projects.shop.environments.production]\nname = "Production"\n\n[projects.shop.environments.production.apps.web]\nserver = "${choose}"\nslug = "web"\nimage = "nginx:1"\nport = 80\n', 1);
INSERT INTO environment_clones (id, team_id, project_id, source_environment_id, source_name, environment_id, name, slug, options, status, report, created_by, finished_at)
VALUES (1, 1, 1, 1, 'production', 3, 'Staging', 'staging', '{}', 'succeeded', '[]', 1, now());
INSERT INTO audit_events (id, team_id, actor_kind, actor_user_id, action, target_kind, target_id, project_id, summary, ip, created_at)
VALUES (1, 1, 'user', 1, 'application.create', 'application', '1', 1, 'created storefront', '10.0.0.1', now() - interval '30 days');
INSERT INTO sidebar_resources (team_id, user_id, application_id, favourite_position, opened_at) VALUES (1, 1, 1, 0, now());
-- Links whose tokens the tests know: 64 `a`s invite, 64 `b`s reset a password.
INSERT INTO team_invites (id, team_id, email, role_id, token_hash, invited_by, expires_at)
VALUES (100, 1, 'new@example.com', 2, '\xffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb', 1, now() + interval '6 days');
INSERT INTO password_resets (token_hash, user_id, expires_at)
VALUES ('\xa0fab1377f49a759b57f63318262ebe89fabfc990e8e93ceac2984561482b9d4', 1, now() + interval '1 hours');
INSERT INTO auth_providers (id, team_id, kind, slug, name, issuer, client_id, client_secret)
VALUES (1, 1, 'oidc', 'okta', 'Okta', 'https://id.example.com', 'podkit', 'seal:client-secret');
INSERT INTO image_scans (id, team_id, server_id, image_digest, image_ref, status, critical, high, medium, low, unknown, act_now, finished_at)
VALUES (1, 1, 1, 'sha256:0123', 'ghcr.io/shop/storefront:1', 'succeeded', 1, 2, 3, 4, 0, 1, now() - interval '1 days');
INSERT INTO scan_links (resource_kind, resource_id, scan_id, deployment_id) VALUES ('application', 1, 1, 1);
INSERT INTO scan_findings (scan_id, vuln_id, package, version, fixed_version, severity, cvss, epss, kev, act_now)
VALUES (1, 'CVE-2024-0001', 'openssl', '3.0.0', '3.0.1', 'critical', 9.8, 0.5, TRUE, TRUE);
