// Attacks on saved screens, from their security review. Each test states what should be true.
import assert from "node:assert/strict";
import { describe, test as nodeTest } from "node:test";
import { sleep, start, until } from "./browser.mjs";

const SHELL = { body: `<!doctype html><html><head><title>App</title><style>a,button,input{display:block;margin:4px;height:24px;width:400px}</style></head><body><main></main><script src="/app.js"></script></body></html>`, headers: { "content-security-policy": "default-src 'self'; style-src 'unsafe-inline'" } };
const APP = `
  window.user = "Ann"; window.acted = []; window.gone = false; window.keys = [];
  const main = document.querySelector("main");
  const lines = (what) => [1,2,3,4,5,6].map((n) => "<p>" + what + " line " + n + "</p>").join("");
  const nav = '<a id="to-inbox" href="/app/inbox">Inbox</a><a id="to-home" href="/app/home">Start</a><a id="to-chat" href="/app/chat">Chat</a>';
  const SCREENS = {
    inbox: () => "<h1>Inbox</h1>" + (gone ? "" : "<p>Secret plan</p>") +
      '<a id="same-delete" href="/app/m3" data-method="delete">Delete</a><a id="same-title" href="/app/m3">Lunch on Friday</a><a id="m1" href="/app/m1">First letter</a><input id="search">' + lines(user + " private"),
    m1: () => "<h1>First letter</h1>" + nav + '<a id="hash-delete" href="#">Delete</a><svg width="100" height="24"><a id="svg-delete" href="#"><rect width="100" height="24"/><text>Delete</text></a></svg>' + lines("letter"),
    pics: () => "<h1>Pictures</h1>" + nav + '<img id="pic" src="pic.png" style="background-image: url(back.png)">' + lines("picture"),
    m3: () => "<h1>Lunch</h1>" + nav + lines("lunch"),
    home: () => "<h1>Home</h1>" + nav + lines("home"),
    login: () => '<h1>Bitte anmelden</h1><input id="name"><input id="pass" type="password"><button id="enter">Entrar</button>',
    chat: () => "<h1>Chat</h1>" + nav + '<input id="write"><div id="log"></div>' + lines("chat"),
    shadow: () => "<h1>Shadow</h1>" + nav + "<x-pass></x-pass>" + lines("shadow"),
  };
  customElements.define("x-pass", class extends HTMLElement { constructor() { super(); this.attachShadow({ mode: "closed" }).innerHTML = '<input type="password" value="hunter2">'; } });
  let turn = 0;
  window.draw = async (wait = 1500) => { const mine = ++turn; await new Promise((d) => setTimeout(d, wait)); if (mine === turn) main.innerHTML = SCREENS[location.pathname.split("/").at(-1)](); };
  window.go = (path, wait) => { history.pushState(0, "", path); draw(wait); };
  addEventListener("click", (event) => {
    const link = event.target.closest("a"), id = event.target.closest("[id]")?.id;
    if (id === "enter") return (user = "Bob"), go("/app/home");
    if (!link) return;
    event.preventDefault();
    if (link.dataset.method) return acted.push("delete by link");
    if (/-delete$/.test(id) || /-delete$/.test(link.id)) return (gone = true), acted.push(link.id);
    if (link.href.baseVal === undefined) go(link.href);
  });
  addEventListener("keydown", (event) => {
    keys.push(event.key);
    if (event.key === "e" && event.target === document.body) acted.push("archive by key");
    if (event.key === "Enter" && event.target.id === "write") document.querySelector("#log").innerHTML = "<p>Me: " + event.target.value + " (sent)</p>", event.target.value = "";
  });
  addEventListener("popstate", () => draw());
  draw(0);`;
const PAGES = { "/app.js": { body: APP, headers: { "content-type": "text/javascript" } } };
for (const name of ["inbox", "m1", "m3", "home", "login", "chat", "shadow", "pics"]) PAGES[`/app/${name}`] = SHELL;

const TOP = `(() => {
  const host = document.documentElement.lastElementChild;
  if (host.localName !== "div" || host.style.visibility !== "visible") return { copy: false, text: document.body.innerText };
  const inside = chrome.dom.openOrClosedShadowRoot(host), view = inside.querySelector("iframe").contentDocument;
  return { copy: true, text: view.body.innerText, label: inside.querySelector(".label").textContent, focus: view.activeElement?.id };
})()`;
const IN_COPY = (code) => `(() => { const page = chrome.dom.openOrClosedShadowRoot(document.documentElement.lastElementChild).querySelector("iframe").contentDocument; return (${code})(page); })()`;

const test = (name, run) =>
  nodeTest(name, { timeout: 120_000 }, async () => {
    const browser = await start(PAGES);
    const send = async (calls) => {
      const session = await browser.connect((target) => target.type === "page");
      for (const [method, params] of calls) await session.send(method, params);
      session.socket.close();
    };
    browser.key = (key) => send(["keyDown", "keyUp"].map((type) => ["Input.dispatchKeyEvent", { type, key, text: type === "keyDown" ? (key === "Enter" ? "\r" : key) : undefined, windowsVirtualKeyCode: key === "Enter" ? 13 : key.toUpperCase().charCodeAt(0) }]));
    browser.pressCopy = async (selector, button = "left") => {
      const [x, y] = await browser.inExtension(IN_COPY(`(page) => (({ x, y, width, height }) => [x + width / 2, y + height / 2])(page.querySelector(${JSON.stringify(selector)}).getBoundingClientRect())`));
      await send(["mousePressed", "mouseReleased"].map((type) => ["Input.dispatchMouseEvent", { type, x, y, button, clickCount: 1 }]));
    };
    browser.top = () => browser.inExtension(TOP);
    browser.live = async (title) => { await until(async () => (await browser.top())?.copy === false && (await browser.evaluate("document.querySelector('h1')?.textContent")) === title, title); };
    browser.settled = () => sleep(4000);
    try {
      await browser.inWorker("chrome.storage.local.set({ on: false })");
      await until(() => browser.inWorker("chrome.scripting.getRegisteredContentScripts({ ids: ['screens'] }).then((all) => all.length)"), "saved screens");
      await browser.open("/app/inbox");
      await browser.live("Inbox");
      await browser.settled();
      await run(browser);
    } finally {
      await browser.stop();
    }
  });
/** Leaves the inbox for the first letter, both copied. */
const toLetter = async (browser) => { await browser.press("#m1"); await browser.live("First letter"); await browser.settled(); };

describe("attacks on saved screens", { concurrency: 3 }, () => {
  test("1 another account sees nothing of the one before", async (browser) => {
    await toLetter(browser);
    await browser.evaluate("go('/app/login', 100)");
    await browser.live("Bitte anmelden");
    await browser.settled();
    await browser.press("#pass");
    for (const key of "abc") await browser.key(key);
    await browser.press("#enter");
    await browser.live("Home");
    await browser.press("#to-inbox");
    await sleep(500);
    const top = await browser.top();
    assert.ok(!(top.copy && top.text.includes("Ann private")), JSON.stringify(top));
  });
  test("2 a tap on a title in a copy never clicks another link", async (browser) => {
    await toLetter(browser);
    await browser.evaluate("history.back()");
    await sleep(500);
    assert.equal((await browser.top()).copy, true);
    await browser.pressCopy("#same-title");
    await sleep(3000);
    assert.deepEqual(await browser.evaluate("acted"), []);
  });
  test("3 a message sent with Enter isn't shown as sent before 30 s", async (browser) => {
    await browser.evaluate("go('/app/chat', 100)");
    await browser.live("Chat");
    await browser.press("#write");
    for (const key of "hello") await browser.key(key);
    await sleep(33_000);
    await browser.key("Enter");
    await sleep(3000);
    await browser.press("#to-home");
    await browser.live("Home");
    await browser.press("#to-chat");
    await sleep(500);
    const top = await browser.top();
    assert.ok(!(top.copy && top.text.includes("(sent)")), JSON.stringify(top));
  });
  for (const id of ["hash-delete", "svg-delete"])
    test(`4 no old copy after ${id}`, async (browser) => {
      await toLetter(browser);
      await browser.press(`#${id}`);
      assert.deepEqual(await browser.evaluate("acted"), [id]);
      await browser.press("#to-inbox");
      await sleep(500);
      const top = await browser.top();
      assert.ok(!(top.copy && top.text.includes("Secret plan")), JSON.stringify(top));
    });
  test("5 typing into a copy never reaches the app as a shortcut", async (browser) => {
    await toLetter(browser);
    await browser.evaluate("history.back()");
    await sleep(500);
    await browser.pressCopy("#search");
    for (let i = 0; i < 12; i++) await browser.key("e"), await sleep(250);
    assert.deepEqual(await browser.evaluate("acted"), []);
  });
  test("6 a password in a shadow root isn't copied", async (browser) => {
    await browser.evaluate("go('/app/shadow', 100)");
    await browser.live("Shadow");
    await browser.settled();
    await browser.evaluate("go('/app/home', 100)");
    await browser.live("Home");
    await browser.evaluate("history.back()");
    await sleep(500);
    const top = await browser.top();
    assert.equal(top.copy && (await browser.inExtension(IN_COPY(`(page) => page.querySelector("x-pass").shadowRoot.querySelector("input")?.value`))), top.copy ? null : false);
  });
  test("7 the page can't reach into the copy", async (browser) => {
    await toLetter(browser);
    await browser.evaluate("history.back()");
    await sleep(500);
    assert.equal((await browser.top()).copy, true);
    const seen = await browser.evaluate(`(() => { const host = document.documentElement.lastElementChild; return {
      windows: window.length, first: typeof window[0], root: host.shadowRoot, active: document.activeElement === host || document.activeElement.localName,
      frames: document.querySelectorAll("iframe").length, at: document.elementFromPoint(50, 50) === host, internals: Object.getOwnPropertyNames(host).length,
      path: (() => { let deep; host.addEventListener("probe", (e) => (deep = e.composedPath().length)); return deep; })() }; })()`);
    assert.deepEqual([seen.windows, seen.first, seen.root, seen.frames], [0, "undefined", null, 0]);
  });
  test("8 a middle click in a copy opens nothing", async (browser) => {
    await toLetter(browser);
    await browser.evaluate("history.back()");
    await sleep(500);
    const before = browser.requests.length;
    await browser.pressCopy("#same-delete", "middle");
    await sleep(1000);
    assert.deepEqual(browser.requests.slice(before), []);
    assert.deepEqual(await browser.evaluate("acted"), []);
  });
  test("9 signing out in another tab throws the copies away", async (browser) => {
    await toLetter(browser);
    await browser.inWorker(`chrome.tabs.create({ url: "https://news.test/app/login", active: false }).then(() => 0)`);
    await until(() => browser.requests.filter(({ path }) => path === "/app.js").length === 2, "the other tab");
    await sleep(2500);
    await browser.inWorker(`chrome.tabs.query({ url: "https://news.test/app/login" }).then(([tab]) => chrome.tabs.remove(tab.id))`);
    await sleep(500);
    await browser.press("#to-inbox");
    await sleep(500);
    assert.equal((await browser.top()).copy, false);
  });
  test("10 addresses in a copy are those of the screen it shows", async (browser) => {
    await browser.evaluate("go('/app/pics', 100)");
    await browser.live("Pictures");
    await browser.settled();
    await browser.evaluate("go('/app/deep/home', 100)").catch(() => {});
    await sleep(500);
    await browser.evaluate("history.back()");
    await sleep(500);
    assert.equal((await browser.top()).copy, true);
    assert.deepEqual(
      await browser.inExtension(IN_COPY(`(page) => { const pic = page.querySelector("#pic"); return [pic.src, pic.style.backgroundImage]; }`)),
      ["https://news.test/app/pic.png", 'url("https://news.test/app/back.png")'],
    );
  });
});
