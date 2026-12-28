// Starts Chromium with the extension, a small https site and a stand-in for SkyMux's status page.
// Playwright can't be used here: it turns off loading pages ahead.
import { execFileSync, spawn } from "node:child_process";
import { createHash, createPublicKey } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const FOLDER = fileURLToPath(new URL("..", import.meta.url)).replace(/\/$/, "");
// Chromium names an unpacked extension after its folder: a hash, in the letters a to p.
const hash = createHash("sha256").update(FOLDER).digest("hex").slice(0, 32);
export const ID = `chrome-extension://${hash.replace(/./g, (digit) => String.fromCharCode(97 + parseInt(digit, 16)))}`;
export const SITE = "https://news.test";
export const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

export const chromePath = () =>
  [process.env.CHROME, "/opt/pw-browsers/chromium", "/usr/bin/chromium", "/usr/bin/chromium-browser"].find(
    (path) => path && existsSync(path),
  );

export async function until(check, what, ms = 15_000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const value = await check();
    if (value) return value;
    await sleep(100);
  }
  throw new Error(`Timed out waiting for ${what}`);
}

class Session {
  constructor(url) {
    this.waiting = new Map();
    this.next = 1;
    this.socket = new WebSocket(url);
    this.open = new Promise((done, fail) => ((this.socket.onopen = done), (this.socket.onerror = fail)));
    this.socket.onmessage = ({ data }) => {
      const { id, result } = JSON.parse(data);
      this.waiting.get(id)?.(result);
      this.waiting.delete(id);
    };
  }
  async send(method, params = {}) {
    await this.open;
    const id = this.next++;
    this.socket.send(JSON.stringify({ id, method, params }));
    return Promise.race([new Promise((done) => this.waiting.set(id, done)), sleep(3000)]);
  }
}

export async function start(pages) {
  const dir = mkdtempSync(join(tmpdir(), "read-ahead-"));
  const [key, cert] = [join(dir, "key.pem"), join(dir, "cert.pem")];
  execFileSync("openssl", ["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "2",
    "-subj", "/CN=news.test", "-addext", "subjectAltName=DNS:news.test", "-keyout", key, "-out", cert], { stdio: "ignore" });

  // Trusting this one key, unlike ignoring all certificate errors, leaves the browser's cache on.
  const publicKey = createPublicKey(readFileSync(cert)).export({ type: "spki", format: "der" });
  const trusted = createHash("sha256").update(publicKey).digest("base64");

  /** Every request the site got: { path, early, words, range }. `words`: only the page itself was loaded ahead. */
  const requests = [];
  const site = https.createServer({ key: readFileSync(key), cert: readFileSync(cert) }, async (request, reply) => {
    const { pathname } = new URL(request.url, SITE);
    const early = (request.headers["sec-purpose"] ?? "").includes("prerender");
    const words = request.headers["sec-purpose"] === "prefetch";
    if (pathname !== "/favicon.ico") requests.push({ path: request.url, early, words, range: request.headers.range });
    const page = pages[pathname];
    if (page?.serve) return page.serve(request, reply);
    skymux.bytes += (page?.body ?? page ?? "").length;
    if (page?.wait) await sleep(page.wait);
    const type = pathname.endsWith(".webm") ? "video/webm" : "text/html; charset=utf-8";
    reply.writeHead(page ? 200 : 404, { "content-type": type, ...page?.headers });
    reply.end(page?.body ?? page ?? "");
  });
  await new Promise((done) => site.listen(0, "127.0.0.1", done));

  const skymux = { on: true, bytes: 0, busy: false, rtt: 600, asked: [], more: {} };
  const status = http.createServer(async (request, reply) => {
    if (skymux.busy) skymux.bytes += 1e6;
    skymux.asked.push(request.url);
    if (skymux.late && skymux.asked.length % skymux.late === 0) await sleep(1500); // Longer than the extension waits.
    reply.writeHead(skymux.on ? 200 : 503, { "content-type": "application/json" });
    reply.end(JSON.stringify({ ok: true, bytes_rx: skymux.bytes, healthy_carriers: 1, avg_rtt_ms: skymux.rtt, ...skymux.more }));
  });
  await new Promise((done, fail) => status.once("error", fail).listen(0, "127.0.0.1", done));

  skymux.port = status.address().port;

  // A port of its own for each browser lets the tests run side by side.
  const rules = `MAP news.test:443 127.0.0.1:${site.address().port},MAP 127.0.0.1:19840 127.0.0.1:${status.address().port}`;
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !/_proxy$/i.test(name)));
  const preferences = { download: { default_directory: dir, prompt_for_download: false } };
  mkdirSync(join(dir, "profile", "Default"), { recursive: true });
  writeFileSync(join(dir, "profile", "Default", "Preferences"), JSON.stringify(preferences));
  const chrome = spawn(chromePath(), ["--headless=new", "--no-sandbox", "--no-first-run", "--window-size=1000,800",
    `--ignore-certificate-errors-spki-list=${trusted}`, `--host-resolver-rules=${rules}`,
    `--user-data-dir=${join(dir, "profile")}`, `--load-extension=${FOLDER}`, "--remote-debugging-port=0", "about:blank"],
    { stdio: "ignore", detached: true, env });
  const portFile = join(dir, "profile", "DevToolsActivePort");
  const port = await until(() => existsSync(portFile) && readFileSync(portFile, "utf8").split("\n")[0], "Chromium", 30_000);

  const targets = async () => (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  async function connect(match) {
    const target = await until(async () => (await targets()).find(match), "a page");
    const session = new Session(target.webSocketDebuggerUrl);
    await session.open;
    return session;
  }
  // Attach only for the moment it takes, as a reader has no debugger attached.
  async function evaluate(expression, match = (target) => target.type === "page") {
    const session = await connect(match);
    const { result, exceptionDetails } = (await session.send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true })) ?? {};
    session.socket.close();
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result?.value;
  }
  const inWorker = (expression) => evaluate(expression, (target) => target.url === `${ID}/background.js`);
  /** Runs in the extension's own part of the page, where it can see what it put there. */
  async function inExtension(expression) {
    const session = await connect((target) => target.type === "page");
    const worlds = [];
    session.socket.addEventListener("message", ({ data }) => {
      const { method, params } = JSON.parse(data);
      if (method === "Runtime.executionContextCreated") worlds.push(params.context);
    });
    const { frameTree } = await session.send("Page.getFrameTree");
    await session.send("Runtime.enable");
    const world = worlds.find(({ origin, auxData }) => origin === ID && auxData.frameId === frameTree.frame.id);
    const { result, exceptionDetails } = world ? await session.send("Runtime.evaluate", { expression, contextId: world.id, returnByValue: true }) : {};
    session.socket.close();
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result?.value;
  }
  // The worker answers a moment before it has its `chrome` interfaces.
  await until(() => inWorker("Boolean(globalThis.chrome?.storage)").catch(() => false), "the extension", 30_000);

  return {
    requests, skymux, targets, evaluate, inWorker, inExtension, connect,
    early: () => requests.filter((request) => request.early).map((request) => request.path),
    open: (path) => evaluate(`void setTimeout(() => (location.href = ${JSON.stringify(SITE + path)}))`),
    click: (selector) => evaluate(`void setTimeout(() => document.querySelector(${JSON.stringify(selector)}).click())`),
    /** A real press, unlike `click`. */
    async press(selector) {
      const [x, y] = await evaluate(`(({ x, y, width, height }) => [x + width / 2, y + height / 2])(document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect())`);
      const session = await connect((target) => target.type === "page");
      for (const type of ["mousePressed", "mouseReleased"]) await session.send("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
      session.socket.close();
    },
    async pointAt(selector) {
      const [x, y] = await evaluate(`(({ x, y, height }) => [x + 5, y + height / 2])(document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect())`);
      const session = await connect((target) => target.type === "page");
      await session.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
      session.socket.close();
    },
    totals: () => inWorker("chrome.storage.local.get('totals').then(({ totals }) => totals)"),
    async stop() {
      try {
        process.kill(-chrome.pid, "SIGKILL");
      } catch {}
      site.close();
      site.closeAllConnections();
      status.close();
      status.closeAllConnections();
      await sleep(300);
      rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
    },
  };
}
