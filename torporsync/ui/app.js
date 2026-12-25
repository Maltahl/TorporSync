// TorporSync window: vanilla ES module, no build step. Every string from the machine (paths, names, log lines, errors) goes in with
// textContent only (never innerHTML): they are untrusted. Talks only to this page's own origin.
const SCREENS = [["status", "Status"], ["folder", "Game folder"], ["account", "Account"], ["privacy", "Privacy"], ["chars", "Characters"], ["log", "Log"], ["updates", "Updates"]];
const $ = (s) => document.querySelector(s);
let csrf = "";
let timer = null;
let current = "";

function h(tag, props, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k === "class") e.className = v;
    else if (k === "text") e.textContent = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "checked" || k === "disabled" || k === "value") e[k] = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  for (const c of kids.flat()) if (c != null && c !== false) e.append(c.nodeType ? c : document.createTextNode(String(c)));
  return e;
}
const tag = (text, kind) => h("span", { class: "tag " + (kind || ""), text });

class Closed extends Error {} // nobody answers: the program is closed, this page is all that is left of it
async function api(method, path, body) {
  const opt = { method, headers: {}, credentials: "same-origin" };
  if (method !== "GET") { opt.headers["Content-Type"] = "application/json"; opt.headers["X-CSRF"] = csrf; opt.body = JSON.stringify(body || {}); }
  let r;
  try { r = await fetch(path, opt); } catch (e) { // closed, or only this request was cut (a network change does that to loopback too): ask once more
    await new Promise((ok) => setTimeout(ok, 1000));
    if (await fetch("/api/ping", { credentials: "same-origin" }).catch(() => null)) throw e;
    throw new Closed("TorporSync is closed");
  }
  let data = null;
  try { data = await r.json(); } catch { /* no body */ }
  if (r.status === 401) { showExpired(); throw new Error("Session ended"); }
  if (!r.ok && !(data && (data.busy || data.ok === false))) throw new Error((data && data.error) || "HTTP " + r.status);
  return { status: r.status, data };
}
const get = async (p) => (await api("GET", p)).data;

let toastTimer = 0;
function toast(msg, bad) {
  const t = $("#toast");
  t.textContent = msg;
  t.className = "toast on" + (bad ? " bad" : "");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.className = "toast"; }, 5000);
}
const fail = (e) => (e instanceof Closed ? showClosed() : toast(e.message || String(e), true));

function showExpired() {
  clearInterval(timer);
  $("#main").replaceChildren(h("div", { class: "card" }, h("h2", { text: "Session ended" }), h("p", { text: "Open TorporSync from its shortcut or run `torporsync ui`." })));
}

function showClosed() {
  clearInterval(timer);
  $("#sync").disabled = true;
  $("#sync").textContent = "Sync now";
  $("#main").replaceChildren(h("div", { class: "card rail bad" }, h("h2", { text: "TorporSync is closed" }),
    h("p", { text: "Nothing is sent or updated now. Start TorporSync again: it opens a new page, and you can close this one." })));
}

function ago(at) {
  if (!at) return "never";
  const s = Math.max(0, Math.floor(Date.now() / 1000 - at));
  if (s < 60) return "just now";
  if (s < 3600) return Math.floor(s / 60) + " min ago";
  if (s < 86400) return Math.floor(s / 3600) + " h ago";
  return Math.floor(s / 86400) + " d ago";
}
const abs = (at) => new Date(at * 1000).toLocaleString();
const when = (at) => at ? h("time", { class: "mono", title: abs(at), datetime: new Date(at * 1000).toISOString(), text: ago(at) }) : h("span", { class: "muted", text: "never" });
function dur(s) {
  if (s == null) return "when the game saves its files (/reload or logout)";
  if (s < 60) return "under a minute";
  return Math.round(s / 60) + " min";
}

// ---------------------------------------------------------------- shell

function renderNav() {
  const nav = $("#nav");
  nav.replaceChildren(...SCREENS.map(([id, label]) => h("a", { href: "#/" + id, "aria-current": id === current ? "page" : null, text: label })));
}

const views = { status: vStatus, folder: vFolder, account: vAccount, privacy: vPrivacy, chars: vChars, log: vLog, updates: vUpdates };

function route() {
  const id = (location.hash.match(/^#\/(\w+)/) || [])[1];
  current = views[id] ? id : "status";
  clearInterval(timer);
  timer = null;
  renderNav();
  document.title = "TorporSync - " + SCREENS.find((s) => s[0] === current)[1];
  const main = $("#main"), had = main.contains(document.activeElement) && document.activeElement.id; // the same page drawn again: the cursor stays in its box
  main.replaceChildren(h("p", { class: "muted", text: "Loading..." }));
  views[current](main).then(() => { if (had && document.activeElement === document.body) document.getElementById(had)?.focus(); }).catch(fail);
}

function poll(fn, ms) {
  timer = setInterval(() => { if (document.visibilityState === "visible") fn().catch((e) => { if (e instanceof Closed) showClosed(); }); }, ms);
}

// linked again while it runs: what syncs still has the old link, and the site refuses that one. Also on the Account page, where the player is then
const restart = (s) => s.restart_needed ? [h("div", { class: "card rail bad" }, h("p", { class: "state", text: "Restart TorporSync" }),
  h("p", { text: "You linked this computer again, or chose another game folder, while TorporSync was running. Close TorporSync and open it again: the new one counts from then on." }))] : [];

// ---------------------------------------------------------------- Status

async function vStatus(main) {
  const draw = async () => {
    const s = await get("/api/status");
    $("#ver").textContent = s.version;
    const hasWow = s.wow && s.wow.ok, errs = s.errors || [];
    const failed = (s.last_up && !s.last_up.ok) || (s.last_down && !s.last_down.ok);
    let state, kind;
    if (!hasWow) { state = s.wow ? "Paused - the game folder needs a look" : "Paused - no game folder yet"; kind = "gold"; }
    else if (!s.linked) { state = "Paused - this computer is not linked"; kind = "gold"; }
    else if (failed) { state = "Error - the last sync did not work"; kind = "bad"; }
    else if (s.running) { state = "Running"; kind = "good"; }
    else { state = "Paused - syncing has not started"; kind = "gold"; }
    const link = (to, text) => h("a", { href: "#/" + to, text });
    const step = (ok, label, to) => h("li", {}, tag(ok ? "Done" : "To do", ok ? "good" : "warn"), to && !ok ? link(to, label) : label);
    const kids = [];
    if (!hasWow || !s.linked || !s.running || !s.last_up) {
      kids.push(h("div", { class: "card" }, h("h3", { text: "Getting started" }), h("ol", { class: "steps" },
        step(hasWow, "Game folder", "folder"), step(s.linked, "Link this computer", "account"), step(s.running, "Running", null), step(!!s.last_up, "Start WoW (close it first if it is open), log in, then /reload or log out once", null))));
    }
    kids.push(...restart(s));
    kids.push(h("div", { class: "card rail " + kind },
      h("p", { class: "state", role: "status", "aria-live": "polite", text: state }),
      kind === "good" ? h("p", { class: "hint", text: "You can close this page, but leave TorporSync running while you play. On Windows that is the black window behind it." }) : null,
      h("dl", { class: "rows" },
        h("dt", { text: "Last upload" }), h("dd", {}, when(s.last_up && s.last_up.at), s.last_up ? " " : "", s.last_up ? (s.last_up.ok ? tag(s.last_up.n + " sent", "good") : tag("failed", "error")) : null),
        h("dt", { text: "Last download" }), h("dd", {}, when(s.last_down && s.last_down.at), s.last_down ? " " : "", s.last_down ? (s.last_down.ok ? tag("ok", "good") : tag("failed", "error")) : null),
        h("dt", { text: "Next upload check" }), h("dd", { text: dur(s.next_up_in) }),
        h("dt", { text: "Next guild check" }), h("dd", { text: s.next_down_in == null ? "not scheduled" : "in " + dur(s.next_down_in) }),
        h("dt", { text: "Guild build" }), h("dd", { class: "mono", text: s.guild_build || "none yet" }),
        h("dt", { text: "Voice" }), h("dd", { text: s.voice ? "set" : "not set" }),
        h("dt", { text: "Phone alerts" }), h("dd", { text: s.phone ? "set" : "not set" }))));
    if (!s.shortcut) {
      kids.push(h("div", { class: "card" }, h("p", { text: "Make a shortcut so you can open TorporSync like any other program." }),
        h("button", { class: "btn", type: "button", text: "Make a shortcut", onclick: () => api("POST", "/api/shortcut").then(() => { toast("Shortcut made."); draw(); }).catch(fail) })));
    }
    kids.push(h("div", { class: "card" }, h("h3", { text: "Latest errors" }),
      errs.length ? h("ul", { class: "list" }, [...errs].reverse().map((e) => h("li", {}, when(e.at), " ", e.msg))) : h("p", { class: "muted", text: "No errors since TorporSync started." })));
    main.replaceChildren(h("h2", { text: "Status" }), ...kids);
    syncButton(s);
  };
  await draw();
  poll(draw, 5000);
}

// ---------------------------------------------------------------- Game folder

async function vFolder(main) {
  const cands = await get("/api/wow/candidates");
  const status = await get("/api/status");
  let picked = status.wow ? status.wow.path : (cands[0] && cands[0].path) || "";
  const result = h("div", { "aria-live": "polite" });
  const save = h("button", { class: "btn primary", type: "button", disabled: true, text: "Save this folder" });
  const box = h("input", { type: "text", class: "mono", id: "wowpath", autocomplete: "off", spellcheck: "false", "aria-label": "Game folder path", value: picked });
  const probs = (list) => list.map((p) => tag(p.text, p.level === "error" ? "error" : p.level === "warn" ? "warn" : "info"));
  async function check() {
    const path = box.value.trim();
    save.disabled = true;
    if (!path) { result.replaceChildren(h("p", { class: "hint", text: "Type or paste a folder first." })); return; }
    try {
      const r = (await api("POST", "/api/wow/check", { path })).data;
      result.replaceChildren(h("p", { text: r.ok ? "This folder works." : "This folder cannot be used." }), h("div", {}, probs(r.problems)));
      save.disabled = !r.ok;
      picked = r.ok ? r.path : picked;
    } catch (e) { fail(e); }
  }
  save.addEventListener("click", async () => {
    try {
      const r = (await api("POST", "/api/wow", { path: box.value.trim() })).data;
      if (r.ok) { toast("Saved: " + r.path); box.value = r.path; } else toast("That folder cannot be used.", true);
      result.replaceChildren(h("div", {}, probs(r.problems)));
    } catch (e) { fail(e); }
  });
  const cards = cands.length ? cands.map((c, i) => h("label", { class: "cand" + (c.ok ? "" : " bad") },
    h("input", { type: "radio", name: "cand", value: c.path, checked: c.path === picked || (!status.wow && i === 0), onchange: () => { box.value = c.path; check(); } }),
    h("span", { class: "mono", text: c.path }), " ", tag(c.source, "muted"), c.torporsim ? tag("TorporSim " + c.torporsim, "gold") : null,
    h("div", {}, probs(c.problems)))) : [h("p", { class: "muted", text: "No World of Warcraft: Forever found on this computer. Type the folder below or browse for it." })];
  const useBtn = h("button", { class: "btn primary", type: "button", disabled: !cands.length, text: "Use this folder", onclick: () => { const r = document.querySelector("input[name=cand]:checked"); if (r) { box.value = r.value; check().then(() => { if (!save.disabled) save.click(); }); } } });
  const browser = h("div", { class: "browser", hidden: true, id: "browser" });
  const toggle = h("button", { class: "btn", type: "button", "aria-expanded": "false", "aria-controls": "browser", text: "Browse for a folder" });
  toggle.addEventListener("click", () => { if (browser.hidden) { browser.hidden = false; toggle.setAttribute("aria-expanded", "true"); browse(""); } else closeBrowser(); });
  function closeBrowser() { browser.hidden = true; toggle.setAttribute("aria-expanded", "false"); toggle.focus(); }
  async function browse(path) {
    let d;
    try { d = await get("/api/fs/list?path=" + encodeURIComponent(path)); } catch (e) { fail(e); return; }
    const parts = d.path.split(/[\\/]/).filter(Boolean);
    const sep = d.path.includes("\\") ? "\\" : "/";
    const crumbs = parts.map((p, i) => {
      const to = (sep === "/" ? "/" : "") + parts.slice(0, i + 1).join(sep) + (sep === "\\" && i === 0 ? "\\" : "");
      return h("button", { class: "btn", type: "button", text: p, onclick: () => browse(to) });
    });
    browser.replaceChildren(
      h("div", { class: "crumbs" }, d.roots.map((r) => h("button", { class: "btn", type: "button", text: r, onclick: () => browse(r) })), crumbs),
      h("div", { class: "actions" },
        h("button", { class: "btn", type: "button", disabled: !d.parent, text: "Up", onclick: () => browse(d.parent) }),
        h("button", { class: "btn primary", type: "button", text: "Select this folder", onclick: () => { box.value = d.path; closeBrowser(); check(); } }),
        h("button", { class: "btn", type: "button", text: "Close", onclick: closeBrowser })),
      h("p", { class: "mono hint", text: d.path }),
      h("ul", { class: "dirs", "aria-label": "Folders" }, d.dirs.length ? d.dirs.map((n) => h("li", {}, h("button", { type: "button", text: n, onclick: () => browse(d.path.replace(/[\\/]$/, "") + sep + n) }))) : [h("li", { class: "muted", text: "No folders in here." })]));
  }
  main.addEventListener("keydown", (e) => { if (e.key === "Escape" && !browser.hidden) closeBrowser(); });
  main.replaceChildren(h("h2", { text: "Game folder" }),
    h("div", { class: "card" }, h("h3", { text: "Found on this computer" }), h("div", { role: "radiogroup", "aria-label": "Detected installs" }, cards), h("div", { class: "actions" }, useBtn)),
    h("div", { class: "card" }, h("h3", { text: "Or choose one yourself" }),
      h("label", { class: "field", for: "wowpath", text: "Folder (the World of Warcraft folder or its _forever_ folder)" }),
      h("div", { class: "row" }, box, h("button", { class: "btn", type: "button", text: "Check", onclick: check })),
      h("div", { class: "actions" }, toggle, save), result, browser));
  box.addEventListener("keydown", (e) => { if (e.key === "Enter") check(); });
  if (box.value) check();
}

// ---------------------------------------------------------------- Account

async function vAccount(main) {
  const s = await get("/api/status");
  const out = h("div", { "aria-live": "polite" });
  let poller = null;
  const stop = () => { clearInterval(poller); poller = null; };
  const linkBtn = h("button", { class: "btn primary", type: "button", text: "Link this computer" });
  const wait = (r) => {
    linkBtn.hidden = true; // pressed again it would ask for another code
    const late = h("p", { class: "hint" }); // the site could not answer the last question
    const say = (msg) => { late.hidden = !msg; if (late.textContent !== msg) late.textContent = msg; };
    say(r.msg || "");
    out.replaceChildren(h("p", { text: "The guild site has opened in your browser. Check that it shows this code, then press Confirm link there:" }), h("p", { class: "linkcode mono", text: r.code }),
      h("p", { class: "hint" }, "Waiting for you to press Confirm on the site... If the page did not open, ", h("a", { href: r.url, target: "_blank", rel: "noopener noreferrer", text: "open it here" }), "."), late,
      h("button", { class: "btn", type: "button", text: "Cancel", onclick: () => { stop(); linkBtn.hidden = false; out.replaceChildren(); api("POST", "/api/link/cancel").catch(fail); } }));
    stop();
    let asking = false; // without a network one question takes up to 20 seconds
    poller = setInterval(async () => { // every 4 s: the site takes 30 writes a minute from this address, and the login in the browser needs some of them
      if (asking) return;
      asking = true;
      try {
        const p = await get("/api/link/poll");
        if (p.state === "waiting") return say(p.msg);
        stop();
        if (p.state === "linked") { toast("Linked."); route(); } else { linkBtn.hidden = false; out.replaceChildren(h("p", { text: p.msg || "Linking did not work." })); }
      } catch (e) { if (e instanceof Closed) { stop(); showClosed(); } else say("Still waiting, TorporSync asks again in a moment."); } finally { asking = false; }
    }, 4000);
    timer = poller;
  };
  linkBtn.addEventListener("click", async () => { try { wait((await api("POST", "/api/link/start")).data); } catch (e) { fail(e); } });
  const unlink = h("button", { class: "btn", type: "button", text: "Unlink", onclick: async () => {
    if (!confirm("Unlink this computer from your account?")) return;
    try { await api("POST", "/api/unlink"); toast("Unlinked."); route(); } catch (e) { fail(e); }
  } });
  const site = h("input", { type: "text", class: "mono", id: "site", "aria-label": "Site address", value: s.site, spellcheck: "false" });
  main.replaceChildren(h("h2", { text: "Account" }), ...restart(s),
    h("div", { class: "card rail " + (s.linked ? "good" : "gold") },
      h("p", { class: "state", text: s.linked ? "Linked" : "Not linked" }),
      s.linked ? h("dl", { class: "rows" }, h("dt", { text: "Account" }), h("dd", { text: s.account.name || "your aggro.torpor.dk account" }), h("dt", { text: "Token" }), h("dd", { class: "mono", text: s.account.token_hint })) : h("p", { text: "Linking lets TorporSync send your characters to your guild's site and fetch the guild addon." }),
      s.linked && !s.restart_needed ? h("p", { class: "hint" }, s.guild_build ? "The TorporSim addon is in your game and stays up to date. When you log out or type /reload, your character goes up and the guild site's news (raids, orders, auction prices) comes into the game." :
        "TorporSync is putting the TorporSim addon in your game now. Then start the game (close it first if it is open) and log in once. ", s.guild_build ? null : h("a", { href: "#/status", text: "Follow it on Status" })) : null,
      h("div", { class: "actions" }, s.linked ? unlink : linkBtn), out),
    h("details", { class: "card" }, h("summary", { text: "Advanced: site address" }),
      h("p", { class: "hint", text: "Changing the site unlinks this computer first." }),
      h("div", { class: "row" }, site, h("button", { class: "btn", type: "button", text: "Save site", onclick: async () => {
        try { await api("POST", "/api/site", { api: site.value }); toast("Site saved."); route(); } catch (e) { fail(e); }
      } }))));
  if (!s.linked) { const p = await get("/api/link/poll").catch(() => null); if (p && p.state === "waiting") wait(p); else if (p && p.state === "linked") route(); } // opened again while a link waits
}

// ---------------------------------------------------------------- Privacy

const TAGS = { true: ["Yes", "good"], false: ["No", "muted"], null: ["Never asked", "muted"] };
async function vPrivacy(main) {
  const c = await get("/api/consent");
  const label = (k) => c.labels[k] || k;
  const accs = c.accounts.length ? c.accounts.map((a) => h("div", { class: "card" }, h("h3", { text: a.label }),
    a.file_at ? h("p", { class: "hint" }, "Read from the game's saved settings, ", when(a.file_at), ".") : h("p", { class: "hint", text: "No saved settings yet: start the game once and log in." }),
    Object.keys(a.consent).length ? h("ul", { class: "list" }, Object.entries(a.consent).sort().map(([k, v]) => h("li", {}, tag(...TAGS[String(v)]), " ", label(k), c.labels[k] ? h("span", { class: "hint mono", text: "  " + k }) : null))) : h("p", { class: "muted", text: "No answers yet." }))) : [h("div", { class: "card" }, h("p", { class: "muted", text: "No WoW accounts found yet. Choose the game folder first." }))];
  const pauses = c.upload_kinds.map((k) => {
    const cb = h("input", { type: "checkbox", role: "switch", checked: !!c.veto[k], "aria-label": "Pause " + label(k) + " on this computer", onchange: async () => {
      try { await api("POST", "/api/veto", { kind: k, on: cb.checked }); toast(cb.checked ? label(k) + " paused here." : label(k) + " resumes."); } catch (e) { cb.checked = !cb.checked; fail(e); }
    } });
    return h("li", {}, h("label", { class: "switch" }, cb, h("span", {}, "Pause " + label(k), " ", h("span", { class: "hint mono", text: k }))));
  });
  main.replaceChildren(h("h2", { text: "Privacy" }),
    h("div", { class: "card" }, h("p", {}, "Your answers live in the game. ", h("strong", { text: "Change this in game: Settings > Privacy." }), " They are shown here read-only.")), ...accs,
    h("div", { class: "card" }, h("h3", { text: "Pause on this computer" }),
      h("p", { class: "hint", text: "A pause stops TorporSync uploading that kind from this computer. It never deletes what is already on the site. To delete what was shared, turn it off in game." }),
      h("ul", { class: "list" }, pauses)));
}

// ---------------------------------------------------------------- Characters

let charSort = "name";
async function vChars(main) {
  const rows = await get("/api/chars");
  const body = h("tbody");
  const draw = () => {
    const sorted = [...rows].sort(charSort === "name" ? (a, b) => a.name.localeCompare(b.name) : (a, b) => (b.last_at || 0) - (a.last_at || 0));
    body.replaceChildren(...sorted.map((r) => {
      const cb = h("input", { type: "checkbox", role: "switch", checked: !r.skip, "aria-label": "Upload " + r.name, onchange: async () => {
        try { await api("POST", "/api/chars/skip", { name: r.name, realm: r.realm, skip: !cb.checked }); r.skip = !cb.checked; } catch (e) { cb.checked = !cb.checked; fail(e); }
      } });
      return h("tr", {}, h("td", { text: r.name }), h("td", { text: r.realm }), h("td", { text: r.account_label }), h("td", {}, when(r.last_at)),
        h("td", {}, r.ok == null ? tag("no upload yet", "muted") : r.ok ? tag("ok", "good") : tag("failed", "error"), r.err ? h("div", { class: "hint", text: r.err }) : null),
        h("td", {}, h("label", { class: "switch" }, cb, h("span", { class: "hint", text: "Upload" }))));
    }));
  };
  draw();
  const sortBtns = [];
  const sortBtn = (id, text) => { const b = h("button", { type: "button", text, "aria-pressed": String(charSort === id), onclick: () => { charSort = id; draw(); markSort(); } }); sortBtns.push([id, text, b]); return b; };
  const markSort = () => sortBtns.forEach(([id, text, b]) => { b.setAttribute("aria-pressed", String(charSort === id)); b.textContent = text + (charSort === id ? (id === "name" ? " \u25B2" : " \u25BC") : ""); });
  main.replaceChildren(h("h2", { text: "Characters" }), rows.length ? h("div", { class: "card scroll" }, h("table", { class: "table" },
    h("thead", {}, h("tr", {}, h("th", {}, sortBtn("name", "Name")), h("th", { text: "Realm" }), h("th", { text: "WoW account" }), h("th", {}, sortBtn("last", "Last upload")), h("th", { text: "Result" }), h("th", { text: "Upload" }))), body))
    : h("div", { class: "card" }, h("p", { class: "muted", text: "No characters yet: log in to a character and /reload" })));
  markSort();
}

// ---------------------------------------------------------------- Log

let follow = true, logQ = ""; // the page is drawn again after Sync now: both stay as they were
async function vLog(main) {
  const filter = h("input", { type: "search", id: "q", "aria-label": "Filter the log", placeholder: "Filter", value: logQ });
  const well = h("div", { class: "well", tabindex: "0", role: "log", "aria-label": "TorporSync log" });
  let text = "";
  const draw = async () => {
    const q = logQ, d = await get("/api/log?lines=500&q=" + encodeURIComponent(q));
    if (q !== logQ) return; // an answer to what stood there before
    text = d.lines.map((l) => (l.at ? new Date(l.at * 1000).toLocaleTimeString() + " " : "") + l.msg).join("\n");
    well.textContent = text || "Nothing logged yet.";
    if (follow) well.scrollTop = well.scrollHeight;
  };
  const fol = h("input", { type: "checkbox", role: "switch", checked: follow, onchange: () => { follow = fol.checked; if (follow) well.scrollTop = well.scrollHeight; } });
  filter.addEventListener("input", () => { logQ = filter.value; draw().catch(fail); });
  main.replaceChildren(h("h2", { text: "Log" }), h("div", { class: "card" },
    h("div", { class: "row" }, filter, h("label", { class: "switch" }, fol, "Follow"),
      h("button", { class: "btn", type: "button", text: "Copy", onclick: async () => { try { await navigator.clipboard.writeText(text); toast("Copied (secrets are hidden)."); } catch { toast("Select the text and copy it yourself.", true); } } }),
      h("button", { class: "btn", type: "button", text: "Open log folder", onclick: () => api("POST", "/api/open", { target: "log" }).catch(fail) })),
    well));
  await draw();
  poll(draw, 5000);
}

// ---------------------------------------------------------------- Updates

async function vUpdates(main) {
  const u = await get("/api/update");
  const newest = !u.self.latest || u.self.latest === u.self.current;
  const selfBtn = h("button", { class: "btn primary", type: "button", disabled: !u.self.can_install, text: "Install update", onclick: async () => {
    selfBtn.disabled = true;
    try { await api("POST", "/api/update/self"); toast("Restarting TorporSync..."); setTimeout(() => location.reload(), 4000); } catch (e) { fail(e); selfBtn.disabled = false; }
  } });
  const guildBtn = h("button", { class: "btn", type: "button", text: "Update guild addon now", onclick: async () => {
    guildBtn.disabled = true;
    try { const r = (await api("POST", "/api/update/guild")).data; toast(r.installed ? "Guild addon updated." : "The guild addon is already up to date."); route(); } catch (e) { fail(e); guildBtn.disabled = false; }
  } });
  main.replaceChildren(h("h2", { text: "Updates" }),
    h("div", { class: "card" }, h("h3", { text: "TorporSync" }), h("dl", { class: "rows" },
      h("dt", { text: "Installed" }), h("dd", { class: "mono", text: u.self.current }), h("dt", { text: "Newest" }), h("dd", { class: "mono", text: u.self.latest || "unknown" })),
      u.self.notes_url && u.self.latest ? h("p", {}, h("a", { href: u.self.notes_url, target: "_blank", rel: "noopener noreferrer", text: "Release notes" })) : null,
      newest ? h("p", { class: "hint", text: u.self.latest ? "You have the newest version." : "The newest version is not known yet." })
        : u.self.can_install ? h("div", { class: "actions" }, selfBtn)
        : h("p", { class: "hint" }, "Update by hand: ", u.self.notes_url ? h("a", { href: u.self.notes_url, target: "_blank", rel: "noopener noreferrer", text: "download from the release notes" }) : "download the new version from the site", "."), u.self.err ? h("p", { class: "hint", text: u.self.err }) : null),
    h("div", { class: "card" }, h("h3", { text: "Guild addon" }), h("dl", { class: "rows" },
      h("dt", { text: "Installed build" }), h("dd", { class: "mono", text: u.guild.current || "none yet" }), h("dt", { text: "Newest build" }), h("dd", { class: "mono", text: u.guild.latest || "unknown" })),
      h("div", { class: "actions" }, guildBtn), u.guild.err ? h("p", { class: "hint", text: u.guild.err }) : null));
}

// ---------------------------------------------------------------- Sync now (top bar)

function syncButton(s) {
  const b = $("#sync");
  b.disabled = !!s.sync_busy || !(s.wow && s.wow.ok && s.linked);
  b.textContent = s.sync_busy ? "Syncing..." : "Sync now";
  b.title = b.disabled && !s.sync_busy ? "Choose the game folder and link this computer first" : "";
}

async function syncNow() {
  const b = $("#sync");
  b.disabled = true;
  b.textContent = "Syncing...";
  try {
    const r = await api("POST", "/api/sync-now");
    if (r.status === 409) toast("A sync is already running.");
    for (let i = 0; i < 120; i++) {
      await new Promise((ok) => setTimeout(ok, 1000));
      const s = await get("/api/status");
      syncButton(s);
      if (!s.sync_busy) break;
    }
    route(); // every screen shows data the sync changed (Characters: last upload, Log, Status)
  } catch (e) { fail(e); const s = await get("/api/status").catch(() => null); if (s) syncButton(s); }
}

async function boot() {
  $("#sync").addEventListener("click", syncNow);
  try {
    const s = await get("/api/session");
    csrf = s.csrf;
    $("#ver").textContent = s.version;
  } catch { return; }
  addEventListener("hashchange", route);
  route();
  const st = await get("/api/status").catch(() => null);
  if (st) syncButton(st);
}
boot();
