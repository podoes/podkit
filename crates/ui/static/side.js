/* side.js: what the sidebar's menus cannot do by themselves (ui/shell). Every listener is on
   the document and looks elements up when the event happens, so it keeps working when the
   frame is swapped or patched.

   1. A right click (or the menu key) on a resource or folder opens its menu.
   2. Dragging a resource onto the favourites, a folder or the project's name clicks the menu
      item that does the same, so there is one path to every change.
   3. Following a link in the phone's drawer closes it.
   4. An idle page asks for the sidebar's live parts every twenty seconds.
   5. A row of tabs that scrolls sideways starts with the current one in view. */
(() => {
	const d = document, root = d.documentElement;
	if (root.dataset.sideScript) return;
	root.dataset.sideScript = "1";
	const at = (e, s) => (e.target instanceof Element ? e.target.closest(s) : null);

	d.addEventListener("contextmenu", (e) => {
		const item = at(e, "[data-side-item]");
		const button = item?.querySelector(':scope > [aria-haspopup="menu"]');
		if (!button) return;
		e.preventDefault();
		button.click();
	});

	/* The id of the row being dragged, not the row: a patch may replace it meanwhile. */
	let dragged = null;
	const command = (target) => {
		const drop = target?.dataset.sideTarget;
		return drop ? d.getElementById(dragged)?.querySelector(`[data-side-drop="${CSS.escape(drop)}"]`) : null;
	};
	const unmark = () => d.querySelectorAll(".ui-drop").forEach((t) => t.classList.remove("ui-drop"));
	const stop = () => {
		dragged = null;
		delete root.dataset.sideDrag;
		unmark();
	};
	d.addEventListener("dragstart", (e) => {
		const item = at(e, "#side [data-side-item]");
		if (!item?.id) return;
		dragged = item.id;
		e.dataTransfer.effectAllowed = "move";
		/* After the browser took its picture of the row. */
		setTimeout(() => dragged && (root.dataset.sideDrag = "1"), 0);
	});
	d.addEventListener("dragover", (e) => {
		if (!dragged) return;
		const target = at(e, "[data-side-target]");
		unmark();
		if (!command(target)) return;
		e.preventDefault();
		target.classList.add("ui-drop");
	});
	d.addEventListener("drop", (e) => {
		if (!dragged) return;
		const item = command(at(e, "[data-side-target]"));
		if (!item) return;
		e.preventDefault();
		item.click();
		stop();
	});
	d.addEventListener("dragend", stop);

	/* The row is moved, never the page, which scrollIntoView could do. */
	const reveal = () => {
		for (const on of d.querySelectorAll(".ui-placenav ul [aria-current], .cn-tabs > [aria-current]")) {
			const row = on.closest("ul, .cn-tabs");
			if (row.scrollWidth <= row.clientWidth) continue;
			const a = on.getBoundingClientRect(), b = row.getBoundingClientRect();
			if (a.left < b.left || a.right > b.right) row.scrollLeft += a.left - b.left - (b.width - a.width) / 2;
		}
	};
	if (d.readyState === "loading") d.addEventListener("DOMContentLoaded", reveal);
	else reveal();
	addEventListener("podkit:swap", reveal);

	setInterval(() => d.querySelector("[data-side-tick]")?.dispatchEvent(new CustomEvent("side-tick")), 20000);

	d.addEventListener("click", (e) => {
		const side = at(e, "#side");
		if (side?.matches(":popover-open") && at(e, "a[href]")) side.hidePopover();
	});
})();
