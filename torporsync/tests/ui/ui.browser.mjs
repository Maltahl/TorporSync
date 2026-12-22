// TorporSync window in headless Chromium (global playwright-core, never in a package file). Opt-in: TS_UI_BROWSER=1.
// Starts `target/debug/torporsync ui --no-browser` against a tiny mock site and a fake WoW folder, then for every screen at 1280 and
// 360 px: no console errors, no horizontal scroll at 360, every interactive element reachable by Tab with a visible focus outline,
// rendered text contrast >= 4.5:1. Flows: pick a folder, a bad path, link (cancelled, then with a busy site), Sync now, log filter, a pause switch, linked again.
// Screenshots go to $EVIDENCE_DIR (default ~/.cache/claude-tmp/ui-shots/4.26-tsui).
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { spawn, execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, writeFileSync, existsSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";
import { homedir } from "node:os";
import { createRequire } from "node:module";
import zlib from "node:zlib";

const ROOT = new URL("../../", import.meta.url).pathname;
const BIN = process.env.TORPORSYNC_BIN ?? join(ROOT, `target/debug/torporsync${process.platform === "win32" ? ".exe" : ""}`);
const OUT = process.env.EVIDENCE_DIR ?? join(homedir(), ".cache/claude-tmp/ui-shots/4.26-tsui");
const CHROME = process.env.CHROME_PATH ?? ["/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome"].find(existsSync);
function playwright() {
  for (const from of [import.meta.url, (() => { try { return join(execFileSync("npm", ["root", "-g"], { encoding: "utf8", timeout: 10000 }).trim(), "x.js"); } catch { return null; } })()]) {
    try { if (from) return createRequire(from)("playwright-core"); } catch { /* next */ }
  }
  return null;
}
const PW = process.env.TS_UI_BROWSER === "1" ? playwright() : null;
const SCREENS = ["status", "folder", "account", "privacy", "chars", "log", "updates"];

// a stored (uncompressed) zip with one entry: enough for the guild addon download
function zip(name, text) {
  const n = Buffer.from(name), d = Buffer.from(text), crc = zlib.crc32(d);
  const lh = Buffer.alloc(30); lh.writeUInt32LE(0x04034b50, 0); lh.writeUInt16LE(20, 4); lh.writeUInt32LE(crc, 14); lh.writeUInt32LE(d.length, 18); lh.writeUInt32LE(d.length, 22); lh.writeUInt16LE(n.length, 26);
  const cd = Buffer.alloc(46); cd.writeUInt32LE(0x02014b50, 0); cd.writeUInt16LE(20, 4); cd.writeUInt16LE(20, 6); cd.writeUInt32LE(crc, 16); cd.writeUInt32LE(d.length, 20); cd.writeUInt32LE(d.length, 24); cd.writeUInt16LE(n.length, 28);
  const off = lh.length + n.length + d.length, cdl = cd.length + n.length;
  const end = Buffer.alloc(22); end.writeUInt32LE(0x06054b50, 0); end.writeUInt16LE(1, 8); end.writeUInt16LE(1, 10); end.writeUInt32LE(cdl, 12); end.writeUInt32LE(off, 16);
  return Buffer.concat([lh, n, d, cd, n, end]);
}

function mockSite() {
  const polls = []; // when the page asked "linked yet?"
  const srv = createServer((req, res) => {
    const send = (code, body, type = "application/json") => { res.writeHead(code, { "content-type": type }); res.end(body); };
    req.resume();
    req.on("end", () => {
      const u = req.url.split("?")[0];
      if (u === "/api/sync/link/start") return send(200, JSON.stringify({ code: "AB-CD", poll: "pp", expiresIn: 600 }));
      if (u === "/api/sync/link/poll") return polls.push(Date.now()) < 2 ? send(429, JSON.stringify({ error: "rate_limited", message: "Too many writes: wait a minute" })) : send(200, JSON.stringify({ token: "tsy_browsertoken1234" }));
      if (u === "/api/addon/guild/version") return send(200, JSON.stringify({ build: "b1", version: "4.26.0" }));
      if (u === "/api/addon/guild.zip") return send(200, zip("TorporSim_Guild/TorporSim_Guild.toc", "## Title: g\n"), "application/zip");
      if (u === "/api/import") return send(200, "{}");
      if (u === "/api/sync/torporsync/latest") return send(200, JSON.stringify({ version: null }));
      return send(404, "{}");
    });
  });
  return new Promise((ok) => srv.listen(0, "127.0.0.1", () => ok({ srv, polls, base: `http://127.0.0.1:${srv.address().port}` })));
}

function fakeWow(root, flavourParent) {
  const f = join(flavourParent, "World of Warcraft", "_forever_");
  mkdirSync(join(f, "Interface/AddOns"), { recursive: true });
  mkdirSync(join(f, "WTF/Account/ACC1/SavedVariables"), { recursive: true });
  writeFileSync(join(f, "WTF/Account/ACC1/SavedVariables/TorporSim.lua"),
    `TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true, ["net"] = false } }, ["chars"] = { ["Maltahl-Blackwater"] = { ["charJson"] = "{\\"name\\":\\"Maltahl\\"}" } } }\n`);
  return f;
}

// contrast of every visible text element against its effective background, in the page
const CONTRAST = () => {
  const parse = (c) => { const m = c.match(/rgba?\(([^)]+)\)/); if (!m) return null; const [r, g, b, a = 1] = m[1].split(/[ ,/]+/).filter(Boolean).map(Number); return { r, g, b, a }; };
  const lum = ({ r, g, b }) => { const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }; return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b); };
  const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); };
  const bgs = (el) => {
    for (let e = el; e; e = e.parentElement) {
      const cs = getComputedStyle(e);
      if (cs.backgroundImage && cs.backgroundImage.includes("gradient")) return [...cs.backgroundImage.matchAll(/rgba?\([^)]+\)/g)].map((m) => parse(m[0]));
      const c = parse(cs.backgroundColor);
      if (c && c.a > 0.5) return [c];
    }
    return [{ r: 13, g: 14, b: 18, a: 1 }];
  };
  const bad = [];
  for (const el of document.body.querySelectorAll("*")) {
    if (!el.childNodes || ![...el.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim())) continue;
    const cs = getComputedStyle(el);
    if (cs.visibility === "hidden" || cs.display === "none" || el.disabled || el.closest("[disabled],.skip,noscript") || !el.getClientRects().length) continue;
    const fg = parse(cs.color);
    const worst = Math.min(...bgs(el).map((b) => ratio(fg, b)));
    if (worst < 4.5) bad.push(`${el.tagName.toLowerCase()}.${el.className} "${el.textContent.trim().slice(0, 30)}" ${worst.toFixed(2)}`);
  }
  return bad;
};

test("torporsync window in chromium", { skip: !PW || !CHROME || !existsSync(BIN) ? "set TS_UI_BROWSER=1 with playwright-core, Chromium and a built target/debug/torporsync" : false, timeout: 300000 }, async () => {
  mkdirSync(OUT, { recursive: true });
  const root = join(homedir(), ".cache/claude-tmp"); // scratch lives under the home cache, never /tmp
  mkdirSync(root, { recursive: true });
  const tmp = mkdtempSync(join(root, "tsui-"));
  const home = join(tmp, "home");
  mkdirSync(home, { recursive: true });
  const wowA = fakeWow(tmp, join(tmp, "wp/drive_c/Program Files (x86)")), wowB = fakeWow(tmp, join(home, ".wine/drive_c/Program Files"));
  const { srv, polls, base } = await mockSite();
  const env = { ...process.env, HOME: home, XDG_DATA_HOME: join(home, ".local/share"), XDG_CONFIG_HOME: join(home, ".config"), WINEPREFIX: join(tmp, "wp"),
    TORPORSYNC_HOME: join(tmp, "ts"), TORPORSYNC_API: base, TORPORSYNC_NO_KEYRING: "1", PATH: process.env.PATH };
  const child = spawn(BIN, ["ui", "--no-browser"], { env, stdio: ["ignore", "pipe", "pipe"] });
  const url = await new Promise((ok, no) => {
    let buf = "";
    child.stdout.on("data", (d) => { buf += d; const m = buf.match(/^UI (\S+)$/m); if (m) ok(m[1]); });
    child.on("exit", (c) => no(new Error("torporsync exited " + c + " " + buf)));
    setTimeout(() => no(new Error("no UI line: " + buf)), 15000);
  });
  const browser = await PW.chromium.launch({ executablePath: CHROME, args: ["--no-sandbox"] });
  const problems = [];
  try {
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
    const page = await ctx.newPage();
    page.on("console", (m) => { if (m.type() === "error") problems.push("console: " + m.text()); });
    page.on("pageerror", (e) => problems.push("pageerror: " + e.message));
    await page.goto(url);
    await page.waitForSelector("#nav a");
    assert.equal(new URL(page.url()).pathname, "/", "the launch code redirected to the page");
    // the launch URL cannot be used a second time
    const again = await ctx.request.get(url, { maxRedirects: 0 });
    assert.equal(again.status(), 401);

    async function audit(screen, size) {
      await page.setViewportSize({ width: size, height: 900 });
      await page.evaluate((s) => { location.hash = "#/" + s; }, screen);
      await page.waitForFunction((s) => document.querySelector("#nav a[aria-current=page]")?.getAttribute("href") === "#/" + s && !document.querySelector("#main > .muted:only-child"), screen);
      await page.waitForTimeout(250);
      if (size <= 400) {
        const over = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
        if (over > 0) problems.push(`${screen}@${size}: horizontal scroll by ${over}px`);
      }
      const bad = await page.evaluate(CONTRAST);
      if (bad.length) problems.push(`${screen}@${size}: contrast ${bad.join("; ")}`);
      // Tab reaches every visible interactive element, each with a visible focus outline
      const wanted = await page.evaluate(() => {
        const sel = "a[href],button,input,select,textarea,summary,[tabindex]:not([tabindex='-1'])";
        const els = [...document.querySelectorAll(sel)].filter((e) => !e.disabled && !e.closest("[hidden]") && !(e.tagName !== "SUMMARY" && e.closest("details:not([open])")) && !(e.type === "radio" && e.name && !e.checked && [...document.getElementsByName(e.name)].some((r) => r.checked)) && e.getClientRects().length && getComputedStyle(e).visibility !== "hidden" && !e.classList.contains("skip") && e.id !== "main");
        els.forEach((e, i) => e.setAttribute("data-tab", String(i)));
        return els.length;
      });
      await page.evaluate(() => { document.activeElement?.blur(); window.scrollTo(0, 0); });
      const reached = new Set();
      for (let i = 0; i < wanted + 12; i++) {
        await page.keyboard.press("Tab");
        const r = await page.evaluate(() => { const e = document.activeElement; if (!e) return null; const cs = getComputedStyle(e); return { t: e.getAttribute("data-tab"), outline: cs.outlineStyle !== "none" && parseFloat(cs.outlineWidth) >= 2, desc: e.tagName + "." + e.className + " " + (e.textContent || "").trim().slice(0, 20) }; });
        if (r?.t != null) { reached.add(r.t); if (!r.outline) problems.push(`${screen}@${size}: no focus outline on ${r.desc}`); }
      }
      if (reached.size < wanted) problems.push(`${screen}@${size}: Tab reached ${reached.size} of ${wanted} controls`);
      await page.evaluate(() => window.scrollTo(0, 0));
      await page.screenshot({ path: join(OUT, `${screen}-${size}.png`), fullPage: true });
    }

    // ---- flows (first run: nothing chosen, two folders found)
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.evaluate(() => { location.hash = "#/status"; });
    await page.waitForSelector(".steps");
    assert.match(await page.textContent("main"), /Getting started/);
    assert.match(await page.textContent("#sync"), /Sync now/);
    assert.equal(await page.isDisabled("#sync"), true, "no folder and no link yet");
    await page.evaluate(() => { location.hash = "#/folder"; });
    await page.waitForSelector(".cand");
    assert.equal(await page.locator(".cand").count(), 2, "wine prefix + ~/.wine");
    await page.fill("#wowpath", "/no/such/folder");
    await page.click("text=Check");
    await page.waitForSelector("text=That folder does not exist.");
    assert.equal(await page.isDisabled("text=Save this folder"), true, "Save stays off on an error");
    await page.locator(".cand input").first().check();
    await page.click("text=Use this folder");
    await page.waitForSelector("#toast.on");
    assert.match(await page.textContent("#toast"), /Saved/);
    await page.screenshot({ path: join(OUT, "flow-folder-saved.png") });
    // browse
    await page.click("text=Browse for a folder");
    await page.waitForSelector("#browser .dirs");
    await page.keyboard.press("Escape");
    assert.equal(await page.isHidden("#browser"), true, "Esc closes the folder browser");

    // link, cancelled: the Account page opened again does not go on with it
    const go = (s) => page.evaluate((h) => { location.hash = "#/" + h; }, s);
    await go("account");
    await page.click("text=Link this computer");
    await page.waitForSelector("text=Waiting for you to press Confirm");
    await page.click("text=Cancel");
    await go("status");
    await page.waitForSelector(".steps");
    await go("account");
    await page.waitForSelector("text=Link this computer");
    await page.waitForTimeout(500);
    assert.ok(!/Waiting for you/.test(await page.textContent("main")), "Cancel stopped it");
    assert.equal(polls.length, 0);
    // link: the site is busy on the 1st poll and says yes on the 2nd (the page polls every 4 s)
    await page.click("text=Link this computer");
    await page.waitForSelector("text=Still waiting", { timeout: 15000 });
    assert.match(await page.textContent("main"), /Waiting for you to press Confirm.*Still waiting, TorporSync asks again in a moment\. Last try: HTTP 429: Too many writes: wait a minute/s);
    await page.screenshot({ path: join(OUT, "flow-link-busy.png") });
    await page.waitForSelector("text=Token", { timeout: 15000 });
    assert.ok(polls[1] - polls[0] > 3500, `${polls[1] - polls[0]} ms between two polls`);
    assert.match(await page.textContent("main"), /\.\.\.1234/);
    assert.ok(!(await page.content()).includes("tsy_browsertoken1234"), "the token never reaches the page");

    // Sync now: busy, then the new "Last upload"
    await page.evaluate(() => { location.hash = "#/status"; });
    await page.waitForSelector(".state");
    await page.click("#sync");
    await page.waitForFunction(() => /Last upload/.test(document.querySelector("main")?.textContent || "") && /\d+ sent/.test(document.querySelector("main")?.textContent || ""), null, { timeout: 30000 });
    await page.waitForFunction(() => document.querySelector("#sync").textContent === "Sync now"); // then the page is drawn once more: not while the log filter below is typed
    await page.screenshot({ path: join(OUT, "flow-sync-done.png") });

    // log filter
    await page.evaluate(() => { location.hash = "#/log"; });
    await page.waitForSelector(".well");
    await page.waitForFunction(() => /linked/.test(document.querySelector(".well")?.textContent || ""), null, { timeout: 10000 });
    await page.fill("#q", "no-such-line-zz");
    await page.waitForFunction(() => document.querySelector(".well").textContent === "Nothing logged yet.", null, { timeout: 10000 });
    await page.fill("#q", "linked");
    await page.waitForFunction(() => /linked/.test(document.querySelector(".well")?.textContent || ""), null, { timeout: 10000 });
    await page.evaluate(() => dispatchEvent(new HashChangeEvent("hashchange"))); // drawn again, as at the end of Sync now
    await page.waitForFunction(() => /linked/.test(document.querySelector(".well")?.textContent || ""), null, { timeout: 10000 });
    assert.deepEqual(await page.evaluate(() => [document.querySelector("#q").value, document.activeElement?.id]), ["linked", "q"], "the filter stays, and the cursor in it");

    // a pause switch is saved
    await page.evaluate(() => { location.hash = "#/privacy"; });
    await page.waitForSelector("[role=switch]");
    await page.locator("[role=switch]").first().check();
    await page.waitForSelector("#toast.on:has-text('paused here')"); // not an older message that is still up
    const cfg = JSON.parse(readFileSync(join(tmp, "ts/config/config.json"), "utf8"));
    assert.deepEqual(cfg.upload_veto, ["prices"]);
    assert.ok(wowA && wowB);

    // linked again while it syncs with the old link: the page the player is on says what to do, not that all is well
    await go("account");
    page.once("dialog", (d) => d.accept());
    await page.click("text=Unlink");
    await page.click("text=Link this computer");
    await page.waitForSelector("text=Token", { timeout: 15000 });
    assert.match(await page.textContent("main"), /Restart TorporSync.*Close TorporSync and open it again/s);
    assert.ok(!/Your character goes up/.test(await page.textContent("main")));

    // ---- every screen at both widths
    for (const size of [1280, 360]) for (const s of SCREENS) await audit(s, size);
  } finally {
    await browser.close();
    child.kill();
    srv.close();
    rmSync(tmp, { recursive: true, force: true });
  }
  assert.deepEqual(problems, []);
});
