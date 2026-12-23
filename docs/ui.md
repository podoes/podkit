# Working on the web UI

The server also serves the web UI at <http://localhost:8080/>. It is plain
HTML rendered by the server, made interactive with
[Datastar](https://data-star.dev), so there is no separate front-end build.
Templates use Tailwind utility classes in `class="..."`; `crates/ui/build.rs`
runs [encre-css](https://crates.io/crates/encre-css) at compile time to emit
only the CSS those classes need. The design system (tokens, components, the
rules for using them) is specified in [`design/README.md`](design/README.md).
Shared components live in `crates/ui/src/components/`, one file each; their
colors (`bg-primary`, `text-muted-foreground`, ...) are the `--name` variables
in `crates/ui/src/theme.css`, which has light and dark values, follows the
system setting unless the user picked a theme (a cookie the server renders as a
class on `<html>`; "Reduce motion" on the Appearance and Profile pages is a cookie too, rendered as
`data-motion="reduce"` on `<html>` and honoured by the CSS and `nav.js`), and makes a variable added
there usable as a color.
`crates/ui/src/components.css` holds what utilities can't express (dialogs,
popovers, anchor positioning, view transitions, container queries). Fonts,
icons and the one small `podkit.js` are vendored in `crates/ui/static/`, so the UI
loads nothing from another origin. In a debug build (or with
`PODKIT_UI_GALLERY=1`) a signed-in user can open `/_ui` to see every component.

Write each class out in full inside a string literal under `crates/ui/src`.
The build fails when a class in a `class` attribute, or in a `&str` constant in
`components/`, is neither a utility nor a `.ui-*` rule in `components.css`.
It never sees maud's `.class` shorthand or class names built at
runtime with `format!`; those get no CSS and nothing reports it. It also can't
tell when a class generates the wrong CSS: encre-css 0.21.1's `divide-y` puts
its border on the wrong side, so use row borders instead, and it has no
`size-*` (write `h-4 w-4`).

## Staging changes on the project canvas

Each wire and unlink on the canvas opens a confirmation. **Add to batch** keeps the
change for later, **Apply now** makes it at once. A bar under the map lists the
staged changes and says what redeploys. Pending links are dashed and labelled
with a `+`, links about to be removed are struck through. Remove one line with its
button or the Delete key.

**Apply** checks the whole list again against the project as it is now, and your
permissions for all of it. If one change is no longer valid, nothing runs. Then
the changes run in order and each affected resource redeploys once, at the end. If
a change fails, the earlier ones stay (and redeploy), the later ones do not run,
and they stay in the bar to retry. There is no rollback.

The list lives in your browser tab: it survives a reload, and nobody else sees it.
A batch holds up to 50 changes.

## Volumes on the project canvas

Volumes of a project are nodes on its canvas, with no run status. Drag an application
onto a volume, or the volume onto the application, and give the path: it starts from
the path the volume was last mounted at, or `/data`. Tick **Read only** for an
application that only reads. A running application is redeployed. With a data volume
its container is recreated, so there is a short downtime.

**Unlink** on the link removes the mount and redeploys. The volume and its data stay.
**New volume** makes a data volume on a server, a file volume from text, a folder of a
volume source or a tmpfs. A tmpfs and a file volume mount on any server. A folder of a
source shows the source's name on its node and on its links. See [volumes](volumes.md).

## External resources on the project canvas

[External resources](external-resources.md) are nodes beside the databases, with no status. Drag
an application or a stack onto one to pick the variables it gets. See
[external resources](external-resources.md#use-it).

## Domains on the project canvas

A custom domain is a node left of the application it leads to, with the state of its
certificate. Hostnames a preview made are not drawn. Drag a domain onto another
application of the same environment to point it there. The hostname and certificate
stay. The old application keeps answering until the new one's deployment runs, then it
is redeployed without the domain. If that deployment fails, nothing changes for visitors.

A re-point is refused when the applications are on different servers, when one is served
from another server's edge, or when the node has several paths: change those on the
domain's page. A link to a domain cannot be removed, only the domain itself.
**Add domain** asks for the application, the hostname and how to prove the certificate.

## Arranging the project canvas

Drag a node to put it where you want it inside its environment. With a node focused,
**Alt** and an arrow key moves it one step, and **Shift** as well moves it ten.
**Escape** gives up a drag. The places are saved for the whole team, and if two people
move the same node, the last move wins. A new resource takes the first free place, so
it never lands on one you moved. A moved node can lie over a network it is not on:
the small name on each node says which network it is on. Environment clones keep the
places.

**Tidy** forgets the saved places of the environments in view, for everyone, and
returns to the automatic layout. It asks first. Moving and tidying need permission to
update the project.
