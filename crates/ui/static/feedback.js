/* feedback.js: tells the person what their click is doing. Buttons show they are working, toasts are
   stacked where nothing can cover them and leave by themselves, and a lost connection says so. It
   works from Datastar's `datastar-fetch` events and from the fetch calls themselves, so no page has
   to ask for any of it. It loads before Datastar, so that the first request is watched too. */
const d = document;
const podkit = (window.podkit ||= {});

/* ---- Toasts ---------------------------------------------------------------------------------------- */

const region = d.getElementById("toasts");

/* A modal dialog makes everything outside it inert, so while one is open the region lives inside it.
   It is a manual popover, shown after the dialog, so it is above it in the top layer. */
const place = (again) => {
	if (!region) return;
	const host = [...d.querySelectorAll("dialog:modal")].pop() ?? d.body;
	const moved = region.parentElement !== host;
	if (moved) host.append(region);
	if (!region.showPopover) return;
	region.popover = "manual";
	const open = region.matches(":popover-open");
	if (open && again) region.hidePopover();
	if (!open || again) region.showPopover();
};
/* The stack never covers a save bar: it sits above one that is at the bottom of the window. */
const lift = () => {
	if (!region?.childElementCount) return;
	const bar = d.querySelector(".cn-save-bar[data-dirty]")?.getBoundingClientRect();
	region.style.bottom = bar && bar.top < innerHeight && bar.bottom > innerHeight / 2 ? `${innerHeight - bar.top + 8}px` : "";
};

/* How long a toast stays is chadcn's `toast.js`. */
if (region) {
	new MutationObserver((records) => {
		const added = records.flatMap((r) => [...r.addedNodes]).filter((n) => n instanceof HTMLElement && n.matches(".cn-toast"));
		if (!added.length) return;
		while (region.childElementCount > 4) region.firstElementChild.remove();
		place(true);
		lift();
	}).observe(region, { childList: true });
	/* Flash messages of a page that was loaded, and those nav.js carried over a load. */
	const carried = sessionStorage.getItem("podkit:toasts");
	sessionStorage.removeItem("podkit:toasts");
	if (carried && !region.childElementCount) region.innerHTML = carried;
	place();

	new MutationObserver((records) => {
		if (records.some((r) => r.target instanceof HTMLDialogElement)) place(true);
		if (records.some((r) => r.attributeName === "data-dirty")) requestAnimationFrame(lift);
	}).observe(d.body, { subtree: true, attributes: true, attributeFilter: ["open", "data-dirty"] });
	addEventListener("podkit:leave", () => d.body.append(region));
	addEventListener("podkit:swap", () => setTimeout(() => (place(true), lift())));
	addEventListener("scroll", lift, { passive: true });
	addEventListener("resize", lift);
}

/* A toast made here, for what only the browser knows. Same markup as components::toast. */
const failed = (title, text) => {
	if (!region || [...region.querySelectorAll(".cn-toast-text span")].some((p) => p.textContent === text)) return;
	const sprite = d.querySelector('svg use[href*="/static/icons.svg"]')?.getAttribute("href").split("#")[0];
	const el = (tag, cls, ...kids) => {
		const e = d.createElement(tag);
		e.className = cls;
		e.append(...kids);
		return e;
	};
	const icon = (name) => {
		const ns = "http://www.w3.org/2000/svg", svg = d.createElementNS(ns, "svg"), use = d.createElementNS(ns, "use");
		svg.setAttribute("class", "cn-icon");
		svg.setAttribute("aria-hidden", "true");
		if (sprite) use.setAttribute("href", `${sprite}#${name}`);
		svg.append(use);
		return svg;
	};
	const x = el("button", "cn-button cn-button-ghost cn-button-square cn-button-sm", icon("x"));
	x.dataset.cnDismiss = "";
	x.type = "button";
	x.setAttribute("aria-label", "Dismiss");
	const toast = el("div", "cn-toast cn-toast-danger",
		icon("circle-alert"),
		el("div", "cn-toast-text", el("strong", "", title), el("span", "", text)),
		x);
	toast.dataset.ui = "toast";
	toast.setAttribute("role", "alert");
	region.append(toast);
	return toast;
};

/* ---- The connection -------------------------------------------------------------------------------- */

let notice = null;
let probing = 0;
const nativeFetch = window.fetch.bind(window);
const online = () => {
	clearInterval(probing);
	probing = 0;
	notice?.remove();
	notice = null;
	/* The retry went through, so nothing was lost after all. */
	region?.querySelectorAll("[data-network]").forEach((t) => t.remove());
};
const lost = () => {
	if (!notice) {
		notice = d.createElement("p");
		notice.className = "ui-offline";
		notice.setAttribute("role", "status");
		notice.textContent = "Connection lost, trying again";
		(region?.parentElement ?? d.body).append(notice);
		if (notice.showPopover) {
			notice.popover = "manual";
			notice.showPopover();
		}
	}
	probing ||= setInterval(() => nativeFetch("/static/favicon.svg", { cache: "no-store" }).then(online, () => {}), 3000);
};
podkit.lost = lost;
addEventListener("offline", lost);
addEventListener("online", online);

/* Datastar's requests are watched for a lost connection. Its reads also end with their page: it keeps
   a stream open after the element is gone, and would patch the next page with it. So a read carries a
   signal of the page's; when nav.js leaves, the response ends as if the server had finished, which
   Datastar takes quietly. Writes are left to finish. */
let page = new AbortController();
addEventListener("podkit:leave", () => {
	page.abort();
	page = new AbortController();
});

/* `res` with a body that closes, without an error, once `gone` fires. */
const endable = (res, gone) => {
	if (!res.body) return res;
	const reader = res.body.getReader();
	const body = new ReadableStream({
		async pull(out) {
			try {
				const { done, value } = await reader.read();
				if (done) out.close();
				else out.enqueue(value);
			} catch (e) {
				if (gone.aborted) out.close();
				else out.error(e);
			}
		},
		cancel: (why) => reader.cancel(why),
	});
	return new Response(body, { status: res.status, headers: res.headers });
};

window.fetch = async (input, init) => {
	if (!init?.headers?.["Datastar-Request"]) return nativeFetch(input, init);
	const read = init.method === "GET";
	const gone = page.signal;
	try {
		const res = await nativeFetch(input, read ? { ...init, signal: AbortSignal.any([init.signal, gone]) } : init);
		if (probing) online();
		return read ? endable(res, gone) : res;
	} catch (e) {
		if (read && gone.aborted) return new Response(null, { status: 204 });
		if (!init.signal?.aborted && e.name !== "AbortError") {
			lost();
			const toast = !read && failed("Couldn't save", "The network dropped. Your changes are still in the form.");
			if (toast) toast.dataset.network = "";
		}
		throw e;
	}
};

/* ---- A control that is working --------------------------------------------------------------------- */

const CONTROL = 'button, [role="button"], a.cn-button';
const working = new Map();
let submitted = null;
addEventListener("submit", (e) => (submitted = e.submitter), true);

/* The button a request came from: the element itself, or a form's submit button. */
const control = (el) => {
	if (!(el instanceof HTMLElement)) return null;
	if (!(el instanceof HTMLFormElement)) return el.matches(CONTROL) ? el : null;
	return submitted?.form === el ? submitted : el.querySelector('button[type="submit"], button:not([type])');
};
/* The label in the present tense, where the button gives one. */
const relabel = (b) => {
	const words = (n) => n.nodeType === Node.TEXT_NODE && n.textContent.trim();
	// chadcn's button keeps its label in a span of its own.
	const label = b.matches(".cn-button") && b.querySelector(":scope > span");
	const text = [...(label || b).childNodes].reverse().find(words);
	if (!b.dataset.busyLabel || !text) return () => {};
	const was = text.textContent;
	text.textContent = b.dataset.busyLabel;
	return () => (text.textContent = was);
};
const busy = (b) => {
	const had = b.getAttribute("aria-busy");
	const restore = relabel(b);
	b.setAttribute("aria-busy", "true");
	b.setAttribute("aria-disabled", "true");
	b.dataset.working = "";
	return () => {
		restore();
		if (had === null) b.removeAttribute("aria-busy");
		else b.setAttribute("aria-busy", had);
		b.removeAttribute("aria-disabled");
		delete b.dataset.working;
	};
};

d.addEventListener("datastar-fetch", (e) => {
	const { type, el, argsRaw } = e.detail;
	let held = working.get(el);
	if (type === "started") {
		const b = held ? null : control(el);
		if (b) working.set(el, (held = { count: 0, done: busy(b) }));
		if (held) held.count++;
	} else if (type === "finished" && held && --held.count <= 0) {
		held.done();
		working.delete(el);
	} else if (type === "error" && held && Number(argsRaw?.status) >= 400) {
		failed("That didn't work", Number(argsRaw.status) >= 500
			? "podkit answered with an error. Your changes are still in the form."
			: "podkit refused the request. Reload the page and try again.");
	}
});

/* A second click while it works does nothing; the button stays focusable and readable. */
addEventListener("click", (e) => {
	if (e.target instanceof Element && e.target.closest("[data-working]")) {
		e.preventDefault();
		e.stopImmediatePropagation();
	}
}, true);

/* Plain form posts load a new page; until it arrives the button shows it is on its way. */
addEventListener("submit", (e) => {
	const form = e.target, b = e.submitter;
	if (e.defaultPrevented || !b || !(form instanceof HTMLFormElement) || form.getAttribute("method")?.toLowerCase() !== "post" || form.getAttribute("target")) return;
	const done = busy(b);
	/* A download leaves the page where it is, so the button comes back by itself. */
	const undo = setTimeout(done, 8000);
	addEventListener("pageshow", () => (clearTimeout(undo), done()), { once: true });
});
