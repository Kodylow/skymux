import assert from "node:assert/strict";
import { describe, test as nodeTest } from "node:test";
import { chromePath, sleep, start, until } from "./browser.mjs";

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
  "/slow.css": slow("text/css", "#first { color: rgb(1, 2, 3) }"),
  "/slow.js": slow("text/javascript", "document.documentElement.dataset.styles = document.styleSheets.length"),
  "/": HOME,
  "/strict": { body: HOME, headers: { "content-security-policy": "default-src 'none'; script-src 'self'" } },
  "/form": HOME + "<input type=password>",
  "/swaps": HOME + `<script>document.addEventListener("click", (e) => { e.preventDefault(); history.pushState(0, "", e.target.href); });</script>`,
  "/big-story": story("Big story"),
  "/second-story": story("Second story"),
  "/third-story": story("Third story"),
  "/small-link": { body: story("Small link"), wait: 1500 },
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

  test("loads the link under the pointer, and leaves pages with a password box alone", async (browser) => {
    const pointAt = "document.querySelector('#small').dispatchEvent(new PointerEvent('pointerover', { bubbles: true }))";
    await browser.open("/form");
    await sleep(1500);
    await browser.evaluate(pointAt);
    await sleep(3500);
    assert.deepEqual(browser.early(), []);
    await browser.open("/");
    await until(() => browser.evaluate("location.pathname === '/' && document.readyState === 'complete'"), "the front page");
    await sleep(300);
    await browser.evaluate(pointAt);
    await until(() => browser.early()[0] === "/small-link", "the link under the pointer");

    // Opened before its first bytes arrive, it still counts as a right guess.
    await browser.click("#small");
    await until(async () => (await browser.totals())?.opened === 1, "the count of opened pages");
    assert.equal((await browser.totals()).loaded, 1);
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
  const wordsAreOn = (browser) => browser.inWorker("chrome.scripting.getRegisteredContentScripts().then((all) => all.length)");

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
});
