# Who can sign up

`REGISTRATION` (or `registration` in `config.toml`) decides who may create an
account, through `/register` and `POST /api/v1/auth/register` alike:

- `first-user` (the default): only while no account exists. On a homelab the
  first person to register is the admin, and from then on sign-up answers
  `403 registration is closed`. Bring in teammates with an invite (below).
- `open`: anyone may sign up. Set this for a hosted instance.
- `closed`: nobody may, except with an invite.

With `open`, registration is throttled per client address like sign-in (30 in 15
minutes, then `429` with a growing wait), and hashing the new passwords has a
permit and a short queue of its own, so a flood of sign-ups cannot hold up
sign-in. Behind a reverse proxy set `TRUSTED_PROXIES`
([trusted-proxies](trusted-proxies.md)), or every sign-up counts for the proxy's address.

## Who creates teams

`TEAM_CREATION` (or `team_creation` in `config.toml`) decides who may create a team, through the dashboard,
`POST /api/v1/teams` and any other path that makes one. Any other value stops podkit at start.

- `admin` (the default): only the instance administrator ([administration](administration.md)). Everyone else joins a team by
  invite or is added to one. Anyone else gets `403 Only the instance administrator can create teams. Ask them to
  invite you to a team.`, the dashboard hides "New team" from them, and an account with no team sees "You are not
  in a team yet. Ask the administrator for an invite." The first account can always make its first team.
- `anyone`: every signed-in user may. Set this for a hosted instance ([cloud-extension](cloud-extension.md)).

Only the administrator's teams get the `local` server, this host's Podman. A team made by anyone else has no
server: it adds a remote server or the administrator [lends it one](placement.md#lending-a-server).

A team made by anyone else also starts with the instance's [default limits](quotas.md#defaults-for-new-teams): 10
applications, 3 databases, no models or GPUs, 2 cores, 4 GB of memory and 20 GB of disk on a fresh install, until
the administrator changes them. The administrator's own teams have no limits. A hosted instance
(`REGISTRATION=open`, `TEAM_CREATION=anyone`) should set these defaults first.

`REGISTRATION=open` with `TEAM_CREATION=admin` is a sound pairing for an instance that people join by sign-up and
then are invited into teams: a new account is made, signs in, and has no team and no host until someone invites
it. An invite joins the inviting team as before. Existing instances: the upgrade removes the `local` server of a
team the administrator is not a member of when nothing refers to it (no application, database, model, stack,
network, cron task, pool, grant, firewall or other row). A `local` server that is in use stays; list those with

```sql
SELECT s.id, s.team_id FROM servers s WHERE s.is_local AND NOT EXISTS (
  SELECT 1 FROM team_members m WHERE m.team_id = s.team_id
    AND m.user_id = (SELECT id FROM users ORDER BY created_at, id LIMIT 1));
```

**The first account needs the setup token.** The first account becomes the
instance administrator, so while no account exists podkit makes a random
one-time setup token at start and prints it to its log, with the address to
open:

```text
WARN server: no account exists yet. Create the administrator account at http://localhost:8080/register with this one-time setup token: caa1ea83…  (a new one is made at every start until then)
```

The sign-up page then shows a "Setup token" field, and `POST
/api/v1/auth/register` needs `"setup_token"`. The token appears only in the
log: never in a page, a response or the database (podkit holds its SHA-256 in
memory). It is compared in constant time, wrong ones are throttled like wrong
passwords, it stops working once the first account exists, and a new one is
made at every restart until then. This applies on `open` too; `closed` has no
first sign-up. An account can't be made through an identity provider while
none exists.

For an automated install that creates the first account itself, set
`SETUP_TOKEN` (or `setup_token` in `config.toml`, at least 32 characters):
podkit uses it instead of a random one and does not print it. It is ignored
once an account exists, so it can stay set, but treat it like a password.

Wrong setup tokens are counted per client address (an IPv6 address by its
/64). Behind a reverse proxy, set [`TRUSTED_PROXIES`](trusted-proxies.md) first: otherwise every
client looks like the proxy, they all share one count, and a stranger's wrong
guesses make you wait too. podkit warns about this at start while no account
exists.

**Invites.** A member with `create membership` invites an email address with a
role from the team's Members page (or `POST /api/v1/teams/{team}/invites`, see
[api.md](api.md#invites)). The link lets that address sign up even
when registration is `closed` or `first-user` (only that address: the invite is
the permission), or, for an address that already has an account, join after
signing in. A link works once, expires after 7 days, can be revoked or resent
(which makes a new link) and only its SHA-256 is stored. The email goes through
the team's SMTP relay (Settings → Notifications) and needs `PUBLIC_URL`, since
the link is never built from a request's `Host`; without either, the invite is
still made and its link is shown once to copy and send yourself. Nobody can
invite with a role that can do more than their own, and a team sends at most 20
invites an hour. An invite is only as good as the person who sent it: once they
lose `create membership`, their role no longer covers the invite's, or their
account is deleted, the link stops working and the invite is dropped. Emails are
compared without case, and an invite never makes a second account for an
address that has one in another case. With `REGISTRATION=open` there is no
email verification, so someone who learns an invited address can register it
first; the invite then only lets that account join after signing in, which
needs the link, but use `first-user` or `closed` where that matters. The role can
be a built-in one (Owner, Admin, Developer, Member, Viewer) or one the team made
itself: see [roles.md](roles.md). You can
still add someone who has an account from the same page; there too, and when
changing a role, nobody can give a role that can do more than their own or
change the role of someone who can do more than they can.

**Passwords.** A signed-in person changes their password on Profile → Sign-in and security
(or `POST /api/v1/auth/password`, see [api.md](api.md#passwords)). It asks for the
current password, which is counted by the sign-in throttle like a wrong sign-in, and
for a code from the authenticator app (or a recovery code) when the account has
two-step verification. A change signs out every other session and keeps the one that
made it.

A forgotten password is reset by email. This needs a mail relay for the whole
instance and the instance's own address, so set `SMTP_HOST` (with `SMTP_PORT`,
`SMTP_SECURITY`, `SMTP_USERNAME`, `SMTP_PASSWORD` and the sender `SMTP_FROM`) and
`PUBLIC_URL`; see `config.default.toml`. It is not a team's relay on purpose: whoever
administers a team chooses where that team's mail goes, and must not be able to read a
member's reset link. The relay's address goes through the
[outbound policy](outbound.md) like any other. Without it the sign-in page has no
"Forgot password?" link, and a forgotten password cannot be recovered without
changing the database by hand.

- The request answers the same whether or not the address has an account (and the mail
  is sent after the answer), so it cannot be used to find out who has one. At most 10
  requests per client address in 15 minutes, and at most 3 mails per account per hour;
  past either, nothing more is sent. Without [`TRUSTED_PROXIES`](trusted-proxies.md)
  every client behind a reverse proxy has the proxy's address, so they share the
  10-request budget and one person can use it up for everyone (the same holds for
  sign-in guesses); set it.
- The link carries 32 random bytes and only their SHA-256 is stored. It works once,
  expires after 30 minutes and is built from `PUBLIC_URL`, never from the request's
  `Host`. Using it, or changing the password, ends every other link of the account.
- A reset sets the password and signs nobody in. It **ends every session** of the account
  and drops sign-in steps that were half done, and a sign-in that had checked the old
  password a moment before cannot open a session after it. It **leaves two-step
  verification alone** (authenticator app, passkeys, recovery codes), so the next sign-in
  still asks for a code: whoever reads only the inbox does not get in. A person who lost
  the factor too signs in with a recovery code; podkit has no administrator action that
  removes a factor yet ([#546](https://github.com/podoes/podkit/issues/546)).
- It **does not remove API tokens, passkeys or linked identity-provider sign-ins**. They
  are not made from the password, scripts rely on them, and a signed-in session can add
  any of them without the password. If somebody else may have had access, after a reset
  check Profile → Sign-in and security (passkeys, linked sign-ins, sessions) and the API tokens of
  each team you are in. The reset page and the mail say so.
- It lifts the sign-in lockout of an account, except an account with two-step
  verification, whose lockout also counts the guesses at its second factor and stays.

- An account made by an identity provider has no password a person knows. It cannot
  change or reset one here (the page says so, and a reset request for it sends no mail):
  a password would be a way in that the provider's administrator cannot switch off. A
  suspended account gets no reset mail either.

Sign-in works over plain HTTP, for example in a homelab, but the password and
session then cross the network unencrypted. Behind an HTTPS reverse proxy
that sets `X-Forwarded-Proto: https` (Traefik and podgate do), the session cookie is named
`__Host-session` and marked `Secure`, and a change from a page must carry an `https://` `Origin`.
A proxy that does not send the header makes podkit see plain HTTP while the browser's `Origin` is
`https://`: signing in on the dashboard is then refused with `403`, and so is every later change
(the JSON API's login still answers, but its cookie-authenticated `POST`s and logout do not). Make
the proxy send `X-Forwarded-Proto`. Reached over plain HTTP (an SSH tunnel to `http://127.0.0.1:8080`), the cookie is
a host-only `session` without `Secure`.
