# Secrets at rest

podkit seals the secrets it stores (SSH and deploy keys, environment values, registry and backup-storage credentials, notification and OIDC secrets) with [age](https://age-encryption.org). The identities come from `AGE_SECRET_KEY`.

`AGE_SECRET_KEY` holds one or more identities, separated by spaces, commas or new lines. Lines that start with `#` are skipped, so the output of `age-keygen` can be pasted whole. Two kinds are accepted:

- `AGE-SECRET-KEY-PQ-1...` is a hybrid post-quantum identity. Use it for a new install.
- `AGE-SECRET-KEY-1...` is a classic X25519 identity. Installs made before post-quantum support have one.

The first identity encrypts. Every identity decrypts. One classic identity works exactly as it always did.

## Moving to a new identity

1. Make a post-quantum identity, a string that starts with `AGE-SECRET-KEY-PQ-1`. podkit's `crypto::age::generate_identity` makes one; so does any age tool with post-quantum support.
2. Put it first and keep the old one after it: `AGE_SECRET_KEY="AGE-SECRET-KEY-PQ-1... AGE-SECRET-KEY-1..."`, then restart. Nothing is lost: what was sealed under the old identity still opens, and new values use the new one.
3. Move the values already stored:

   ```sh
   server rotate-secrets --dry-run   # what would change, nothing written
   server rotate-secrets
   ```

   It reads the same configuration as the server (`DATABASE_URL`, `AGE_SECRET_KEY`). It finds the sealed values itself: every `bytea` column is searched for values that start with the age file header, so a column added later is covered, and other binary data (images, SBOMs, transcripts) is not read. A value is rewritten only when some identity opens it, and only if it still holds the value that was read, so running it beside a live server is safe. Running it again changes nothing.

4. When it reports `unopenable 0` and `changed meanwhile 0`, the old identity can be removed from `AGE_SECRET_KEY`.

The exit status is 0 when every sealed value opens under the first identity. It is 1 when some value opens under none of your identities, or changed while the job ran; keep every identity you have until that is explained. It is 2 for a usage or database error.

The age file header does not say which key a value was sealed to, so the job tries the first identity on each value. That is why a move between two keys of the same kind is found too.

Backups themselves are not age files. Only the storage credentials of a backup target are sealed, and they are in the database like every other secret.
