import assert from "node:assert/strict";
import { describe, test as nodeTest } from "node:test";
import { readFileSync } from "node:fs";
import { chromePath, ID, SITE, sleep, start, until } from "./browser.mjs";

const story = (title, more = "") =>
  `<!doctype html><title>${title}</title><main><h1>${title}</h1><p>Text.</p>${more}</main>`;
const headline = (path, text, size) => `<h2 style="font-size:${size}px"><a href="${path}">${text}</a></h2>`;
const HOME = story(
  "Home",
  headline("/logout", "Sign out of the news site", 60) +
    headline("/big-story", "The biggest story of the day", 40) +
    headline("/second-story", "Another story worth reading", 30) +
    headline("/third-story", "A third story further down", 24) +
    `<p><a id="small" href="/small-link">a small link in the text</a></p>`,
);
const SLOW = 2500;
const slow = (type, body) => ({ body, wait: SLOW, headers: { "content-type": type } });
const long = (head) =>
  `<!doctype html><html><head><title>Long</title>${head}</head><body><nav><p>${"A menu nobody came for. ".repeat(5)}</p></nav>` +
  `<h1>Long story</h1><p id="first">${"What the story says. ".repeat(20)}</p></body></html>`;
const STRICT = "default-src 'none'; script-src 'self'; style-src 'self'; require-trusted-types-for 'script'";
const PAGES = {
  "/style": { body: long(`<link rel="stylesheet" href="/slow.css">`), headers: { vary: "Accept" } },
  "/script": {
    body: long(`<script src="/slow.js"></script><link rel="stylesheet" href="/slow.css">`).replaceAll(/(<\/?)p\b/g, "$1div"),
    headers: { vary: "Cookie", "set-cookie": "seen=1" },
  },
  "/both": { body: long(`<link rel="stylesheet" href="/slow.css"><script src="/slow.js"></script>`), headers: { "content-security-policy": STRICT } },
  "/frame": long(`<script src="/adds-frame.js"></script><link rel="stylesheet" href="/slow.css">`),
  "/adds-frame.js": {
    body: `if (document.body) document.body.append(Object.assign(document.createElement("iframe"), { src: "/framed" }));`,
    headers: { "content-type": "text/javascript" },
  },
  "/framed": story("Framed"),
  "/late": { body: long(`<link rel="stylesheet" href="/slow.css">`), wait: 600 },
  "/no-styles": { body: long(`<link rel="stylesheet" href="/slow.css">`), headers: { "content-security-policy": "default-src 'self'; report-uri /report" } },
  "/no-html": { body: long(`<link rel="stylesheet" href="/slow.css">`), headers: { "content-security-policy-report-only": `${STRICT}; report-uri /report` } },
  "/report": story("Thanks"),
  // Once its styles are there, a tall menu stands above the story and a bar covers the top.
  "/read": long(`<link rel="stylesheet" href="/layout.css">`).replace("<body>", `<body><div class="top">News</div>`).replace("</body>",
    [...Array(30).keys()].map((n) => `<img src="/picture.svg?${n}" class="${n % 7 ? "none" : ""}"><p>Paragraph ${n}: ${"words of the story ".repeat(12)}</p>`).join("") + "</body>"),
  "/layout.css": slow("text/css", ".top { position: fixed; top: 0; height: 80px; width: 100%; background: #eee } nav { height: 700px } .none { display: none } html { scroll-behavior: smooth }"),
  "/pictures": `<!doctype html><html><head><title>Pictures</title><link rel="stylesheet" href="/back.css"></head><body><h1>Pictures</h1><p>${"Some words. ".repeat(30)}</p>
    <div id="back"></div><img id="near" width="300" height="200" src="/picture.svg?near" onload="window.told = [...(window.told ?? []), this.naturalWidth]" onerror="window.told = 'failed'" alt=""><picture><source srcset="/picture.svg?set"><img id="set" alt=""></picture>
    <script src="/slow.js"></script><div style="height: 9000px"></div><img id="far" src="/picture.svg?far" alt=""><img id="gone" src="/nothing.svg" alt="" onerror="window.missed = 1 + (window.missed ?? 0)" style="position: absolute; top: 0"></body></html>`,
  "/frames": `<!doctype html><title>Frames</title><link rel="stylesheet" href="/back.css"><h1>Frames</h1><p>${"Some words. ".repeat(30)}</p>
    <iframe id="address" src="/inner"></iframe><iframe id="blank"></iframe><img id="odd" src="/picture.svg?a*b#c">${[...Array(15).keys()].map((n) => `<img class="many" width="20" height="20" src="/picture.svg?many${n}">`).join("")}
    <script>document.querySelector("#blank").contentDocument.body.innerHTML = '<img src="/picture.svg?written">'</script><script src="/slow.js"></script>`,
  "/inner": `<!doctype html><title>Inner</title><img src="/picture.svg?inner">`,
  "/back.css": { body: "#back { height: 40px; background: url(/picture.svg?back) }", headers: { "content-type": "text/css" } },
  "/picture.svg": { body: `<svg xmlns="http://www.w3.org/2000/svg" width="300" height="200"><rect width="300" height="200"/></svg>`, headers: { "content-type": "image/svg+xml", "cache-control": "max-age=600" } },
  "/slow.css": slow("text/css", "#first { color: rgb(1, 2, 3) }"),
  "/slow.js": slow("text/javascript", "document.documentElement.dataset.styles = document.styleSheets.length"),
  "/": HOME,
  "/strict": { body: HOME, headers: { "content-security-policy": "default-src 'none'; script-src 'self'" } },
  "/form": HOME + "<input type=password>",
  "/list": story("List", ["style", "script", "both"].map((name) => `<p><a href="/${name}">read</a></p>`).join("") +
    `<p><a href="/settings">read</a></p><p><a href="/message/5">Lunch?</a></p><p><a href="/x"><img alt="Delete" width="9" height="9"></a></p>`),
  "/refusing": story("List", `<p><a href="/refused">read</a></p>`),
  "/refused": {
    async serve(request, reply) {
      await sleep(600);
      reply.writeHead(request.headers["sec-purpose"] ? 503 : 200, { "content-type": "text/html" });
      reply.end(story("Refused"));
    },
  },
  ...Object.fromEntries(
    Object.entries({
      "/signed-in": "<button>Sign out</button>",
      "/signed-in-icon": '<button aria-label="Log out"><svg width="9" height="9"></svg></button>',
      "/signed-in-form": '<form method="post" action="/logout"><button>Bye</button></form>',
      "/signed-in-polish": '<div role="menuitem">Wyloguj</div>',
      "/signed-in-account": '<a href="/me">My account</a>',
    }).map(([path, sign]) => [path, story("List", `<p><a href="/style">read</a></p>${sign}`)]),
  ),
  "/swaps": HOME + `<script>document.addEventListener("click", (e) => { e.preventDefault(); history.pushState(0, "", e.target.href); });</script>`,
  "/big-story": story("Big story"),
  "/second-story": story("Second story"),
  "/third-story": story("Third story"),
  "/small-link": { body: story("Small link"), wait: 1500 },
};

// A mail app that swaps its own screens. Every screen takes ANSWER_MS to come from the server.
const ANSWER_MS = 1500;
const MESSAGES = [...Array(30).keys()].map((id) => ({ id, title: `Message number ${id}` }));
const MAIL = {
  body: `<!doctype html><html class="theme"><head><title>Mail</title><link rel="stylesheet" href="/mail.css"></head>
    <body><nav><a id="home" href="/mail/inbox">All my mail</a></nav><main></main><form hidden><input type="password"></form><script src="/mail.js"></script></body></html>`,
  headers: { "content-security-policy": "default-src 'self'" },
};
const answer = (value) => ({ body: JSON.stringify(value), wait: ANSWER_MS, headers: { "content-type": "application/json" } });
Object.assign(PAGES, {
  "/mail.css": {
    body: `body { margin: 0; display: flex; } .theme main { flex: 1; height: 100vh; overflow: auto; color: rgb(10, 90, 60); }
      a { display: block; padding: 20px; } x-badge:not(:defined) { display: none; }`,
    headers: { "content-type": "text/css" },
  },
  "/mail.js": {
    body: `
      window.made = 0;
      customElements.define("x-badge", class extends HTMLElement {
        constructor() { super(); made += 1; this.attachShadow({ mode: "closed" }).innerHTML = "<b>30 unread</b>"; }
      });
      const main = document.querySelector("main");
      async function draw() {
        const path = location.pathname;
        const data = await (await fetch(path.replace("/mail", "/mail-data"))).json();
        if (path !== location.pathname) return;
        main.innerHTML = data.list
          ? "<h1>Inbox</h1><x-badge></x-badge>" + data.list.map((one) => '<a href="/mail/' + one.id + '">' + one.title + "</a>").join("")
          : "<h1>" + data.title + "</h1><p>Dear all,</p><p>this is what " + data.id + " says.</p><p>Best, Ann</p><button id=delete>Delete</button><button id=star>Star</button>";
      }
      addEventListener("click", (event) => {
        const link = event.target.closest("a");
        if (link) event.preventDefault(), history.pushState(0, "", link.href), draw();
      });
      addEventListener("popstate", draw);
      draw();`,
    headers: { "content-type": "text/javascript" },
  },
  "/mail/inbox": MAIL,
  "/mail-data/inbox": answer({ list: MESSAGES }),
});
for (const message of MESSAGES) Object.assign(PAGES, { [`/mail/${message.id}`]: MAIL, [`/mail-data/${message.id}`]: answer(message) });

// Two frames of 16 by 16 pixels.
const VIDEO = Buffer.from("GkXfo59ChoEBQveBAULygQRC84EIQoKEd2VibUKHgQJChYECGFOAZwEAAAAAAAITEU2bdLpNu4tTq4QVSalmU6yBoU27i1OrhBZUrmtTrIHYTbuMU6uEElTDZ1OsggEeTbuMU6uEHFO7a1OsggH97AEAAAAAAABZAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAVSalmsirXsYMPQkBNgI1MYXZmNjAuMTYuMTAwV0GNTGF2ZjYwLjE2LjEwMESJiECPQAAAAAAAFlSua8GuAQAAAAAAADjXgQFzxYi4r8fioXwiEpyBACK1nIN1bmSIgQCGhVZfVlA4g4EBI+ODhB3NZQDgibCBELqBEJqBAhJUw2f8c3OgY8CAZ8iaRaOHRU5DT0RFUkSHjUxhdmY2MC4xNi4xMDBzc9ZjwItjxYi4r8fioXwiEmfIoUWjh0VOQ09ERVJEh5RMYXZjNjAuMzEuMTAyIGxpYnZweGfIoUWjiERVUkFUSU9ORIeTMDA6MDA6MDEuMDAwMDAwMDAwAB9DtnXZ54EAo72BAACA8AIAnQEqEAAQAABHCIWFiIWEiAICAnWqA/gD+gINTRgA/v1u8//jmTcwxP+Obf/xYTwOKMj/8VEAo5WBAfQAsQEAARAQABgAGFgv9AAIAAAcU7trkbuPs4EAt4r3gQHxggGf8IED", "base64");
Object.assign(PAGES, {
  "/clip.webm": VIDEO,
  "/whole.webm": VIDEO,
  "/videos": `<!doctype html><title>Videos</title>
    <video id="tag" autoplay muted poster="/p.png" src="/clip.webm?tag" width="200" height="100"></video>
    <video id="script" muted width="200" height="100" poster="/p.png"></video>
    <video id="live" autoplay muted width="200" height="100"></video>
    <video id="whole" muted width="200" height="100"></video>
    <script>
      const clip = document.querySelector("#script");
      clip.src = "/clip.webm?script";
      clip.play().catch((error) => (clip.title = error.name));
      const canvas = document.createElement("canvas");
      const drawing = canvas.getContext("2d");
      setInterval(() => drawing.fillRect(0, 0, 9, 9), 50);
      document.addEventListener("DOMContentLoaded", () => (document.querySelector("#live").srcObject = canvas.captureStream()));
      fetch("/whole.webm").then((answer) => answer.blob()).then((blob) => {
        const whole = document.querySelector("#whole");
        whole.src = URL.createObjectURL(blob);
        URL.revokeObjectURL(whole.src);
      });
    </script>`,
});

// Breaks off halfway, and stays out of reach until `online`.
const FILE = Buffer.alloc(200_000, "SkyMux");
const HALF = FILE.length / 2;
const file = { online: true };
PAGES["/file.bin"] = {
  serve({ headers: { range }, socket }, reply) {
    if (!file.online) return socket.destroy();
    const headers = { "content-type": "application/octet-stream", "accept-ranges": "bytes", etag: '"1"', "cache-control": "no-store" };
    if (range) {
      const from = Number(range.match(/\d+/)[0]);
      const about = { "content-length": FILE.length - from, "content-range": `bytes ${from}-${FILE.length - 1}/${FILE.length}` };
      reply.writeHead(206, { ...headers, ...about });
      return reply.end(FILE.subarray(from));
    }
    reply.writeHead(200, { ...headers, "content-length": FILE.length });
    file.online = false;
    reply.write(FILE.subarray(0, HALF), () => setTimeout(() => socket.destroy(), 500));
  },
};

const options = { skip: !chromePath() && "set CHROME to a Chromium that accepts --load-extension", timeout: 60_000 };
const test = (name, run) =>
  nodeTest(name, options, async () => {
    const browser = await start(PAGES);
    try {
      await run(browser);
    } finally {
      await browser.stop();
    }
  });

describe("in Chromium", { concurrency: 3 }, () => {
  test("loads the two likeliest pages, never sign-out, and shows one at once when opened", async (browser) => {
    await browser.open("/");
    await until(() => browser.early().length === 2, "two pages");
    assert.deepEqual(browser.early(), ["/big-story", "/second-story"]);
    await sleep(4000);
    assert.equal(browser.early().length, 2, "no third page");

    await browser.click('a[href="/big-story"]');
    const opened = "document.title === 'Big story' && performance.getEntriesByType('navigation')[0].activationStart > 0";
    await until(() => browser.evaluate(opened), "the page that was loaded ahead");
    await until(async () => (await browser.totals()).opened === 1, "the count of opened pages");
    const { loaded, bytes } = await browser.totals();
    assert.equal(loaded, 2);
    assert.ok(bytes > 0);
    assert.equal(browser.requests.filter(({ path }) => path === "/big-story").length, 1, "loaded once");
    assert.ok(!browser.requests.some(({ path }) => path === "/logout"));

    // Back on the front page, the story just read isn't guessed again.
    await browser.open("/?again");
    await until(() => browser.early().length === 4, "two more pages");
    assert.deepEqual(browser.early().slice(2), ["/second-story", "/third-story"]);
  });

  test("finishes a download that broke off once SkyMux is connected again, unless told not to", async (browser) => {
    const newest = () => browser.inWorker("chrome.downloads.search({ orderBy: ['-startTime'] }).then(([item]) => item)");
    const reaches = (state) => until(async () => (await newest())?.state === state, `a download that is ${state}`);
    const breakOff = async () => {
      browser.skymux.on = false;
      file.online = true;
      await browser.inWorker(`chrome.downloads.download({ url: "${SITE}/file.bin" })`);
      await reaches("interrupted");
      await sleep(2000);
      file.online = true;
    };

    await breakOff();
    await sleep(2000);
    assert.equal((await newest()).state, "interrupted", "SkyMux is not connected yet");
    browser.skymux.on = true;
    await reaches("complete");
    assert.equal(browser.requests.at(-1).range, `bytes=${HALF}-`, "only the rest");
    assert.ok(readFileSync((await newest()).filename).equals(FILE), "the file is whole");

    await browser.inWorker("chrome.storage.local.set({ finishDownloads: false })");
    await breakOff();
    browser.skymux.on = true;
    await sleep(3000);
    assert.equal((await newest()).state, "interrupted", "left alone");
  });

  test("works on a site that allows no scripts but its own", async (browser) => {
    await browser.open("/strict");
    await until(() => browser.early().includes("/big-story"), "a page");
  });

  test("waits while SkyMux is off or the connection is busy, and stops when turned off", async (browser) => {
    browser.skymux.busy = true;
    await browser.open("/");
    await sleep(5000);
    assert.deepEqual(browser.early(), []);
    browser.skymux.busy = false;
    await until(() => browser.early().length, "a page once the connection is quiet");

    browser.skymux.more = { extra_network: { on: true } };
    const free = browser.early().length;
    await browser.open("/strict?mobile-data");
    await sleep(4000);
    assert.ok(browser.early().length <= free + 1, "nothing new over mobile data");
    browser.skymux.more = {};

    await browser.inWorker("chrome.storage.local.set({ on: false })");
    const before = browser.early().length;
    await browser.open("/?off");
    await sleep(4000);
    await browser.inWorker("chrome.storage.local.set({ on: true })");
    browser.skymux.on = false;
    await browser.open("/?no-skymux");
    await sleep(4000);
    assert.ok(browser.early().length <= before + 1, `nothing new: ${browser.early()}`);
    const settled = browser.early().length;
    await sleep(1000);
    assert.equal(browser.early().length, settled);
  });

  test("keeps silent videos from loading until they are pressed, and only while SkyMux is on", async (browser) => {
    const clips = () => browser.requests.filter(({ path }) => path.startsWith("/clip.webm")).map(({ path }) => path);
    const isHeld = "chrome.scripting.getRegisteredContentScripts({ ids: ['words'] }).then((scripts) => scripts.length)";
    await until(() => browser.inWorker(isHeld), "the script to be ready");
    await browser.open("/videos");
    await until(() => browser.evaluate("document.querySelector('#script')?.title === 'NotAllowedError'"), "the refusal");
    await sleep(500);
    assert.deepEqual(clips(), []);
    // As for a camera or a call, which arrives anyway.
    await until(() => browser.evaluate("(({ paused, controls }) => !paused && !controls)(document.querySelector('#live'))"), "the live picture");

    await browser.press("#whole");
    await until(() => browser.evaluate("document.querySelector('#whole').played.length > 0"), "the file whose address is gone");
    await browser.press("#script");
    await until(() => browser.evaluate("document.querySelector('#script').played.length > 0"), "the pressed video");
    assert.deepEqual([...new Set(clips())], ["/clip.webm?script"]);

    browser.skymux.on = false;
    await browser.open("/form");
    await until(async () => !(await browser.inWorker(isHeld)), "the script to be gone");
    await browser.open("/videos");
    await until(() => clips().includes("/clip.webm?tag"), "the video that starts by itself");
  });

  test("loads the link under the pointer, and leaves pages with a password box alone", async (browser) => {
    await browser.open("/form");
    await sleep(1500);
    await browser.pointAt("#small");
    await sleep(3500);
    assert.deepEqual(browser.early(), []);
    await browser.open("/");
    await until(() => browser.evaluate("location.pathname === '/' && document.readyState === 'complete'"), "the front page");
    await sleep(300);
    await browser.pointAt("#small");
    await until(() => browser.requests.some(({ path }) => path === "/small-link"), "the link under the pointer");

    // Opened before its first bytes arrive, it still counts as a right guess.
    await browser.click("#small");
    await until(async () => (await browser.totals())?.opened === 1, "the count of opened pages");
    assert.equal((await browser.totals()).loaded, 1);
  });
  /** What a mouse does on the small link, without a debugger attached: that would turn early loading off. */
  const mouse = (type) =>
    `document.querySelector('#small').dispatchEvent(new PointerEvent('${type}', { bubbles: true, button: 0, pointerType: 'mouse' }))`;
  const seen = (browser, path) => browser.requests.filter((request) => request.path === path);
  async function openHome(browser, rtt, more = {}) {
    Object.assign(browser.skymux, { rtt, more });
    await browser.open("/");
    await until(() => browser.evaluate("location.pathname === '/' && document.readyState === 'complete'"), "the front page");
    await sleep(500);
  }

  test("asks for a page after a glance at its link on a quick connection, once and only there", async (browser) => {
    const glance = `${mouse("pointerover")}; void setTimeout(() => document.body.dispatchEvent(new PointerEvent('pointerover', { bubbles: true })), 90)`;
    await openHome(browser, 600);
    await browser.evaluate(glance);
    await sleep(800);
    assert.equal(seen(browser, "/small-link").length, 0, "a slow connection");
    await openHome(browser, 40, { extra_network: { on: true } });
    await browser.evaluate(glance);
    await sleep(800);
    assert.equal(seen(browser, "/small-link").length, 0, "mobile data");

    await openHome(browser, 40);
    await browser.evaluate(glance);
    await sleep(800);
    assert.equal(seen(browser, "/small-link").length, 0, "a page that offers to sign out");
    await browser.evaluate(`document.querySelector('a[href="/logout"]').remove()`);
    await browser.evaluate(glance);
    await until(() => seen(browser, "/small-link").length === 1, "the page");
    assert.equal(seen(browser, "/small-link")[0].early, false, "only the page itself, not everything on it");
    await browser.pointAt("#small");
    await until(async () => (await browser.totals())?.loaded === 1, "all of it once the pointer stays");
    assert.equal(seen(browser, "/small-link").length, 1, "the same copy");
  });

  test("starts loading when the button goes down on a quick connection, but not a link that does something", async (browser) => {
    await openHome(browser, 600);
    await browser.evaluate(mouse("pointerdown"));
    await sleep(500);
    assert.equal(seen(browser, "/small-link").length, 0, "not on a slow connection");
    await openHome(browser, 30);
    await browser.evaluate(mouse("pointerdown"));
    await until(() => browser.early().includes("/small-link"), "the link that was pressed");
    await browser.evaluate(mouse("pointerdown").replace("#small", 'a[href="/logout"]'));
    await sleep(500);
    assert.equal(seen(browser, "/logout").length, 0);
  });

  test("still guesses when SkyMux now and then answers late", async (browser) => {
    browser.skymux.late = 3;
    for (let visit = 0; visit < 3; visit++) {
      const before = browser.early().length;
      await browser.open(`/?visit=${visit}`);
      await until(() => browser.early().length > before, `visit ${visit}`);
    }
  });

  test("stops guessing on a site where guesses keep being wrong, or that swaps pages itself", async (browser) => {
    for (let visit = 0; visit < 4; visit++) {
      const before = browser.early().length;
      await browser.open(`/?visit=${visit}`);
      await until(() => browser.early().length > before, `visit ${visit}`);
    }
    await browser.open("/?visit=last");
    await sleep(1500);
    const before = browser.early().length;
    await sleep(4000);
    assert.equal(browser.early().length, before);

    await browser.inWorker("chrome.storage.session.clear()");
    await browser.open("/swaps");
    await until(() => browser.early().length > before, "a guess on the page that swaps itself");
    await browser.click('a[href="/third-story"]');
    await until(() => browser.inWorker("chrome.storage.session.get('swaps').then(({ swaps }) => swaps?.['news.test'])"), "the site to be noticed");
  });

  const isDone = "document.readyState === 'complete' && performance.getEntriesByName('first-contentful-paint').length > 0";
  const firstText = "performance.getEntriesByName('first-contentful-paint')[0].startTime";
  const wordsAreOn = (browser) => browser.inWorker("chrome.scripting.getRegisteredContentScripts({ ids: ['words'] }).then((all) => all.length)");

  test("shows the words before styles and scripts on a slow connection, then the untouched page", async (browser) => {
    await browser.open("/");
    await until(() => wordsAreOn(browser), "words first to be on");
    for (const path of ["/style", "/script", "/both", "/frame"]) {
      browser.requests.length = 0;
      await browser.open(path);
      await until(() => browser.evaluate(`location.pathname === "${path}" && ${isDone}`), path);
      await sleep(300);
      const text = await browser.evaluate(firstText);
      assert.ok(text < SLOW / 2, `${path}: first text after ${text} ms`);
      const page = await browser.evaluate(`({
        parts: [...document.documentElement.children].map((part) => part.localName).join(),
        color: getComputedStyle(document.querySelector("#first")).color,
        text: document.body.innerText.length,
      })`);
      assert.deepEqual({ ...page, text: page.text > 400 }, { parts: "head,body", color: "rgb(1, 2, 3)", text: true });
      const asked = browser.requests.map((request) => request.path);
      assert.deepEqual(asked, [...new Set(asked)], `${path} and its files asked for once`);
      if (path === "/both") {
        assert.equal(await browser.evaluate("document.documentElement.dataset.styles"), "1", "the script ran after the styles");
      }
      if (path === "/frame") assert.ok(asked.includes("/framed"), "the frame loaded");
    }
  });

  test("loads the words of the links on the screen, and shows them at once when one is opened", async (browser) => {
    const words = () => browser.requests.filter((request) => request.words).map(({ path }) => path).sort();
    for (const path of ["/signed-in", "/signed-in-icon", "/signed-in-form", "/signed-in-polish", "/signed-in-account"]) {
      await browser.open(path);
      await sleep(2500);
      assert.deepEqual(words(), [], `${path}: opening a page could mark something as read`);
    }
    for (const path of ["/style", "/script", "/both"]) {
      await browser.inWorker("chrome.storage.session.clear()");
      browser.requests.length = 0;
      await browser.open("/list");
      await until(() => words().length === 3, "the words of three pages");
      assert.deepEqual(words(), ["/both", "/script", "/style"]);
      await sleep(500);
      await browser.click(`a[href="${path}"]`);
      await until(() => browser.evaluate(`location.pathname === "${path}" && ${isDone}`), path);
      const text = await browser.evaluate(firstText);
      assert.ok(text < SLOW / 4, `${path}: first text after ${text} ms`);
      assert.equal(browser.requests.filter((request) => request.path === path).length, 1, "asked for once");
    }
    await until(async () => (await browser.totals()).opened === 3, "the count of opened pages");

    browser.skymux.rtt = 30;
    await browser.inWorker("chrome.storage.session.clear()");
    browser.requests.length = 0;
    await browser.open("/list");
    await sleep(4000);
    assert.deepEqual(words(), [], "nothing on a fast connection");
  });

  test("stops loading pages ahead on a site that refuses it", async (browser) => {
    const words = () => browser.requests.filter((request) => request.words).length;
    for (let visit = 1; visit <= 3; visit++) {
      await browser.open(`/refusing?${visit}`);
      if (visit < 3) await until(() => words() === visit, `visit ${visit}`);
      else await sleep(4000);
      await sleep(1000);
      await browser.click('a[href="/refused"]');
      await until(() => browser.evaluate("document.title === 'Refused' && document.readyState === 'complete'"), "the page all the same");
      await sleep(500);
      await browser.inWorker("chrome.storage.session.set({ read: [] })");
    }
    assert.equal(words(), 2);
  });

  const prototype = async (browser, words) => {
    await browser.open("/");
    await browser.inWorker(`chrome.storage.local.set({ prototype: { words: "${words}" } })`);
    await until(() => wordsAreOn(browser), "words first to be on");
  };
  const words = (expression) => `(() => { const host = [...document.documentElement.children].find((part) => part.localName === "div");
    const inside = host && chrome.dom.openOrClosedShadowRoot(host); const main = inside?.querySelector("main"); return ${expression}; })()`;

  test("prototype stay: keeps the words until the reader asks for the page, by button or Escape", async (browser) => {
    await prototype(browser, "stay");
    for (const way of ["button", "escape"]) {
      await browser.open("/read");
      await until(() => browser.inExtension(words("main?.children.length > 20")).catch(() => false), "the words");
      assert.deepEqual(await browser.inExtension(words("[inside.querySelector('[role=status]').textContent, !!inside.querySelector('button')]")), ["Loading the full page", false]);
      await until(() => browser.inExtension(words("!!inside?.querySelector('button')")), "the button");
      assert.ok(await browser.evaluate("!!document.styleSheets.length && document.styleSheets[0].cssRules.length > 0"), "offered only once the page is styled");
      assert.equal(await browser.evaluate("document.body.inert"), true);
      await sleep(1500);
      assert.equal(await browser.inExtension(words("inside.querySelector('button').textContent")), "Show full page");
      if (way === "button") await browser.inExtension(words("inside.querySelector('button').click()"));
      else {
        const session = await browser.connect((target) => target.type === "page");
        for (const type of ["keyDown", "keyUp"]) await session.send("Input.dispatchKeyEvent", { type, key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
        session.socket.close();
      }
      await until(() => browser.evaluate("![...document.documentElement.children].some((part) => part.localName === 'div')"), `${way}: the page`);
      await until(() => browser.evaluate("!document.body.inert && !document.documentElement.hasAttribute('style')"), "the page as the site made it");
    }
  });

  test("prototype line: the line being read stays where it is, below the site's bar, until the reader moves", async (browser) => {
    await prototype(browser, "line");
    await browser.open("/read");
    await until(() => browser.inExtension(words("main?.children.length > 20")).catch(() => false), "the words");
    await browser.inExtension(words("main.scrollTo(0, main.children[9].offsetTop - 200)"));
    await sleep(300);
    const before = await browser.inExtension(words("({ text: main.children[9].textContent, y: main.children[9].getBoundingClientRect().top })"));
    const where = () => browser.evaluate(`[...document.querySelectorAll("p")].find((part) => part.textContent.trim() === ${JSON.stringify(before.text)}).getBoundingClientRect().top`);
    await until(() => browser.evaluate("![...document.documentElement.children].some((part) => part.localName === 'div')"), "the page");
    // The one being read is somewhere between that paragraph and the ones just above it.
    await sleep(400);
    const after = await where();
    assert.ok(Math.abs(after - before.y) < 400, `from ${before.y} to ${after}`);
    await browser.evaluate("document.body.prepend(Object.assign(document.createElement('div'), { style: 'height: 300px' }))");
    await sleep(300);
    assert.ok(Math.abs((await where()) - after) < 3, "stays there when something is added above");
    const session = await browser.connect((target) => target.type === "page");
    await session.send("Input.dispatchMouseEvent", { type: "mouseWheel", x: 300, y: 300, deltaX: 0, deltaY: 500 });
    session.socket.close();
    await sleep(500);
    assert.ok(Math.abs((await where()) - (after - 500)) < 30, "and moves with the reader");

    // A screen reader and a search in the page scroll without any key or touch that the page could see.
    await browser.open("/read");
    await until(() => browser.inExtension(words("main?.children.length > 20")).catch(() => false), "the words");
    await until(() => browser.evaluate("![...document.documentElement.children].some((part) => part.localName === 'div')"), "the page");
    await sleep(200);
    const to = await browser.evaluate("(scrollBy({ top: 700, behavior: 'instant' }), scrollY)");
    await sleep(500);
    assert.equal(await browser.evaluate("scrollY"), to, "stays where something else scrolled to");
    assert.equal(await browser.evaluate("document.documentElement.hasAttribute('style')"), false);
  });

  test("prototype pictures: pictures come after the words, none is lost, and the site sees no false error", async (browser) => {
    await prototype(browser, "pictures");
    await until(() => browser.inWorker("chrome.scripting.getRegisteredContentScripts({ ids: ['pictures'] }).then((all) => all.length)"), "pictures to wait");
    browser.requests.length = 0;
    await browser.open("/pictures");
    const asked = () => browser.requests.map(({ path }) => path).filter((path) => /svg/.test(path)).sort();
    await sleep(1500);
    assert.deepEqual(asked(), ["/picture.svg?near", "/picture.svg?set"], "only the first screen's before the page is whole");
    await until(() => browser.evaluate("document.querySelector('#near')?.naturalWidth === 300 && document.querySelector('#set').naturalWidth === 300"), "the pictures");
    await until(() => asked().length === 4, "the rest").catch(() => {}); // The next check says which one is missing.
    await sleep(500);
    assert.deepEqual(asked(), ["/nothing.svg", "/picture.svg?back", "/picture.svg?near", "/picture.svg?set"]);
    assert.deepEqual(await browser.evaluate("[window.told, window.missed]"), [[300], 1]);
    await browser.evaluate("document.querySelector('#far').scrollIntoView()");
    await until(() => browser.evaluate("document.querySelector('#far').naturalWidth === 300"), "the far one");
    assert.equal(await browser.inWorker("chrome.declarativeNetRequest.getSessionRules().then((all) => all.length)"), 0);

    const width = (inside) => `document.querySelector("${inside}")?.contentDocument.images[0]?.naturalWidth`;
    await browser.open("/frames");
    await until(() => browser.evaluate(`${width("#address")} === 300`), "a frame's picture, which never waits");
    assert.equal(await browser.evaluate("document.readyState"), "loading");
    await until(() => browser.evaluate(`${width("#blank")} === 300 && [...document.images].every((image) => image.naturalWidth === 300)`), "all the others");

    // SkyMux may find the connection quick just when a page begins, and then pictures.js isn't registered.
    await browser.open("/");
    await sleep(500);
    await browser.inWorker("chrome.scripting.unregisterContentScripts({ ids: ['pictures'] })");
    browser.skymux.rtt = 30;
    await browser.open("/pictures");
    await until(() => browser.evaluate("document.querySelector('#near')?.naturalWidth === 300"), "pictures without a registered script");

    await browser.open("/");
    await sleep(700);
    browser.requests.length = 0;
    await browser.open("/pictures");
    await sleep(1000);
    assert.equal(await browser.evaluate("document.querySelector('#near')?.naturalWidth"), 300, "nothing waits on a fast connection");
  });

  test("leaves pages as they are on a fast connection or when turned off", async (browser) => {
    await browser.open("/");
    await until(() => wordsAreOn(browser), "words first to be on");
    await browser.inWorker("chrome.storage.local.set({ wordsFirst: false })");
    await until(async () => !(await wordsAreOn(browser)), "words first to be off");
    await browser.open("/style");
    await until(() => browser.evaluate(isDone), "the page");
    assert.ok((await browser.evaluate(firstText)) >= SLOW);

    browser.skymux.rtt = 30;
    await browser.inWorker("chrome.storage.local.set({ wordsFirst: true })");
    await sleep(500);
    await browser.open("/");
    await sleep(1000);
    assert.equal(await wordsAreOn(browser), 0);
  });

  // The Android app runs the same script without an extension's rights, so a site's rules hold for it.
  test("keeps to a site's rules in the Android app, so nothing is blocked and reported", async (browser) => {
    await browser.inWorker("chrome.storage.local.set({ wordsFirst: false })");
    await browser.open("/form");
    await until(async () => !(await wordsAreOn(browser)), "the extension's own to be off");
    await browser.inWorker(`chrome.scripting.registerContentScripts([{ id: "app", js: ["words.js"], matches: ["https://*/*"],
      runAt: "document_start", world: "MAIN", persistAcrossSessions: false }])`);
    for (const [path, isEarly] of [["/style", true], ["/script", true], ["/no-styles", true], ["/no-html", false]]) {
      browser.requests.length = 0;
      await browser.open(path);
      await until(() => browser.evaluate(`location.pathname === "${path}" && ${isDone}`), path);
      await sleep(300);
      const text = await browser.evaluate(firstText);
      assert.equal(text < SLOW / 2, isEarly, `${path}: first text after ${text} ms`);
      assert.equal(await browser.evaluate("[...document.documentElement.children].map((part) => part.localName).join()"), "head,body");
      const asked = browser.requests.map((request) => request.path);
      assert.deepEqual(asked, [...new Set(asked)], `${path} and its files asked for once`);
      assert.ok(!asked.includes("/report"), `${path}: nothing was blocked`);
    }
  });

  test("shows the words of the first page after SkyMux is turned on", async (browser) => {
    browser.skymux.on = false;
    await browser.open("/form");
    await until(async () => !(await wordsAreOn(browser)), "words first to be off");
    browser.skymux.on = true;
    await browser.open("/late");
    await until(() => browser.evaluate(`location.pathname === "/late" && ${isDone}`), "the page");
    const answered = await browser.evaluate("performance.getEntriesByType('navigation')[0].responseStart");
    const text = (await browser.evaluate(firstText)) - answered;
    assert.ok(text < SLOW / 2, `first text ${text} ms after the site answered`);
  });

  test("opens this page in Express when there is a server for it", async (browser) => {
    const popup = (target) => target.url === `${ID}/popup.html`;
    const openPopup = async () => {
      await browser.inWorker("chrome.tabs.create({ url: 'popup.html', active: false }).then(({ id }) => id)");
      await until(() => browser.evaluate("document.querySelector('#today')?.textContent !== ''", popup).catch(() => false), "the popup");
      await sleep(300);
    };
    await browser.open("/form?a=1&b=2");
    await until(() => browser.evaluate("location.pathname === '/form' && document.readyState === 'complete'", (target) => target.url.startsWith(SITE)), "the page");
    await openPopup();
    assert.equal(await browser.evaluate("document.querySelector('#express').hidden", popup), true, "no server");
    await browser.evaluate("void setTimeout(close)", popup);

    browser.skymux.more = { mode: "relay", http_port: browser.skymux.port };
    await sleep(500);
    await openPopup();
    assert.equal(await browser.evaluate("document.querySelector('#express').hidden", popup), false);
    await browser.evaluate("void setTimeout(() => document.querySelector('#open-express').click())", popup);
    const wanted = `/page?url=${encodeURIComponent(`${SITE}/form?a=1&b=2`)}`;
    await until(() => browser.skymux.asked.includes(wanted), "the Express page");
  });

  // What is on top: a saved copy or the app itself.
  const onTop = `(() => {
    const host = document.documentElement.lastElementChild;
    if (host.localName !== "div" || host.style.visibility !== "visible") return { copy: false, title: document.querySelector("h1")?.textContent };
    const inside = chrome.dom.openOrClosedShadowRoot(host);
    const view = inside.querySelector("iframe").contentWindow;
    const [main, badge] = [view.document.querySelector("main"), view.document.querySelector("x-badge")];
    return {
      copy: true, title: main.querySelector("h1").textContent, label: inside.querySelector(".label").textContent,
      color: view.getComputedStyle(main).color, scroll: main.scrollTop, badge: badge && view.getComputedStyle(badge).display + " " + badge.shadowRoot.textContent,
    };
  })()`;
  async function openMail(browser) {
    await browser.inWorker("chrome.storage.local.set({ on: false })");
    await until(() => browser.inWorker("chrome.scripting.getRegisteredContentScripts({ ids: ['screens'] }).then((all) => all.length)"), "saved screens to be on");
    await browser.open("/mail/inbox");
    await until(() => browser.evaluate("document.querySelectorAll('main a').length === 30"), "the inbox");
    await sleep(1500);
    await browser.evaluate("document.querySelector('main').scrollTop = 200");
    await sleep(1500);
  }
  const real = (browser, title) =>
    until(async () => ((top) => !top.copy && top.title === title)(await browser.inExtension(onTop)), `the real "${title}"`);

  test("shows a screen of a web app from a copy when it is opened again, until the real one is there", async (browser) => {
    await openMail(browser);
    await browser.press('a[href="/mail/5"]');
    await sleep(400);
    assert.equal((await browser.inExtension(onTop)).copy, false, "nothing to show the first time");
    await real(browser, "Message number 5");
    await sleep(3500);

    const made = await browser.evaluate("made");
    await browser.evaluate("history.back()");
    await sleep(400);
    assert.deepEqual(await browser.inExtension(onTop), {
      copy: true, title: "Inbox", label: "Saved copy from less than a minute ago. Updating…", color: "rgb(10, 90, 60)", scroll: 200, badge: "inline 30 unread",
    });
    assert.equal(await browser.evaluate("document.querySelector('h1').textContent"), "Message number 5", "the app itself isn't touched");
    assert.equal(await browser.evaluate("made"), made, "nothing of the app runs in the copy");
    await real(browser, "Inbox");
    const asked = browser.requests.map(({ path }) => path).filter((path) => path.startsWith("/mail"));
    // The page asks for its style and its script side by side, so either can arrive first.
    assert.deepEqual([asked[0], ...asked.slice(1, 3).sort(), ...asked.slice(3)], ["/mail/inbox", "/mail.css", "/mail.js", "/mail-data/inbox", "/mail-data/5", "/mail-data/inbox"], "no request more than without");
  });

  test("shows no copy after something was deleted, and none of a screen that was changed", async (browser) => {
    await openMail(browser);
    await browser.press('a[href="/mail/5"]');
    await real(browser, "Message number 5");
    await sleep(3500);
    await browser.press("#star");
    await browser.press("#home");
    await sleep(400);
    assert.equal((await browser.inExtension(onTop)).title, "Inbox", "a copy of the other screen");
    await real(browser, "Inbox");
    await browser.press('a[href="/mail/5"]');
    await sleep(400);
    assert.equal((await browser.inExtension(onTop)).copy, false, "no copy of the starred message");
    await real(browser, "Message number 5");
    await browser.press("#delete");
    await browser.press("#home");
    await sleep(400);
    assert.equal((await browser.inExtension(onTop)).copy, false, "no copy after deleting");
  });

  test("says whose fault it is, and opens the page once the connection is back", async (browser) => {
    const prototype = (trouble) => browser.inWorker(`chrome.storage.local.set({ prototype: { trouble: "${trouble}" } })`);
    const isOurs = (target) => target.url.startsWith(`${ID}/trouble.html`);
    const cause = () => browser.evaluate("document.querySelector('#cause')?.textContent", isOurs);
    try {
      PAGES["/hangs-up"] = { serve: (request) => request.socket.destroy() };
      browser.skymux.more = { trouble: "none" };
      await browser.open("/");
      // Off by default: the browser's own page stays.
      await browser.open("/hangs-up");
      await sleep(1000);
      assert.equal((await browser.targets()).some(isOurs), false);

      await prototype("answer");
      await browser.open("/");
      await browser.open("/hangs-up");
      await until(async () => (await browser.targets()).some(isOurs), "our page");
      assert.equal(await until(cause, "the cause"), "news.test didn't open");
      assert.equal(await browser.evaluate("document.querySelector('#cause').getAttribute('role')", isOurs), "status");

      await prototype("return");
      browser.skymux.more = { trouble: "no_internet" };
      await browser.open("/");
      await browser.open("/hangs-up");
      await until(async () => (await browser.targets()).some(isOurs), "our page again");
      assert.equal(await until(cause, "the cause"), "This Wi-Fi has no internet right now");
      PAGES["/hangs-up"] = "<title>Back</title><p>Here it is.</p>";
      browser.skymux.more = { trouble: "none" };
      await until(() => browser.evaluate("document.title === 'Back'").catch(() => false), "the page by itself");
    } finally {
      browser.skymux.more = {};
      delete PAGES["/hangs-up"];
    }
  });
});
