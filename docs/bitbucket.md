# Bitbucket Cloud

A team can connect one Bitbucket workspace as a git provider (Infrastructure, Git providers,
Bitbucket). Applications then pick a repository of the workspace, clone it with the token, deploy on
a push, and make previews of its pull requests.

## Connect

Give podkit the workspace (`acme` in `bitbucket.org/acme`) and a token for it. The token is sent as a
bearer token on the API and as the password of the user name `x-token-auth` when cloning. podkit
checks that the workspace answers before it keeps the token, and stores it encrypted.

Either of these works ([Atlassian's documentation](https://support.atlassian.com/bitbucket-cloud/docs/using-api-tokens)):

- an **API token** (Atlassian account settings, Security), made with scopes; or
- a **workspace or repository access token**.

It needs to read repositories, read and write pull requests and webhooks, and write commit
statuses. Listing a commenter's permission (for `/preview`, below) also needs admin rights on the
repository. App passwords, which Atlassian is retiring, are not used.

The address is Bitbucket Cloud's. Another one is taken to serve the 2.0 API under `/2.0` (a proxy in
front of Bitbucket, or a test server); Bitbucket Data Center has another API and is not supported.

## What works

- **Listing.** The repositories of the workspace, searched on the server, and their branches with
  the default first.
- **Deploy on push.** Creating an application makes a webhook on its repository (it needs a
  `PUBLIC_URL`), signed with the application's secret in `X-Hub-Signature`. A push to the branch the
  application follows deploys it, with the branch and tag patterns, changed-file filters,
  skip markers, freezes and commit checks that every provider has. A delivery that moves several
  branches is read one branch at a time. The checks are the commit's build statuses, and podkit
  posts its own (`podkit/deploy`, `podkit/preview`) with a link back.
- **Previews.** Opening a pull request makes its preview, new commits redeploy it, and merging or
  declining it takes it down. podkit comments in the pull request and keeps the comment up to date.
  A pull request from a fork waits for a maintainer to comment `/preview`; podkit asks Bitbucket
  whether the commenter has write or admin permission on the repository.

## Known limits

- Pushes to tags deploy only where tags are enabled, as elsewhere.
- Bitbucket sends 12 characters of a pull request's head commit; podkit asks for the whole id.
- The webhook is made with the token's own rights: it needs admin rights on the repository.
- None of this has been run against Bitbucket Cloud itself, only against a stub of its 2.0 API
  whose shapes are the documented ones.
