/* page.js: tooltips, Ctrl+K and theme on top of native HTML; each part feature-detected.
   Debug builds: ?nofeature=invoker,interest,anchor forces the fallbacks. */
(() => {
	const d = document;
	const $ = (s, r = d) => r.querySelector(s);
	const $$ = (s, r = d) => [...r.querySelectorAll(s)];
	const off = $('meta[name="podkit-debug"]')
		? (new URLSearchParams(location.search).get("nofeature") || "").split(",")
		: [];
	const has = (name, test) => test && !off.includes(name);
	const native = {
		invoker: has("invoker", "commandForElement" in HTMLButtonElement.prototype),
		interest: has("interest", "interestForElement" in HTMLButtonElement.prototype),
		anchor: has("anchor", CSS.supports("position-area", "block-end")),
	};
	const at = (e) => (e.target instanceof Element ? e.target : null);

	/* No anchor positioning: put the popover under its trigger (above if no room), inside the viewport. */
	const place = (pop, anchor, centered) => {
		if (native.anchor || !anchor) return;
		pop.style.cssText += ";position:fixed;position-area:none;position-try-fallbacks:none;inset:auto;margin:0";
		const a = anchor.getBoundingClientRect(), w = pop.offsetWidth, h = pop.offsetHeight;
		const left = centered ? a.left + a.width / 2 - w / 2 : a.left;
		const below = a.bottom + 6 + h <= innerHeight || a.top - 6 - h < 0;
		pop.style.left = `${Math.max(8, Math.min(left, innerWidth - w - 8))}px`;
		pop.style.top = `${Math.max(8, below ? a.bottom + 6 : a.top - 6 - h)}px`;
	};

	/* Invoker commands, run here when the browser lacks them. A popover just light-dismissed stays closed. */
	let wasOpen = false;
	d.addEventListener("pointerdown", (e) => {
		const b = at(e)?.closest("button[commandfor]");
		wasOpen = !!b && !!d.getElementById(b.getAttribute("commandfor"))?.matches(":popover-open");
	}, true);
	d.addEventListener("click", (e) => {
		const b = at(e)?.closest("button[commandfor]");
		if (!b) return;
		const t = d.getElementById(b.getAttribute("commandfor")), c = b.getAttribute("command");
		if (native.invoker || !t) return;
		e.preventDefault();
		if (c === "show-modal") t.showModal();
		else if (c === "close") t.close();
		else if (c === "toggle-popover" && !wasOpen) t.togglePopover({ source: b });
	});
	/* Tooltips: `interestfor` opens the hint on hover and focus; without it, do the same. */
	if (!native.interest) {
		const hint = (e) => {
			const b = at(e)?.closest("[interestfor]");
			return b && [b, d.getElementById(b.getAttribute("interestfor"))];
		};
		const show = (e) => {
			const [b, t] = hint(e) || [];
			if (!t || t.matches(":popover-open")) return;
			t.showPopover();
			place(t, b, true);
		};
		const hide = (e) => {
			const [, t] = hint(e) || [];
			if (t?.matches(":popover-open")) t.hidePopover();
		};
		d.addEventListener("pointerover", show);
		d.addEventListener("focusin", show);
		d.addEventListener("pointerout", hide);
		d.addEventListener("focusout", hide);
		d.addEventListener("keydown", (e) => {
			if (e.key === "Escape") $$('[popover="hint"]:popover-open').forEach((t) => t.hidePopover());
		});
	}

	/* A customizable select carries its own `<button><selectedcontent>`. Where the browser leaves that button
	   empty (Firefox) it has no name, so it gets the select's: its `aria-label`, `aria-labelledby` or label. */
	const labelText = (l) => {
		const c = l.cloneNode(true);
		c.querySelectorAll("select,input,textarea").forEach((x) => x.remove());
		return c.textContent.replace(/\s+/g, " ").trim();
	};
	const selectName = (s) =>
		s.getAttribute("aria-label")
		|| (s.getAttribute("aria-labelledby") || "").split(/\s+/).map((i) => d.getElementById(i)?.textContent.trim()).filter(Boolean).join(" ")
		|| [...(s.labels || [])].map(labelText).join(" ").trim()
		|| s.name || "Choose an option";
	const nameSelects = () => {
		for (const b of $$("select > button:not([aria-label])")) b.setAttribute("aria-label", selectName(b.parentElement));
	};
	nameSelects();
	new MutationObserver(nameSelects).observe(d.body, { childList: true, subtree: true });

	/* Ctrl/Cmd+K toggles the command palette; another open dialog is left alone. */
	addEventListener("keydown", (e) => {
		const p = $("#palette");
		if (!p || !(e.ctrlKey || e.metaKey) || e.altKey || e.key.toLowerCase() !== "k") return;
		e.preventDefault();
		if (p.open) p.close();
		else if (!$("dialog[open]")) p.showModal();
	});

	/* `?new` (the sidebar's "New project") opens the page's create dialog. */
	const openNew = () => new URLSearchParams(location.search).has("new") && $("#project-create")?.showModal();
	openNew();
	addEventListener("podkit:swap", openNew);

	/* Theme: the form posts for the cookie; the page changes at once. Works without script too. */
	d.addEventListener("submit", (e) => {
		const form = at(e);
		if (!form?.matches('form[action="/theme"]')) return;
		const choice = e.submitter?.value;
		if (!["system", "light", "dark"].includes(choice)) return;
		e.preventDefault();
		const root = d.documentElement;
		root.classList.remove("light", "dark");
		if (choice !== "system") root.classList.add(choice);
		const meta = $('meta[name="color-scheme"]');
		if (meta) meta.content = choice === "system" ? "dark light" : choice;
		$$("[aria-pressed]", form).forEach((b) => b.setAttribute("aria-pressed", String(b === e.submitter)));
		fetch("/theme", { method: "POST", body: new URLSearchParams({ theme: choice }), redirect: "manual", credentials: "same-origin" });
	});
})();
