// The dashboard's main hand-written script: preferences, theme, the action menu, and keyboard
// shortcuts. editor.js sets up the spec editor; everything else is Datastar attributes on
// server-rendered HTML.

// Preferences live in localStorage (per origin); the page's signals start from them.
window.torcPrefs = (() => {
  try {
    return JSON.parse(localStorage.getItem("torc-dash-prefs")) || {};
  } catch {
    return {};
  }
})();

window.torcSave = (prefs) => {
  try {
    localStorage.setItem("torc-dash-prefs", JSON.stringify(prefs));
  } catch {
    // Preferences are a convenience; ignore storage failures.
  }
};

window.torcTheme = (theme, palette) => {
  const d = document.documentElement.dataset;
  if (!theme || theme === "system") delete d.theme;
  else d.theme = theme;
  if (!palette || palette === "default") delete d.palette;
  else d.palette = palette;
};
torcTheme(torcPrefs.theme, torcPrefs.palette);

// The dashboard token (required on TCP) arrives once as `?token=` in the URL torc-dash prints. It
// is kept in localStorage, which is per origin (host and port), so other servers on localhost never
// see it (a cookie would be sent to every port), and sent with every request to torc-dash.
const TOKEN_KEY = "torc-dash-token";
const token = (() => {
  const url = new URL(location.href);
  const fromUrl = url.searchParams.get("token");
  if (fromUrl === null) {
    try {
      return localStorage.getItem(TOKEN_KEY) || "";
    } catch {
      return "";
    }
  }
  try {
    localStorage.setItem(TOKEN_KEY, fromUrl);
    // Saved, so drop it from the address bar (and from history and screenshots).
    url.searchParams.delete("token");
    history.replaceState(history.state, "", url);
  } catch {
    // No storage: keep it in the URL so a reload still works.
  }
  return fromUrl;
})();

// Feedback while torc-dash works, so every click answers at once even over an SSH tunnel:
// - A thin bar at the top for any request slower than BUSY_MS, except background ones (timed
//   refreshes, polls, and the checks that run as you type).
// - A dimmed backdrop with a spinner for a request that opens a dialog (MODAL_ROUTES, the
//   dialog URLs of the ui/ modules), replaced by the dialog when it arrives.
// Both end when the response starts: plain answers arrive whole, and streams start at once.
const BUSY_MS = 120;
const MODAL_ROUTES =
  /^\/ui\/(job\/\d+$|file$|create\/open$|workflows\/import$|wf\/\d+\/(plan|recover|sync|schedule|export|edit)$|details\/(job\/\d+\/edit|def\/|slurm-logs\/)|debug\/correct\/confirm$|editor\/(dialog|templates)$)/;
const QUIET = /^\/ui\/(meta|events\/|chat\/live|editor\/(lint|complete|hover|check)|create\/(detect|render))/;
const bar = Object.assign(document.createElement("div"), { className: "busy-bar", popover: "manual" });
let busy = 0;

/** Show the progress bar (and, for `modal`, a placeholder dialog) until `done` is called. */
const pending = (modal) => {
  let shown = false;
  const timer = setTimeout(() => {
    shown = true;
    if (++busy === 1) {
      document.body.append(bar);
      bar.showPopover();
    }
    const slot = document.getElementById("modals");
    if (modal && slot && !slot.childElementCount) {
      const d = Object.assign(document.createElement("dialog"), { className: "modal-wait" });
      d.innerHTML = '<span class="spinner"></span>';
      d.addEventListener("close", () => d.remove());
      slot.append(d);
      d.showModal();
    }
  }, BUSY_MS);
  return () => {
    clearTimeout(timer);
    if (shown && --busy === 0) bar.remove();
  };
};

/** Drop a placeholder dialog the response didn't replace (it answered with only a toast). */
const dropWait = () => setTimeout(() => document.querySelector("#modals > .modal-wait")?.remove(), 100);

// Datastar requests go through fetch: add the token to same-origin ones, and explain a refusal.
const nativeFetch = window.fetch.bind(window);
window.fetch = async (input, init = {}) => {
  const url = new URL(input instanceof Request ? input.url : input, location.href);
  if (url.origin !== location.origin) return nativeFetch(input, init);
  const headers = new Headers(init.headers || (input instanceof Request ? input.headers : undefined));
  if (token) headers.set("X-Torc-Dash-Token", token);
  const method = (init.method || (input instanceof Request ? input.method : "GET")).toUpperCase();
  const quiet = url.searchParams.has("auto") || QUIET.test(url.pathname);
  const modal = method === "GET" && MODAL_ROUTES.test(url.pathname) && !url.searchParams.has("part");
  const done = quiet ? () => {} : pending(modal);
  let response;
  try {
    response = await nativeFetch(input, { ...init, headers });
  } finally {
    done();
  }
  if (modal) response.clone().text().then(dropWait, dropWait);
  if (response.status === 401 && url.pathname === "/ui/tab") {
    const content = document.getElementById("content");
    if (content) {
      content.innerHTML =
        '<div class="empty"><h3>Missing or wrong dashboard token</h3><p>Open the dashboard with ' +
        "the URL torc-dash printed at startup (it ends in ?token=...).</p></div>";
    }
  }
  return response;
};

/** `path` with the token as a query parameter, for navigations, which cannot send headers. */
const withToken = (path) =>
  token ? `${path}${path.includes("?") ? "&" : "?"}token=${encodeURIComponent(token)}` : path;

/** Tab named in the URL hash (#/details). */
window.torcTab = () => location.hash.replace(/^#\/?/, "").split(/[/?]/)[0] || "workflows";

// Action menus: a trigger calls torcAnchor(el) and fetches the items into #menu; the response
// runs torcMenu() to open it under the trigger (in the top layer, so tables can't clip it).
let anchor = null;
window.torcAnchor = (el) => (anchor = el.getBoundingClientRect());
window.torcMenu = () => {
  const m = document.getElementById("menu");
  if (!anchor || !m) return;
  m.style.right = `${innerWidth - anchor.right}px`;
  const below = innerHeight - anchor.bottom > 340;
  m.style.top = below ? `${anchor.bottom + 4}px` : "auto";
  m.style.bottom = below ? "auto" : `${innerHeight - anchor.top + 4}px`;
  m.showPopover();
};

/** Ask the server to save a file: navigates to a download URL. */
window.torcDownload = (url) => {
  const a = document.createElement("a");
  // A unique URL per download: the desktop app tracks downloads by URL.
  a.href = withToken(`${url}${url.includes("?") ? "&" : "?"}_=${Math.random().toString(36).slice(2)}`);
  a.download = "";
  document.body.append(a);
  a.click();
  a.remove();
};

// The spec editor (CodeMirror, about 140 KB gzipped) loads on first use of the editor tab. The
// tab's markup calls these; they do nothing until it has loaded.
let editor = null;
window.torcEditor = {
  mount: (el) => import("/static/ui/editor.js").then((m) => (editor = m.mount(el))),
  sync: (text, format, readOnly) => editor?.sync(text, format, readOnly),
  select: (from, to) => editor?.select(from, to),
  cursor: () => editor?.cursor() ?? 0,
};

/** Copy `text` to the clipboard and say so on the button `el` for a moment. */
window.torcCopy = (el, text) => {
  const label = el.textContent;
  const say = (msg) => {
    el.textContent = msg;
    setTimeout(() => (el.textContent = label), 1500);
  };
  navigator.clipboard.writeText(text ?? "").then(() => say("Copied"), () => say("Copy failed"));
};

/** Keep `el` scrolled to the bottom as content arrives, unless the user scrolled up. Set
 * `el._stick = true` to follow again. */
window.torcFollow = (el) => {
  el._stick = true;
  el.scrollTop = el.scrollHeight;
  el.addEventListener("scroll", () => {
    el._stick = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
  });
  new MutationObserver(() => el._stick && (el.scrollTop = el.scrollHeight)).observe(el, {
    childList: true,
    subtree: true,
    characterData: true,
  });
};

/** Grow a text area with its content, up to `max` pixels. */
window.torcAutosize = (el, max = 200) => {
  el.style.height = "auto";
  el.style.height = `${Math.min(el.scrollHeight, max)}px`;
};

/** Hand files dropped on a drop zone to the file input `inputId` (as if chosen). */
window.torcDrop = (evt, el, inputId) => {
  evt.preventDefault();
  el.classList.remove("dragging");
  const input = document.getElementById(inputId);
  input.files = evt.dataTransfer.files;
  input.dispatchEvent(new Event("change"));
};

// Dependency graph pan and zoom (dag.rs). `v` is the `$_dag` signal ({x, y, s}); the graph's
// transform is bound to it, so changing it moves the graph.
const zoomAt = (v, px, py, factor) => {
  const s = Math.min(3, Math.max(0.001, v.s * factor));
  v.x = px - ((px - v.x) * s) / v.s;
  v.y = py - ((py - v.y) * s) / v.s;
  v.s = s;
};
window.torcDag = {
  /** Fit a `w` x `h` graph into the svg `svg`. */
  fit(svg, v, w, h) {
    const r = svg.getBoundingClientRect();
    const s = Math.max(0.001, Math.min(1.2, (r.width - 48) / w, (r.height - 48) / h));
    v.s = s;
    v.x = (r.width - w * s) / 2;
    v.y = (r.height - h * s) / 2;
  },
  /** Zoom by `factor` around the center of the view. */
  zoom(v, factor) {
    const r = document.getElementById("dag-svg").getBoundingClientRect();
    zoomAt(v, r.width / 2, r.height / 2, factor);
  },
  wheel(evt, el, v) {
    const r = el.getBoundingClientRect();
    zoomAt(v, evt.clientX - r.left, evt.clientY - r.top, Math.exp(-evt.deltaY * 0.002));
  },
  down(evt, el, v) {
    el._d = { x: evt.clientX - v.x, y: evt.clientY - v.y, cx: evt.clientX, cy: evt.clientY };
    el._m = false;
  },
  /** Drag to pan; a move under 5 px still counts as a click. */
  move(evt, el, v) {
    const d = el._d;
    if (!d) return;
    el._m ||= Math.abs(evt.clientX - d.cx) + Math.abs(evt.clientY - d.cy) > 4;
    if (!el._m) return;
    if (!el.hasPointerCapture(evt.pointerId)) el.setPointerCapture(evt.pointerId);
    v.x = evt.clientX - d.x;
    v.y = evt.clientY - d.y;
  },
  /** The `data-href` of the node clicked, unless the pointer was dragging. */
  target(evt, el) {
    return el._m ? null : evt.target.closest("[data-href]")?.dataset.href;
  },
};

// Chart hover (resources::chart): the point nearest the pointer's x in each series of the panel
// (or the bar under it), highlighted and listed in one tooltip that follows the pointer.
const tip = document.createElement("div");
tip.className = "chart-tip";
let lit = [];
addEventListener("pointermove", (e) => {
  lit.forEach((el) => el.classList.remove("hot"));
  lit = [];
  const svg = e.target.closest?.(".chart-panel");
  if (svg && e.target.matches(".bar")) lit = [e.target];
  else if (svg) {
    const x = new DOMPoint(e.clientX, e.clientY).matrixTransform(svg.getScreenCTM().inverse()).x;
    for (const g of svg.querySelectorAll("g.series")) {
      let best = null;
      for (const c of g.querySelectorAll("circle.pt")) {
        if (!best || Math.abs(c.cx.baseVal.value - x) < Math.abs(best.cx.baseVal.value - x)) best = c;
      }
      if (best) lit.push(best);
    }
  }
  if (!lit.length) return tip.remove();
  lit.forEach((el) => el.classList.add("hot"));
  const head = document.createElement("b");
  head.textContent = lit[0].dataset.x;
  tip.replaceChildren(head, ...lit.map((el) => {
    const row = document.createElement("div");
    row.style.setProperty("--c", getComputedStyle(el).getPropertyValue("--c"));
    row.textContent = el.dataset.tip;
    return row;
  }));
  document.body.append(tip);
  const flip = e.clientX + 16 + tip.offsetWidth > innerWidth;
  tip.style.left = `${flip ? e.clientX - 16 - tip.offsetWidth : e.clientX + 16}px`;
  tip.style.top = `${Math.min(e.clientY + 12, innerHeight - tip.offsetHeight - 8)}px`;
});

const KEYS = { 1: "workflows", 2: "details", 3: "dag", 4: "events", 5: "debugging", 6: "resources", e: "editor", 7: "chat", 8: "config", g: "dag" };
const fire = (name) => document.body.dispatchEvent(new CustomEvent(name));

addEventListener("keydown", (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return;
  const t = e.target;
  // Esc leaves a text field so the single-key shortcuts work again (dialogs handle their own).
  if (e.key === "Escape" && t.matches("input, textarea, select") && !t.closest("dialog[open]")) {
    t.blur();
    return;
  }
  if (t.closest("input, textarea, select, [contenteditable], dialog[open]")) return;
  if (KEYS[e.key]) location.hash = `/${KEYS[e.key]}`;
  else if (e.key === "Backspace" && torcTab() === "dag") history.back();
  else if (e.key === "r") fire("torc-refresh");
  else if (e.key === "t") fire("torc-theme");
  else if (e.key === "n") fire("torc-create");
  else if (e.key === "?") document.getElementById("shortcuts").showModal();
  else if (e.key === "/") document.querySelector("#content input.filter")?.focus();
  else return;
  e.preventDefault();
});
