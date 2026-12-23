# External resources

An external resource is a service that runs outside podkit, such as a managed database, a Redis or
an S3 bucket. It belongs to an environment and holds named variables that applications and stacks
of that environment read. podkit runs nothing for it and never probes it.

## Make one

Pick **External resource** in the create menu of an environment. Give it a name, a preset
(`postgres`, `mysql`, `redis`, `mongodb`, `s3` or `custom`), an optional host and its variables.
The preset only picks the icon and fills in variable names. A name cannot contain `{` or `}` and
cannot be changed later. A resource holds at most 50 variables.

Each variable has a source:

- **literal**: the value itself. It is encrypted and write-only: no page, API answer or audit entry
  shows it again. Replace it instead.
- **secret**: a `${{secret.<provider>.<ref>}}` [reference](secrets.md#secrets-from-vault-openbao-and-infisical).
  Only the reference is stored, and it is shown. The provider must be assigned to the environment.

## Use it

A variable of an application or a stack refers to one with `${{ext.<name>.<KEY>}}`. The name may
hold dots and spaces: the key is what follows the last dot. Only resources of the same environment
resolve, and an unknown name or key fails the deploy and names the reference. A literal is used as
it is, even when it contains `${{`.

On the project canvas, drag an application or a stack onto the resource (or the other way round).
Pick the variables, rename them or set a prefix, and confirm: podkit writes the references and
redeploys. A name the application already has is refused, never overwritten. The link is labelled
with the first variable and `+N` for the others. **Unlink** removes exactly the variables that
refer to the resource, and keeps the resource. A stack's compose file sees the new variables only
where it interpolates them.

A changed literal reaches applications at their next deploy.

## Delete, clone, previews

- A resource that an application or stack still refers to cannot be deleted, and neither can a
  variable that is referred to. A project, environment or team that holds external resources is not
  deleted until they are.
- Cloning an environment copies its external resources under the same names, values included. With
  blank variables, every value of the copy is empty.
- A pull request preview gets only the variables that its copied application variables refer to,
  and only application variables marked for previews are copied, under the same rules as
  [secrets](previews.md). A fork gets none unless the application allows variables for forks.
- Infrastructure as code and the Dokploy import do not include external resources.

## Permissions

`external_resource` has create, read, update and delete: see [roles](roles.md). Writing an
`${{ext.…}}` reference needs `read external_resource`, and an API token also needs
`read:sensitive`, because the application can read the value. A secret variable also needs what
writing a secret reference needs.
