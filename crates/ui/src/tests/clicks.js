// Clicks every menu item, everything that opens a dialog and every button in those dialogs,
// and says which of them did nothing. Runs in the page, a slice at a time: `clicks.run()`.
window.clicks = (() => {
	const dead = [], clicked = [];
	// What happened since the last click.
	let did = new Set(), working = 0, leaving = null, control = null;
	const wait = (ms) => new Promise((done) => setTimeout(done, ms));
	const until = async (ready, ms) => {
		for (const end = performance.now() + ms; !ready() && performance.now() < end;) await wait(5);
		return ready();
	};

	// Reads reach the server; what would change something is answered here.
	const real = window.fetch;
	window.fetch = (input, init) => {
		did.add("request");
		const { url, method } = new Request(input, init);
		if (method !== "GET") return Promise.resolve(new Response(null, { status: 204 }));
		if (url.split("#")[0] === leaving) return new Promise(() => {});
		return real(input, init);
	};
	window.confirm = () => did.add("confirm") && true;
	window.open = () => did.add("window") && null;
	Object.defineProperty(navigator, "clipboard", { value: { writeText: async () => void did.add("clipboard") } });
	document.addEventListener("datastar-fetch", ({ detail: { type } }) => {
		if (type === "started") working += 1;
		else if (type === "finished") working -= 1;
	}, true);
	for (const type of ["invalid", "input", "datastar-signal-patch"]) addEventListener(type, () => did.add(type), true);
	// The last to hear of it: what no script took is what the browser would do.
	addEventListener("submit", (e) => {
		did.add("submit");
		if (e.target.method !== "dialog") e.preventDefault();
	});
	addEventListener("click", (e) => {
		if (!e.target.closest?.("a[href]") || e.defaultPrevented) return;
		did.add("link");
		e.preventDefault();
	});
	addEventListener("error", (e) => dead.push(`${name(control)}: ${e.message}`));
	new MutationObserver((changes) => {
		// A control marked busy, or its menu closing, is not yet an answer.
		const own = control?.closest(".cn-menu") ?? control;
		if (changes.some((c) => !own?.contains(c.target) && !(c.type === "attributes" && c.attributeName === "aria-expanded"))) did.add("change");
	}).observe(document.documentElement, { subtree: true, childList: true, attributes: true, characterData: true });

	const name = (c) => {
		if (!c) return "the page";
		const label = (c.getAttribute("aria-label") || c.textContent).trim().replace(/\s+/g, " ").slice(0, 50);
		const inside = c.closest("dialog, .cn-menu");
		return `"${label}"${inside?.id ? ` in #${inside.id}` : ""}`;
	};
	const usable = (c) => c.isConnected && !c.matches(':disabled, [aria-disabled="true"]') && !c.closest("[inert], [hidden]");
	const target = (c) => document.getElementById(c.getAttribute("commandfor") ?? "");

	const click = async (c) => {
		control = c;
		leaving = c.href?.split("#")[0] ?? null;
		// What is still on its way from the last click must not pass for this one's.
		await until(() => working <= 0, 3000);
		await wait(0);
		did = new Set();
		const [command, dialog] = [c.getAttribute("command"), target(c)];
		const closed = c.closest("dialog");
		c.click();
		let done = () => did.size > 0 || (closed && !closed.open);
		if (command === "show-modal") done = () => dialog?.open;
		if (command === "toggle-popover") done = () => dialog?.matches(":popover-open");
		if (command === "close") done = () => dialog && !dialog.open;
		if (!(await until(done, 1000))) dead.push(`${name(c)} ${command ? `did not ${command} #${c.getAttribute("commandfor")}` : "did nothing"}`);
		await until(() => working <= 0, 3000);
		clicked.push(name(c));
	};
	const tidy = () => {
		for (const d of document.querySelectorAll("dialog[open]")) d.close();
		for (const m of document.querySelectorAll(":popover-open")) m.hidePopover();
	};

	// The frame is the same around every page of a kind; its controls are clicked once.
	const known = new Set(JSON.parse(sessionStorage.clicked ?? "[]"));
	const fresh = (c) => {
		if (c.closest("main, dialog")) return true;
		const key = `${c.textContent.trim()}|${c.closest(".cn-menu")?.id ?? c.getAttribute("commandfor")}`.replace(/\d+/g, "N");
		return !known.has(key) && known.add(key);
	};
	const queue = [...document.querySelectorAll('.cn-menu .cn-menu-item, [command="show-modal"]')].filter((c) => usable(c) && fresh(c));
	sessionStorage.clicked = JSON.stringify([...known]);
	const opened = new Set();

	return {
		/** Works for a while; `left` says whether to call again. */
		async run() {
			const end = performance.now() + 10000;
			while (queue.length && performance.now() < end) {
				const c = queue.shift();
				if (!usable(c)) continue;
				tidy();
				await click(c);
				const dialog = c.getAttribute("command") === "show-modal" && target(c);
				if (!dialog?.open || opened.has(dialog.id)) continue;
				opened.add(dialog.id);
				const inside = [...dialog.querySelectorAll('button:not([command="show-modal"], .cn-menu *)')];
				for (const button of inside) {
					if (!dialog.open) dialog.showModal();
					// A later step of the dialog is there but not shown.
					if (!usable(button) || !button.checkVisibility()) continue;
					await click(button);
				}
			}
			tidy();
			return { left: queue.length, dead: dead.splice(0), clicked: clicked.splice(0) };
		},
	};
})();
