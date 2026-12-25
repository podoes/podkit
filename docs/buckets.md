# Storage buckets

A storage bucket is S3-compatible storage that podkit runs for you: one
[Garage](design/buckets.md) container per bucket, with its objects on a [volume](volumes.md). It
belongs to an environment and is reachable only on that environment's network.

## Make one

Pick **Storage bucket** in the create menu of an environment. Give it:

- a name: 3 to 63 lowercase letters, digits and hyphens. It is also the S3 bucket name, and it
  cannot be changed later.
- a size limit. The engine refuses an upload that would pass it. The whole limit counts against
  the team's disk quota, used or not, and the stored objects count instead when they are more.
  The container also counts 256 MB of memory and half a core.
- where the data lives: a new volume on a server or in a [volume source](volumes.md), or an
  existing data volume that nothing mounts, which also needs `read volume`. A volume left by a
  deleted bucket brings its objects. While a bucket uses a volume, no application or sandbox can
  mount it.

The server's agent must be new enough for buckets.

## Use it

An application or a stack of the environment reads these variables:

| Reference | Value |
|---|---|
| `${{bucket.<name>.S3_ENDPOINT}}` | the private address |
| `${{bucket.<name>.S3_BUCKET}}` | the name |
| `${{bucket.<name>.S3_REGION}}` | `garage` |
| `${{bucket.<name>.S3_ACCESS_KEY_ID}}` | the access key |
| `${{bucket.<name>.S3_SECRET_ACCESS_KEY}}` | the secret key |
| `${{bucket.<name>.S3_FORCE_PATH_STYLE}}` | `true` |

On the project canvas, drag an application or a stack onto the bucket, pick the variables, rename
them or set a prefix, and confirm. Writing a reference to a key needs `read bucket` and
`update bucket`, and an API token also needs `read:sensitive`.

The bucket's page shows the keys after **Reveal keys**. **Rotate keys** makes a new pair. The
old pair stops working as soon as the running bucket is told, within seconds; applications keep
the old values until you redeploy them, and the bucket's page names those that need it. If the
bucket cannot be told, its page says that the old keys may still work.

The space used is what the engine last said: it is asked when someone opens the bucket's page or
changes objects there, at most once a minute.

## Objects

The bucket's page lists objects, 100 at a time, and uploads, downloads and deletes objects of up
to 25 MB. Downloads are always saved as files. Use an S3 client for anything larger. Object data
is treated like the keys: an API token needs `read:sensitive`.

## Public access

Off by default. It needs a domain that points at the bucket's server, a server with an ACME email,
and `create domain`. Traffic is HTTPS only.

- **Anonymous read on a prefix**: anyone can `GET` an object under the prefix, such as
  `https://files.example.com/public/logo.png`. Objects cannot be listed, and nothing outside the
  prefix is served.
- **The whole S3 API**: clients outside podkit use the endpoint with the keys.

A change of public access redeploys the bucket, and its page says **Still public** until the
deploy has applied it. If that deploy fails, podkit removes the bucket's container so that the old
access is closed; restart the bucket to bring it back.

Every public answer carries `Content-Security-Policy: sandbox` and
`X-Content-Type-Options: nosniff`, so an uploaded page does not run scripts. The dashboard's own
host name is refused.

## Use it as a backup target

With the whole API public, **Use as backup target** makes a backup destination with
a key of its own, at the bucket's public domain. podkit must be able to reach that address: a
private address needs the setting in Settings → Registration, and loopback never works.

A backup kept on the same server as the data is not a backup. The page says so, and names what
backs up to the bucket from its own server. A bucket with a backup target cannot be deleted or
made private until the target is deleted.

## Delete

A bucket that an application, a stack or a backup target refers to cannot be deleted. Deleting one
removes its container and keys and keeps the data volume as a standalone volume. To delete the
data too, type the bucket's name; this also needs `delete volume`.

## What a bucket is left out of

- Cloning an environment does not copy buckets.
- A pull request preview gets no bucket, and drops the variables that read one.
- Moving, draining and failover leave a bucket on its server.
- Infrastructure as code does not include buckets.

Suspending a team stops its buckets. A [volume backup](volumes.md) of a bucket's volume
stops the bucket while it runs if its consistency is `stop`, and so does a restore into it.

## Permissions

`bucket` has create, read, update and delete: see [roles](roles.md).
