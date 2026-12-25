/* nav.js: moves between the pages of the signed-in shell without loading the document again. A plain
   click on a same-origin link, a GET form, Back and Forward, and the redirects and reloads an action
   asks for all fetch the next page and put its shell in place of the one on screen. Anything it cannot
   do that way (sign-in, a download, another origin, a new deploy) is a normal load, so every page
   works without this file.

   Page scripts listen for `podkit:swap` on window to take up what arrived; `podkit:leave` is sent
   just before the old shell is removed. */
import { mergePatch, root } from "./datastar-1.0.5.js";

const d = document;
const podkit = (window.podkit ||= {});
const shellOf = (doc) => doc.querySelector(".ui-shell");
/* What a deploy changes: the stylesheet and scripts in the head, each named with its hash. */
const assets = (doc) => [...doc.head.querySelectorAll('link[rel="stylesheet"], script[src]')]
	.map((e) => e.getAttribute("href") || e.getAttribute("src")).join(" ");
const booted = assets(d);
/* Pages whose script binds once to what was there when the document loaded. */
const NEEDS_LOAD = "[data-passkey]";

/* ---- The visit ------------------------------------------------------------------------------------- */

const path = (url) => { const u = new URL(url, location.href); return u.pathname + u.search; };
let shown = location.href;
let index = history.state?.nav ?? 0;
const scrolled = new Map();
let current = null;

const bar = d.createElement("div");
bar.className = "ui-nav-progress";
bar.hidden = true;
const announcer = d.createElement("p");
announcer.className = "sr-only";
announcer.setAttribute("aria-live", "polite");
announcer.setAttribute("aria-atomic", "true");
d.body.append(bar, announcer);
let slow = 0;
const progress = (on) => {
	clearTimeout(slow);
	if (on) slow = setTimeout(() => (bar.hidden = false), 120);
	else bar.hidden = true;
};

/* A message the server left for the next page is in the response we are about to throw away. */
const keepToasts = (doc) => {
	const html = doc.querySelector("#toasts")?.innerHTML.trim();
	if (html) sessionStorage.setItem("podkit:toasts", html);
};

async function swap(doc) {
	const old = shellOf(d);
	const next = d.adoptNode(shellOf(doc));
	const scripts = [...next.querySelectorAll("script[src]")];
	scripts.forEach((s) => s.remove());
	const side = old.querySelector("#side");
	const sideScroll = [side, ...(side?.querySelectorAll("*") ?? [])].filter((e) => e?.scrollTop);
	const offsets = sideScroll.map((e) => [e === side ? null : e.className, e.scrollTop]);
	const open = [...(side?.querySelectorAll("details[open] > summary") ?? [])].map((s) => s.textContent.trim());

	window.dispatchEvent(new Event("podkit:leave"));
	const mark = d.createComment("");
	old.replaceWith(mark);
	/* Datastar cleans up removed elements in a microtask; then the old page's signals go, so none of them
	   reaches the next page's requests or its save bars' snapshots, just as after a load. */
	await null;
	mergePatch(Object.fromEntries(Object.keys(root).map((k) => [k, null])));
	mark.replaceWith(next);

	const aside = next.querySelector("#side");
	for (const s of aside?.querySelectorAll("details > summary") ?? []) {
		if (open.includes(s.textContent.trim())) s.parentElement.open = true;
	}
	for (const [cls, top] of offsets) {
		const el = cls === null ? aside : aside?.getElementsByClassName(cls)[0];
		if (el) el.scrollTop = top;
	}
	d.querySelector("#toasts")?.append(...[...doc.querySelectorAll("#toasts > *")].map((t) => d.adoptNode(t)));
	d.title = doc.title;
	for (const s of scripts) {
		const src = s.getAttribute("src");
		if (d.querySelector(`script[src="${CSS.escape(src)}"]`)) continue;
		d.body.append(Object.assign(d.createElement("script"), { type: "module", src }));
	}
	window.dispatchEvent(new Event("podkit:swap"));
}

/* `how`: "push" (a link or a form), "stay" (an action sent us here, so the same page keeps its place),
   "pop" (Back or Forward, the address already changed). */
async function visit(url, how = "push") {
	current?.abort();
	const run = (current = new AbortController());
	const same = path(url) === path(shown);
	const hash = new URL(url, location.href).hash;
	const load = (to) => {
		if (how === "pop") location.reload();
		else location.assign(to);
	};
	if (how !== "pop") scrolled.set(index, scrollY);
	progress(true);
	let res, doc;
	try {
		res = await fetch(url, { signal: run.signal, credentials: "same-origin", headers: { Accept: "text/html" } });
		const type = res.headers.get("content-type") ?? "";
		if (!res.ok || !type.includes("text/html")) {
			run.abort();
			progress(false);
			return load(url);
		}
		doc = new DOMParser().parseFromString(await res.text(), "text/html");
	} catch {
		if (run.signal.aborted) return;
		progress(false);
		/* Either the server cannot be reached, and the page on screen is worth keeping, or the address
		   redirected to another origin, which only the browser itself can follow. */
		const up = await fetch("/static/favicon.svg", { cache: "no-store" }).then(() => true, () => false);
		if (up) return load(url);
		window.dispatchEvent(new Event("podkit:stay"));
		podkit.lost?.();
		return;
	}
	if (run.signal.aborted) return;
	const target = new URL(res.url);
	target.hash = hash;
	if (!shellOf(doc) || !shellOf(d) || assets(doc) !== booted || doc.querySelector(NEEDS_LOAD)) {
		keepToasts(doc);
		progress(false);
		return load(target.href);
	}

	const kept = same && how === "stay" ? scrollY : null;
	if (how === "push" || how === "stay") {
		if (path(target) === path(shown)) history.replaceState({ nav: index }, "", target);
		else history.pushState({ nav: ++index }, "", target);
	} else if (path(target) !== path(location.href)) history.replaceState({ nav: index }, "", target);
	shown = target.href;

	const apply = async () => {
		await swap(doc);
		const main = d.querySelector("#main");
		const at = hash && d.getElementById(decodeURIComponent(hash.slice(1)));
		if (at) at.scrollIntoView({ behavior: "instant" });
		else scrollTo({ top: kept ?? (how === "pop" ? scrolled.get(index) ?? 0 : 0), behavior: "instant" });
		if (kept === null) {
			/* A dialog's own autofocus is for when it opens. */
			const first = [...(main?.querySelectorAll("[autofocus]") ?? [])].find((e) => !e.closest("dialog, [popover]"));
			(first ?? main)?.focus({ preventScroll: true });
		} else if (d.activeElement === d.body) main?.focus({ preventScroll: true }); /* its control is gone */
	};
	const still = matchMedia("(prefers-reduced-motion: reduce)").matches || d.documentElement.dataset.motion === "reduce";
	if (d.startViewTransition && !still && !d.hidden) {
		const t = d.startViewTransition(apply);
		t.ready.catch(() => {});
		await t.updateCallbackDone;
	} else await apply();
	progress(false);
	if (kept === null) announcer.textContent = d.title.replace(/ · podkit$/, "");
}

/* ---- What asks for a visit ------------------------------------------------------------------------- */

/* For the server's redirects and reloads (ui::sse). */
podkit.go = (url) => {
	const to = new URL(url, location.href);
	if (to.origin !== location.origin || !shellOf(d)) return location.assign(to.href);
	return visit(to.href, "stay");
};
podkit.reload = () => (shellOf(d) ? visit(location.href, "stay") : location.reload());

/* A save bar held a link back and the person chose to discard. */
d.addEventListener("chadcn:leave", (e) => {
	e.preventDefault();
	podkit.go(e.detail.href);
});

/* On window, so it runs after everything that may have claimed the click or the submit. */
addEventListener("click", (e) => {
	if (e.defaultPrevented || e.button || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || !shellOf(d)) return;
	const a = e.target instanceof Element ? e.target.closest("a[href]") : null;
	if (!(a instanceof HTMLAnchorElement) || (a.target && a.target !== "_self") || a.hasAttribute("download")) return;
	if (a.origin !== location.origin || a.relList.contains("external") || a.pathname.startsWith("/static/")) return;
	/* A link within the page is the browser's to scroll. */
	if (a.href.includes("#") && path(a.href) === path(location.href)) return;
	e.preventDefault();
	visit(a.href);
});
addEventListener("submit", (e) => {
	const form = e.target;
	if (e.defaultPrevented || !(form instanceof HTMLFormElement) || !shellOf(d)) return;
	const by = e.submitter;
	/* Attributes, not properties: a field named `target` or `method` hides the property. */
	const method = (by?.getAttribute("formmethod") || form.getAttribute("method") || "get").toLowerCase();
	const target = form.getAttribute("target");
	if (method !== "get" || (target && target !== "_self")) return;
	const url = new URL(by?.getAttribute("formaction") || form.getAttribute("action") || location.href, location.href);
	if (url.origin !== location.origin) return;
	url.search = new URLSearchParams(new FormData(form, by)).toString();
	e.preventDefault();
	visit(url.href);
});

/* Back and Forward. With unsaved changes on screen, step back to where we were, ask, and only then go. */
let undoing = null;
let sure = false;
addEventListener("popstate", (e) => {
	const to = e.state?.nav;
	if (undoing) {
		const then = undoing;
		undoing = null;
		return then();
	}
	if (path(location.href) === path(shown)) {
		/* A move within the page: a `#section` link makes an entry without state. */
		if (to === undefined) history.replaceState({ nav: ++index }, "");
		else index = to;
		return;
	}
	const delta = (to ?? index - 1) - index;
	if (!sure && delta && window.chadcn?.unsaved?.()) {
		undoing = () => chadcn.ask().then((ok) => ok && ((sure = true), history.go(delta)));
		return history.go(-delta);
	}
	sure = false;
	scrolled.set(index, scrollY);
	index = to ?? index + delta;
	visit(location.href, "pop");
});

history.scrollRestoration = "manual";
addEventListener("pagehide", () => (history.scrollRestoration = "auto"));
addEventListener("pageshow", () => (history.scrollRestoration = "manual"));
if (history.state?.nav === undefined) history.replaceState({ ...history.state, nav: index }, "");
