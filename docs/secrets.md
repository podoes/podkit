# Secrets at rest

podkit seals the secrets it stores (SSH and deploy keys, environment values, registry and backup-storage credentials, notification and OIDC secrets) with [age](https://age-encryption.org). The identities come from `AGE_SECRET_KEY`.

`AGE_SECRET_KEY` holds one or more identities, separated by spaces, commas or new lines. Lines that start with `#` are skipped, so the output of `age-keygen` can be pasted whole. Two kinds are accepted:

- `AGE-SECRET-KEY-PQ-1...` is a hybrid post-quantum identity. Use it for a new install.
- `AGE-SECRET-KEY-1...` is a classic X25519 identity. Installs made before post-quantum support have one.

The first identity encrypts. Every identity decrypts. One classic identity works exactly as it always did.

## A secret goes only where it was saved for

Some secrets are write-only: once saved, no page and no API answer shows them again, and a save that leaves the field blank keeps the stored one. That blank must not carry the secret somewhere new. When a save changes the address a stored secret is sent to, the secret is kept only if the same request gives it again; otherwise it is dropped (or, where it cannot be dropped, the save is refused). The address is compared as written, ignoring spaces and a trailing `/`.

| Secret | Sent to | Changing it without the secret |
| --- | --- | --- |
| Log export authorization header | the export URL (Settings, Logs) | the header is removed |
| DNS provider webhook password | the webhook URL | the password is removed |
| ntfy access token | the ntfy server | the token is removed |
| Telegram bot token | the Bot API address | refused: the bot token is required |
| Email server password | the SMTP host and port | the password is removed |
| Tailscale auth key | the login server | the key is removed |
| Single sign-on client secret | the issuer | refused: the client secret is required |
| Application git token | the server of the repository (scheme, host and port; the path may change) | the token is removed |
| Application registry login (typed on the application) | the registry of the image | the login is removed |

A saved registry (Settings, Registries) is not in the table because its address cannot be edited: an application can only use it for images of its own host. Backup targets, git providers and Cloudflare accounts cannot be edited at all, only replaced. The UI says so when a save drops a secret (a toast or a line under the form).

Typing the secret again with the new address stores it for that address. A change that leaves the address alone (a new topic, a new retention) keeps the secret as before. The rule lives in one function, `net::destination::moved`, and each row above asks it.

## Who can write a database reference

`${{db.<name>.url}}` and `${{db.<name>.password}}` give the database's password to the
application or stack that holds them, where anyone who can read its environment sees it. Saving
such a value therefore takes what revealing the password takes: permission to view and change
databases, and for an API token the `read:sensitive` scope. `.host`, `.port`, `.user` and
`.name` need only the permission to set variables. The
password is not stored in the variable, and no page, API response or audit entry shows what a
reference resolved to. See [variable references](environments.md#variable-references).

## Moving to a new identity

1. Make a post-quantum identity, a string that starts with `AGE-SECRET-KEY-PQ-1`: `podkit generate-key` prints one and needs no configuration. Any age tool with post-quantum support makes one too.
2. Put it first and keep the old one after it: `AGE_SECRET_KEY="AGE-SECRET-KEY-PQ-1... AGE-SECRET-KEY-1..."`, then restart. Nothing is lost: what was sealed under the old identity still opens, and new values use the new one.
3. Move the values already stored:

   ```sh
   podman exec <podkit container> podkit rotate-secrets --dry-run   # what would change, nothing written
   podman exec <podkit container> podkit rotate-secrets
   ```

   The binary in the image is `podkit` (`docker exec` works the same). Run it in the restarted container, so it sees the new `AGE_SECRET_KEY`: it reads the configuration the container already has (`DATABASE_URL`, `AGE_SECRET_KEY`). It finds the sealed values itself: every `bytea` column is searched for values that start with the age file header, so a column added later is covered, and other binary data (images, SBOMs, transcripts) is not read. A value is rewritten only when some identity opens it, and only if it still holds the value that was read, so running it beside a live server is safe. Running it again changes nothing.

4. When it reports `unopenable 0` and `changed meanwhile 0`, the old identity can be removed from `AGE_SECRET_KEY`, unless a backup of podkit itself (below) was made before the move and you may still restore it: that file is sealed to the old identity.

The exit status is 0 when every sealed value opens under the first identity. It is 1 when some value opens under none of your identities, or changed while the job ran; keep every identity you have until that is explained. It is 2 for a usage or database error.

The age file header does not say which key a value was sealed to, so the job tries the first identity on each value. That is why a move between two keys of the same kind is found too.

Backups of your own databases (a database's Backups tab) are plain dumps: only the storage credentials of a backup target are sealed, and they are in the database like every other secret. The backup of podkit's own database is different, and so is what you must keep.

## Backing up podkit itself, and the key

podkit's own database holds every project, secret and token, so its backup (Settings, Registration, "Backup of podkit itself") is an age file: the server's agent encrypts the dump to the public recipient of the first identity, so the agent never holds a key that opens it. The dump also contains the secrets above, still sealed. Opening it takes `AGE_SECRET_KEY`, and so does reading the secrets after a restore.

Keep the key like this:

- Store every identity of `AGE_SECRET_KEY` somewhere other than the backup bucket and other than the host that runs podkit: a password manager, a vault, a printed copy in a safe. A dump and its key kept together are as readable as no encryption; a dump without its key restores nothing.
- After moving to a new identity, keep the old one until the dumps made before the move are gone. Those files are sealed to the old identity, and so are the secrets in them until `rotate-secrets` has moved the stored values. Take a backup after the move, check that it appears in the history, then delete the older ones.
- Restore once on a throwaway Postgres before you need it. A key that was never tried is a guess.

To restore, you need three things on the host that runs the new install's Postgres container: the dump, `AGE_SECRET_KEY`, and the `podkit` binary. The command starts `psql` with `podman exec`, so it runs on that host and not inside the podkit container, which has no `podman`. The binary is in the image:

```sh
podman create --name podkit-bin ghcr.io/podoes/podkit:0.1.12   # or the release you run
podman cp podkit-bin:/bin/podkit ./podkit
podman rm podkit-bin
```

Download the object from the bucket with any S3 client (the settings page lists the key of each backup), then give the command the key without typing it into the shell, so it stays out of the history. Paste every identity on one line, then Enter:

```sh
read -rs AGE_SECRET_KEY && export AGE_SECRET_KEY
./podkit restore-control-plane --file <dump.sql.gz.age> --container <postgres container> --user <role> --database <name>
```

`--runtime docker` uses `docker exec` instead. The command needs no database and no configuration of its own, which is the point: podkit cannot start against an empty database.

Nothing is changed until these checks pass:

1. The file opens under one of the identities. A wrong or missing key stops here.
2. The whole dump reads to its end: age's last chunk and gzip's checksum. A truncated download stops here.
3. Up to 32 of the sealed secrets inside it are tried with the same key. When none opens, the file was readable but the restored podkit could read none of its secrets (the usual cause is a rotation after which the old identity was dropped), so it stops and says to add the older identity.

Then `psql` applies the dump in one transaction, so a failing statement leaves the database as it was. When only some of the sampled secrets open, the restore goes ahead and prints how many do not, because recovering most of an instance beats refusing: those secrets stay unreadable until the identity that sealed them is added. The exit status is 0 when it restored, 1 when it refused or failed, and 2 for a usage error or a missing key.
