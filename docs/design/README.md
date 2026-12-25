# podkit design system

The spec for the web UI. Every page card follows it. Where this file and the code disagree, fix the one that is
wrong in the same change.

Code: tokens in `crates/ui/src/theme.css`, platform-feature rules in
`crates/ui/src/components.css`, one stylesheet per area of the app in `crates/ui/src/css/`
(added after it in file name order), components in `crates/ui/src/components/` (one file each).
Assets are vendored in `crates/ui/static/` and listed in `NOTICE`.

**Current look: Warm dark**, the podoes design system (`tokens.json`, version 3). Warm grey
grounds, one orange for actions and places, sand for charts, a rose for danger. Inter for
text, JetBrains Mono for code-like values and Sora for display type (brand, page, card and
section titles, the big numbers of stat cards). The design has one theme; the light scheme is
the same system on warm paper. The values in `theme.css` are the reference. One sidebar at a
time: the team's places, or an application's or the settings' own list; figures under a head are stat
cards (`.ui-stats`: one card cut by dividers); a project's resources are service cards (`.ui-res`); the environments
of a project are chips.

**Brand.** podkit is made by podoes and shares its design system: the tokens here are that
system's `tokens.json`. Both names are lowercase, also at the start of a sentence. The logo
is the peeker, two eyes lifting the lid of a container, next to the word podkit in Sora 600
(`shell::brand`); hovering it plays the peek once, and reduced motion skips it. The box and
lid are always the podoes orange (`--brand`, `#E4521B`). Orange is also the action colour,
with four jobs: the main button, where you are, what is switched on, and what is moving right
now. If something is none of those it is not orange, and there is one main button per view.
On a light page the eyes are white with a dark edge. The tab icon is the mark on a dark tile
(`/static/favicon.svg`, a 32 px PNG and an Apple touch icon). The README banners, the social
preview image and the mark as files are in `docs/brand/`.

## Principles

1. **Quiet and dense enough to work in.** podkit is an operator's tool for a homelab: warm
   grey surfaces, 1px borders, small type, generous whitespace between groups. Orange marks
   what can be pressed or where you are; the status colours mean state (running, failed).
   Nothing is colored for decoration.
2. **Dark first, light kept.** The default look is dark. A system that asks for light, or
   a user who picks it, gets the matching light values. Both are designed, not inverted.
3. **Only show what is wrong.** In a list of apps a running one can stay quiet and the failed
   one gets a mark and a word. Prefer a picture that answers something over a row of numbers.
4. **Server-rendered, native first.** `<dialog>`, `popover`, `command`/`commandfor`,
   anchor positioning, `@starting-style`, view transitions, container queries and `:has()`
   do the work. Script is for what the platform lacks (`podkit.js`, ~150 lines) and
   Datastar handles actions.
5. **Works offline and over plain HTTP.** No CDN: fonts, icons and logos are served from
   the binary. Nothing depends on a secure context.
6. **Progressive enhancement.** Every component degrades to a plainer, working one in a
   browser without the feature. Motion is an enhancement and respects
   `prefers-reduced-motion`.
7. **Say what happened and what to do.** Empty, loading and error states are designed
   (see below), not left blank.

## Tokens

All colors are semantic CSS variables in `theme.css`, the design's values in oklch, each
written once as `light-dark(light, dark)`. Use them as utilities (`bg-card`,
`text-muted-foreground`, `border-border`, `ring-ring/50`). Never write a literal color in a
template or in `components.css`.

### Color

The names are shadcn/ui's plus the design's; the design's own name is in brackets where it
differs.

| Token | Use | Light | Dark |
|---|---|---|---|
| `background` | page ground (`bg`) | `#F5F1EA` | `#141210` |
| `card` | cards and panels (`surface`) | `#FFFFFF` | `#1C1916` |
| `popover` | menus, dialogs, toasts (`surface-raised`) | `#FFFFFF` | `#26211D` |
| `sidebar` | the left navigation | `#FBF9F5` | `#1F1B18` |
| `field` | fill of inputs, dropdowns and the search box; pair with a `border-emphasis` / `input` edge | `#FFFFFF` | `#2A2521` |
| `secondary` | quiet surfaces; `muted` is the same value | `#EFE9E0` | `#26211D` |
| `accent` | hovered rows, current item (`surface-selected`) | `#EBE4D9` | `#322C27` |
| `muted-strong` | the picked part of a segmented control, neutral tags, track of a meter (`surface-strong`) | `#EEE8DF` | `#3A332C` |
| `log` | log and terminal panes (`bg-sunken`) | `#EFEAE1` | `#0F0D0B` |
| `overlay` | dialog backdrop | `#141210` 35% | `#000000` 65% |
| `grid` | chart grid lines, canvas dots | `#E6E0D5` | `#2A2521` |
| `ink-strong` | headings and the main name in a row | `#0A0908` | `#FFFFFF` |
| `foreground` | body text (`ink`) | `#141210` | `#EDE8E1` |
| `ink-soft` | secondary values, nav items, quiet buttons | `#3D3831` | `#CFC8BD` |
| `muted-foreground` | captions, notes, placeholders; `subtle-foreground` is the same value | `#635B50` | `#A39B90` |
| `ink-disabled` | disabled text, separators, scrollbar thumb; never text to be read | `#A29A8E` | `#6E665B` |
| `primary` | orange fills and lines: the main button, what is switched on, progress (`action`) | `#E4521A` | `#E4521A` |
| `primary-foreground` | text on an orange fill: dark in both themes (white is 3.8:1) | `#141210` | `#141210` |
| `primary-hover` | hover of an orange fill | `#F0703C` | `#F58B5E` |
| `primary-text` | orange words and icons (`action-text`) | `#AD3D10` | `#F58B5E` |
| `primary-soft` | a picked card or tinted tile (`action-soft`) | `#FCE9DF` | `#2C180F` |
| `primary-border` | quiet orange outline, decorative (`action-border`) | `#EEB399` | `#7A3416` |
| `ring` | focus ring | `#AD3D10` | `#F58B5E` |
| `success` | text for running and healthy | `#17663F` | `#8FD3AE` |
| `success-mark` | its dot or fill | `#1F8A55` | `#4DBB82` |
| `warning` | text and mark for building, deploying, degraded | `#7A5200` | `#F0B95A` |
| `destructive` | text for failed and errors (a rose, so it reads apart from the orange) | `#B3174A` | `#FF8FA6` |
| `destructive-mark` | its dot, outline or fill (`danger`) | `#B3174A` | `#F2426B` |
| `destructive-foreground` | text on a `destructive-mark` fill | `#FFFFFF` | `#141210` |
| `info` | the design has no in-progress blue: quiet grey | `#635B50` | `#A39B90` |
| `border` | dividers and card outlines, decorative | `#E4DDD1` | `#322D27` |
| `border-strong` | outline of menus and dialogs, dashed empty states, decorative | `#CDC4B6` | `#4A4239` |
| `border-emphasis` | edge of checkboxes, secondary buttons, dropdowns (3:1); `input` is the same value | `#857B6E` | `#857B6E` |
| `chart-1` | charts, the main series (`data-1`) | `#483C30` | `#E2D2BA` |
| `chart-2` | second (`data-2`) | `#665543` | `#BFA98A` |
| `chart-3` | third (`data-3`) | `#957F64` | `#957F64` |
| `chart-4` | fourth, label it outside the bar (`data-4`) | `#BFA98A` | `#665543` |
| `chart-5` | the rest, label it (`data-5`) | `#E2D2BA` | `#483C30` |
| `chart-6` | monogram tints only | `#7A7166` | `#A39B90` |
| `brand` | the logo box and lid; the same orange as `primary` | `#E4521A` | `#E4521A` |

The soft tints (`success-soft`, `warning-soft`, `destructive-soft`, `info-soft`) sit behind a
message or a count, with the matching text colour. `ansi-blue`, `ansi-magenta` and
`ansi-cyan` are only for the web terminal. `brand-*` draws the logo's eyes.

Text keeps at least 4.5:1 on every ground, control edges and the focus ring 3:1.
`border` and `border-strong` are decoration (under 3:1): never the only sign that something
can be typed in or pressed. A control edge is not used on `muted-strong` (3.0:1 in dark).
`chart-4` and `chart-5`, the dim end of the sand ramp, are close to the card, so a
line chart uses `chart-1` to `chart-3`, and `warning` / `destructive-mark` for 4xx and 5xx.

### Radius, spacing, type, shadow, scrollbars, motion

| Token | Value | Notes |
|---|---|---|
| Radius | rounder as things get bigger: `--r-xs` 7px (tags, keyboard hints, letter tiles, focus rings), `--r-sm` 10px (buttons, nav items, menu rows, chips), `--r-md` 11px (inputs, dropdowns, segmented controls), `--r-lg` 16px (cards, panels, dialogs, toasts), `--r-xl` 18px (the floating sidebar), `--r-pill` (switches, dots, scrollbars, tab counts) | in a template, `rounded-[length:var(--r-lg)]` and so on, never Tailwind's own `rounded-md`/`-lg`/`-xl`, which do not follow the tokens; the checkbox keeps 6px so it never reads as a radio |
| Spacing | Tailwind's 4px scale | inside a card `px-6`/`py-6`, between its blocks `gap-5`, form fields `gap-2` (label to control) and `gap-4` (field to field), sections of a page `gap-6` or `gap-10` |
| Font | Inter (`--font-sans`), JetBrains Mono (`--font-mono`), Sora (`--font-display`) | variable woff2 (latin subset), `font-display: swap`; mono for ids, hashes, branches, log lines, keys; display for the brand, page titles, card and section titles, stat numbers |
| Type scale | `--fs-xs` 12 · `--fs-sm` 13 (notes) · `--fs-md` 14 (UI and labels) · `--fs-lg` 15 · `--fs-xl` 18 (card, dialog and section titles) · `--fs-2xl` 20 · `--fs-3xl` 34 (page title) · `--fs-4xl` 48 · 26 (stat numbers) | weights 400, 500 (labels, buttons), 600 (titles); never above 600; nothing below 12 px but the letters in small app tiles; labels are written like sentences, not in capitals |
| Shadows | `--sh-1` the lit top edge of a card (a faint drop in light), `--sh-2` what floats a little (the sidebar), `--sh-3` what opens on top (menus, dialogs, toasts, tooltips) | cards have a border and `--sh-1`, never a drop shadow |
| Scrollbars | 12px bar with a round `ink-disabled` thumb, `border-emphasis` on hover, orange while dragged; 8px inside panes | drawn once in `theme.css`; setting `scrollbar-width` or `scrollbar-color` on an element turns these off in Chrome, so only hide a bar (`none`) that way |
| Motion | `--dur-1` 90ms, `--dur-2` 160ms, `--dur-3` 240ms, `--ease-out` | see Motion |
| Widths | page content `max-w-4xl` (forms, detail) to `max-w-7xl` (lists, gallery); dialogs 32rem, wide 48rem | |

Layout: a floating sidebar (`sidebar` tokens) 256px wide with 14px of page around it, hidden to
a 64px icon rail by its own button or `[`; below 760px it gives way to a floating header and tab
bar. Beside it search and the bell over the breadcrumbs, then the content on `background`. The
shell is described in "App shell" below.

## Theme

`light`, `dark` or `system` (default). The choice is the `theme` cookie, written by
`POST /theme` (the toggle in the header is a plain form) and read by the server, which
renders `<html class="dark">` or `class="light"` (no class means system) and a matching
`<meta name="color-scheme">`. The class is in the first byte of the response, so nothing
flashes on load or on reload. Do not add script to apply the theme.

Both schemes are written in one `light-dark()` value per token, so there is no separate
light stylesheet; only the shadows are repeated for light.

## Components

Controls, cards, fields, dialogs, menus, tables, badges and empty states are chadcn's
(`chadcn_components`); its gallery shows each in every state. A page uses them directly and adds
Datastar attributes with `.attr()` and `.flag()`. `crates/ui/src/components/` holds only what
chadcn has no part for, or what carries a rule of podkit's own.

- **Do** one primary button per view; the rest secondary or ghost.
- **Do** give every icon-only control an accessible name.
- **Don't** write chadcn's classes by hand in a page (`tests/design.rs` fails on it).
- **Don't** put user data through `PreEscaped`; every component escapes its inputs.
- **Don't** convey state by color alone: a dot or badge always carries its word.

### Badge and status (`badge.rs`)

`badge(Tone, text)` labels a fact. `status_badge(Status)` shows the state of something that runs
as a shaped mark and its word, with no pill: **Running**, **Building**, **Deploying**, **Failed**,
**Stopped**, **Pending**, **Unreachable**. `state_mark(status, word)` and `unchecked_mark(word)`
use a page's own word.

| Status | Tone | Dot | Meaning |
|---|---|---|---|
| Running | success | green disc | healthy and serving |
| Building, Deploying | warning | amber open ring, turning | podkit is working on it |
| Unreachable | warning | amber triangle | podkit cannot talk to the host |
| Failed | destructive | rose diamond | it ended in error; say why next to it |
| Stopped | neutral | grey ring | deliberately not running, or cancelled |
| Pending | neutral | grey dashed ring | waiting on something outside podkit (DNS, a host key) |

Page-specific enums (deployment, server, backup) map onto these through `ui::status`.

### Tables, tabs and menus (`table.rs`, `tabs.rs`, `menu.rs`)

`table(id, caption, headers, rows)` is a table whose first cell is the row header; on a narrow
screen every row becomes a block. A row's actions go behind `row_menu`. `tabs` are links, one
per page of a section; `tabs_with_soon` tags the ones that do nothing yet.

### Page layout (`layout_kit.rs`)

`page_head(title, lede, actions)`: the actions stay on the title's line and the lede wraps under
the title. `grid_2` and `grid_main` (wide and narrow) become one column below 1000px.
`stat_strip(label, &[Stat])` is the page's figures in one card. `radio_cards` and `radio_card`
are one choice per card, and `code_block(label, code)` is text to copy. `notice(kind, body,
action)` (`banner.rs`) is a banner with rich text.

### Coming later (`coming_later.rs`)

For what is designed and has no backend. `later_notice(what, meanwhile)` says so at the top of
the page or section, `later_controls(id, content)` disables the designed form as a whole and says
why to assistive technology, `later_empty` and `later_table` are empty lists, and `soon_tag`
marks a nav item, tab (`tabs_with_soon`) or card. Don't: add sample data, a link or a handler
inside them.

### Segmented control, radio card, disclosure, file input

Markup only, styled in `components.css`. `ui-seg` with `ui-seg-btn` (`aria-pressed`), or
`ui-range` with `ui-range-link` (`aria-current`), for two to four views or ranges; the theme
toggle, the metrics range and the log levels use it. Tabs are for the sections of a page.
`ui-choice-grid` holds `ui-choice` labels around a native radio: a card per option. Plain
radios and checkboxes are painted without a class. `details.ui-disclosure` folds away what most
people never touch. A file input keeps the native control, with its button drawn.

### Meters (`ring.rs`, `memory_bar.rs`, `progress.rs`, `usage_meter.rs`)

`ring(label, percent, MeterLevel)` is a server row's percentage. `memory_bar(&[(name, bytes)],
total)` shows who uses a server's memory, largest first, five parts at most. A progress bar is
orange while something moves; a quota meter is sand, turning amber and rose with its words.

### Chart and metrics section (`ui/charts.rs`, `components/metrics.rs`)

Charts are inline SVG drawn on the server, with no library and no script. `line_chart(&Chart)`
is a pure function (same data, same markup; every label escaped): a `<figure>` with the
title and each series' latest value, an `<svg role="img">` with five y ticks and five x ticks
(UTC), one path per run of readings (a missing reading, or a hole longer than three usual
steps, breaks the line rather than being bridged), and a hover `<title>` per reading. It is
described by `aria-describedby` to a visually hidden sentence (count, latest, average, min,
max) and has a table of the readings (at most 30 rows) behind the `_tables` signal. Series
colors are `chart-1` … `chart-3`, plus `warning` and `destructive-mark` for trouble; a percentage of a whole fixes its axis at
100, a byte count takes the capacity (or ticks at powers of two). `sparkline` is a card's
decoration: no axes, `aria-hidden`, the number sits beside it in text.

`metrics_section(&MetricsSection, &metrics_body(..))` is the frame a resource page embeds:
range links (`?range=1h|24h|7d`, `aria-current`), a "Data tables" toggle, and a Datastar
refresh of `#metrics-body` every 30 seconds written as `document.hidden || @get(...)`, so a
hidden tab sends nothing, plus one request when the tab is visible again. `resource_charts`
gives CPU and memory for an application, database, model or stack; the page's refresh route
answers with `sse::patch(&resource_charts(..))` from `metrics::service`. Do: pass the window
(`from`, `to`) so an empty hour still shows an hour. Don't: bridge a gap, draw a chart for no
readings (say so instead), or put a figure in a chart that is not in its table.

### Toast region and toast (`toast.rs`)

`toast_region()` is on every page (`<section id="toasts" aria-live="polite">`).
`toast(tone, title, description)` appends into it (Datastar patch into `#toasts`; from a handler,
`sse::toast` when something worked and `sse::toast_error` when it did not); the tone is a
filled icon tile; a `Danger` toast is `role="alert"`. Each has a Dismiss button.

`feedback.js` runs the stack: bottom right, above the tab bar on a phone and above a visible save
bar; a manual popover, so it is in the top layer, and moved into an open modal dialog so it stays
clickable and announced there. A toast leaves after six seconds, paused while the pointer or focus
is on it; a `Danger` one stays until dismissed. It also shows a toast itself when an action meets a
network failure or an error status. Toasts confirm a result; they never carry the only copy of an
error: show it inline too. Not for long messages. A save that stays on its page always confirms.

### Save bar (`save_bar.rs`)

The one way a settings form is saved: it shows only while the form differs from its snapshot.
Signals are page-wide, so a page with two such forms gives each a scope (`save_bar_in`); debug
builds refuse to render a page where two bars share a snapshot. Every signal a form posts is
seeded with the saved value, or saving an untouched field would send it empty.

## App shell

Code: `crates/ui/src/shell/`, entered through `layout::app_page(ctx, title, crumbs, body)`;
rules in the "App shell" part of `components.css`; the palette's key handling is section 5 of
`podkit.js`, and `static/side.js` holds the sidebar's right click, drag and drop and timer.
Pages live in `crates/ui/src/pages/<area>/` (one `router()` per area, merged in `lib.rs`).

- **Sidebar, team places:** the brand with the hide button; the favourites; Projects, Servers
  (counting the ones that do not answer), Models, Templates, Sandboxes and Monitoring (counting
  checks that are down and scheduled jobs that failed), which unfolds to Logs, Uptime and
  Scheduled jobs so each is found by its name. Overview and Networks are tabs of Servers.
- **The current page** is quiet: an `accent` wash, bold text and a short `primary` bar, so it
  never rests on color alone. Solid orange is the main button's, one per page.
- **The project in hand** (the page's, else the last one opened): its folders and resources, each
  with a tile tinted by engine and a word when it is deploying or failed, then what was opened
  lately in other projects. Every resource has one menu (dots, right click or the menu key):
  Deploy, Logs, favourite, move to a folder. One that shares its name with another says where it
  is (its project, or its environment) in the recent items, the favourites' tooltips and the
  deployment card (`view::whereabouts`). Dragging does the same things and nothing more. A
  closed folder still shows what is current, busy or failed. Favourites, folders and recent items
  are per person and team (`podkit_core::sidebar`); until a project is arranged it shows "Apps"
  and "Data" folders when it has enough of both, and writes nothing.
- **Foot:** the card about a deployment (in flight with its step, just finished, or failed), else
  the servers that answer and their memory; then the account menu (teams, New team, Team settings,
  Profile, theme, sign out), a letter per project with its state, "new project" and Settings. The
  card, the marks and the letters refresh every 3 seconds while something is in flight, else every
  20, and not while the tab is hidden or a menu is open. The hidden state is the `sidebar` cookie,
  so the server renders it in the first byte and nothing jumps.
- **A sidebar per place:** inside an application or the settings the list is that place's own
  (`shell::Place`), with a way back, so there is never a second menu beside it. Settings groups
  Team, Connections, This podkit and You (`nav::settings_groups`); an application lists
  Overview, Deployments, Logs, Requests, Monitoring, Terminal, the groups Settings, Network
  (Domains first) and Scale, then Security and Models & MCP. A group of one page is that page's
  link. Small settings share a page (Failover & sleep, Models & MCP, the tailnet on Networks);
  their old addresses redirect. A link the role may not use is not rendered, and the palette uses
  the same lists. A page that is designed but not built yet is tagged "Soon".
- **Phone:** the header holds the way back (or the team's mark), the page's name, search, the
  bell and a menu button that opens the whole sidebar as a drawer; the tab bar holds Projects,
  Servers, Models, Monitoring and Settings. Projects, Templates and Sandboxes also show those three
  as pills, the favourites and the deployment card. A place's sidebar is also a strip of group
  pills over its pages.
- **Trail:** shown only below what the sidebar already says. Top-level, application, project and
  settings pages have none; a page inside a project shows Projects / project / environment; a
  server shows the way back to Servers. Pages pass their crumbs as before and the shell decides.
  Projects are switched with the letters, environments from the project page's own menu.
- **Command palette:** Ctrl/⌘-K or the header's search button open a native `<dialog>` with a
  combobox. Typing sends `GET /teams/{team}/search?q=` (debounced); the answer is a Datastar patch
  of the listbox. Focus stays in the input, ↑ ↓ move the selection, Enter opens it, Esc closes and
  focus goes back. Results are the team's own (the `search` service scopes and checks
  permissions) plus pages and actions the role may use. Actions open the page where the action
  is done; none of them mutates.
- **Flash:** an action leaves a message with `shell::flash(&cookies, Tone, "text")` before it
  redirects; the next page shows it once as a toast and drops the cookie.
- **Navigation:** `nav.js` moves between shell pages without loading the document: links, GET
  forms, Back and Forward, and the `redirect`/`reload` of an action fetch the next page and put
  its `.ui-shell` in place of the old one inside a view transition. Signals are cleared as on a
  load, the old page's streams and polls stop, the sidebar keeps its scroll and open groups, focus
  goes to `<main>`, the title is announced, and a thin bar shows after 120ms. Unsaved changes ask
  first. Anything else (sign-in, a page without the shell, a download, another origin, a new
  deploy of the assets, passkey pages) is a normal load. A page script must work on both: listen
  for `podkit:leave` to let go and `podkit:swap` to start again on what arrived.
  Without script, loads cross-fade (`@view-transition`).
- **Keyboard:** the first Tab stop is "Skip to content"; then the sidebar in reading order.

## Projects and environments

Code: `crates/ui/src/pages/projects/{list,environment,picker,cards}.rs`; service reads in
`projects::{overview,trends}`; rules in `css/projects.css`.

- **Projects grid** (`/teams/{t}/projects`, an Explore surface): a name filter and a sort (most
  recently deployed, or name), then one logo card per project: name and slug, up to five resource
  logos then "+N", environments, how many resources there are and how they are doing, and the last
  deploy or failure. The whole card leads to the project's default environment (a stretched link);
  a menu holds Rename and Delete, each a dialog (delete asks for the slug). New project is a
  dialog; success redirects to the new project and leaves a toast (`shell::flash`). No projects: an
  empty state with the same action. Projects have no description yet (there is no column), so the
  card shows the slug.
- **Environment** (`/teams/{t}/projects/{p}` and `/{env_slug}`, an Operate surface): the title
  beside a menu of the environments (switch, new, clone, rename, delete; a refusal such as "still
  has resources" is the dialog's inline error), one primary action (**Create**, which opens the
  picker), then, while something deploys, a banner naming it (with the commit title when a push
  queued it) over the steps Clone, Build, Start, Health check and Switch traffic. Below: the last
  day's requests with deploys marked and the memory in use, each with an empty state until there are
  readings; a "Search and filter" disclosure; a compact card per application and stack; then
  **Data** and **Models and outside services** side by side (buckets and outside services are marked
  Soon). Activity, the network and summary line, and the servers for Auto placement sit in
  disclosures at the foot. The dots menu holds the project's other pages, among them Export and
  import. `?environment=<id>` still picks one by id. An environment's slug cannot be `apps`,
  `databases`, `models` or `environments`: those are the project's other pages.
- **Resource card**: a tile (the branch or package icon for an application, the engine's or
  runtime's logo else), name, status dot with its word, the application's public URL, the engine or
  repository, last deployment or update, and CPU and memory with a sparkline when there are
  readings. While any shown resource is changing the list re-fetches itself every 3 seconds with the
  current filter and stops when nothing changes.
- **Filter**: a real GET form (`?q=&type=`), enhanced by Datastar to patch the grid in place
  (`GET .../{env}/resources`, signals `q` and `type`). A filter that matches nothing says so and
  offers to clear it.
- **Needs attention** (over the projects): what failed, each with the way to it, then servers that
  do not answer and what Monitoring found. It reads what the sidebar knows, and is absent when all
  is well.
- **Create-resource picker** (`/{env_slug}/create`): a page of cards for what the caller may
  create, grouped as Application (Git repository, Container image), Database (PostgreSQL, MySQL,
  MongoDB, Redis) and More (Compose stack, Template, Model, Scheduled task). Every link carries
  `?environment=<id>`. The cards are the `KINDS` table in `picker.rs`.
- **Width**: a list page puts `ui-wide` on its root so the shell's wrapper grows from 4xl to 80rem.
- **Canvas** (`/{p}/canvas`): the map with an inspector panel for the selected node (status,
  connections with Disconnect, Connect to, Add domain, Open). A mouse click selects, Enter or a
  double click opens. It opens with the whole map in view, names keeping their size as it shrinks;
  a phone starts with the list. `static/canvas.js` boots on each arrival and lets go on `podkit:leave`. Staged
  changes are marked coming later; each wire still applies when it is confirmed.
- **Infrastructure as code and export**: `/{p}/iac` pairs the file as it is with a file to plan and
  apply; `/{p}/iac/bundle` offers the podkit.toml and the Quadlet eject, and marks sealed bundles
  coming later. `/settings/import` shows one card per source above the importer's form.
- **Clone**: the dialog lists what is always copied, and buckets and external resources as Soon.

## Empty, loading and error patterns

- **Empty:** `empty_state` in place of the list, with the single next action. A filtered
  list that matches nothing says so and offers to clear the filter.
- **Loading:** server-rendered pages are not "loading". `feedback.js` marks the button of any
  Datastar action or form post as working by itself (spinner, `aria-busy`, further clicks
  ignored); add `data-busy-label="Deploying…"` for a present-tense label. A lost connection shows
  "Connection lost, trying again" until a request gets through. For a region that arrives later,
  a `skeleton` of its shape inside an `aria-busy` container. Never an indefinite spinner without a
  timeout message.
- **Error:** next to where it happened. A field error under its field (`error_text`); an
  action error in the form's `_error` signal (`form_error`, `role="alert"`); a page that
  cannot load, the error page with the HTTP status and a way back. Say what failed and what
  the person can do ("podkit could not open an SSH connection to 10.0.0.5. Check the address
  and try again."), not an internal message. A toast may add to an inline error, never
  replace it.
- **Permission:** an action the user may not take is not rendered. A forged request is
  refused by the service, and cross-team resources answer 404.

## Motion

Motion explains a change; it never decorates and never delays. Durations 120–200ms,
`--ease-out`, properties `opacity` and `translate`/`scale` only.

- Dialog, menu, select picker, toast: fade plus a 0.5rem translate on enter
  (`@starting-style`); exit uses `transition-behavior: allow-discrete` where supported.
- Page navigation: a 140ms cross-fade (`document.startViewTransition` in `nav.js`, and
  `@view-transition { navigation: auto }` for full loads); elements
  that should stay put can carry `.ui-vt-chrome`.
- A pressed button moves 1px; a working mark turns; a live log dot pulses; a skeleton pulses.
- **`prefers-reduced-motion: reduce`:** transforms and the view transition are off, and a
  global rule shortens every animation and transition to ~0ms. New motion must sit inside
  `@media (prefers-reduced-motion: no-preference)` or be a plain fade.

## Accessibility

- WCAG 2.2 AA. Contrast as above; focus is always visible (`:focus-visible` ring from
  `ring`); never `outline: none` without a replacement.
- Everything works by keyboard: links and buttons in a logical order, dialogs trap and
  return focus and close on Esc, menus open with Enter/Space/ArrowDown and close on Esc or
  outside click, tooltips show on focus.
- Native elements first (`<button>`, `<a>`, `<dialog>`, `<details>`); ARIA only to name or
  describe. Icon-only controls have `aria-label`; decorative icons and dots are
  `aria-hidden`.
- Every control has a visible `<label>`; help and error text are linked with
  `aria-describedby`; invalid fields set `aria-invalid`; errors are `role="alert"`.
- One `<h1>` per page, headings in order. Landmarks: `<header>`, `<nav aria-label>`,
  `<main>`, the `aria-live` toast region.
- Touch targets are at least 44px on coarse pointers. Text uses `rem`, so the OS text scale
  applies; layouts hold at 200% zoom and at 320px wide.
- Tables are real tables; a scrollable region is focusable and named.
- State is never color alone: status shows its word, errors show text.

## Browser support

Baseline widely available features need no fallback. Newer ones degrade as above:

| Feature | Where missing |
|---|---|
| `command` / `commandfor` | `podkit.js` does the toggle, show-modal and close; the dialog button also has a Datastar fallback that opens it |
| Anchor positioning | menus become a bottom sheet; tooltips use plain absolute placement |
| `@view-transition`, `startViewTransition` | instant navigation |
| `closedby` | podkit.js closes on click outside |
| `light-dark()` | needs a 2024 browser; no fallback |

## Adding to the system

1. Look for a chadcn component first; its gallery shows each one in every state. A file in
   `components/` is for what chadcn has no part for.
2. New components go in a NEW file under `crates/ui/src/components/`, with render tests
   (aria attributes, escaping) and an entry here.
3. Classes: whole string literals; a utility encre-css knows or a `.ui-*` rule in
   `components.css`. `build.rs` fails the build on an unknown class.
4. Use only tokens; no literal colors; motion inside `prefers-reduced-motion: no-preference`.
5. Check a page that uses it in dark and light, at 1440 and 390px, with the keyboard.
