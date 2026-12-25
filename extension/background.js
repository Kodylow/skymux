// Decides when a page may be loaded ahead: SkyMux is on, the connection is quiet, and guesses on
// this site have been paying off. Also counts what it cost.
//
// Also decides when videos.js keeps videos from starting by themselves.
//
// Site names and addresses are kept in memory only (storage.session). What reaches the disk is the
// five switches and today's totals.

import { finishDownloads } from "./downloads.js";

const STATUS_URL = "http://127.0.0.1:19840/status";
const QUIET_MS = 1500; // Longer than a satellite round trip, or a reply on its way looks like silence.
const QUIET_BYTES = 8 * 1024;
const WAIT_FOR_QUIET_MS = 45_000;
const TICK_MS = 1000;
const LOAD_LIMIT_MS = 90_000;
const SILENCE_LIMIT_MS = 10_000;
const PAGE_LIMIT_BYTES = 8 * 1024 * 1024;
const WRONG_GUESSES_ALLOWED = 4; // Pages in a row on one site where the guess was not opened.
const REMEMBERED_PAGES = 300;

const SLOW_MS = 200; // Round trip from which it is worth showing something before the real page is there.
const PEEK_MS = 1000; // Long enough for one page without its pictures on a quick connection.

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const now = () => Date.now();

/** What SkyMux says about the connection, or null while it is off. */
async function status() {
  try {
    const reply = await fetch(STATUS_URL, { cache: "no-store", signal: AbortSignal.timeout(1000) });
    const state = reply.ok ? await reply.json() : null;
    return state?.healthy_carriers > 0 ? state : null;
  } catch {
    return null;
  }
}

/** Bytes SkyMux has received since it started, or null while it is off. */
const received = async () => (await status())?.bytes_rx ?? null;

// One change at a time, so two messages can't overwrite each other's update.
let queue = Promise.resolve();
const oneAtATime = (work) => (queue = queue.then(work, work));

/**
 * What this browser session has seen:
 * - `read`: pages already opened, which are not worth guessing again
 * - `ready`: pages loaded ahead and not opened yet, as { tab, url, site, guessed }
 * - `wrong`: site to wrong guesses in a row
 * - `swaps`: sites that change pages by themselves, so a page loaded ahead is never used
 */
const session = async () => ({
  read: [],
  ready: [],
  wrong: {},
  swaps: {},
  ...(await chrome.storage.session.get(["read", "ready", "wrong", "swaps"])),
});

function changeSession(change) {
  return oneAtATime(async () => {
    const state = await session();
    change(state);
    state.read = state.read.slice(-REMEMBERED_PAGES);
    state.ready = state.ready.slice(-REMEMBERED_PAGES);
    await chrome.storage.session.set(state);
  });
}

async function settings() {
  const saved = await chrome.storage.local.get({ on: true, wordsFirst: true, savedScreens: true, holdVideos: true, offSites: [], totals: null });
  const day = new Date().toDateString();
  if (saved.totals?.day !== day) saved.totals = { day, loaded: 0, opened: 0, bytes: 0 };
  return saved;
}

function count(change) {
  return oneAtATime(async () => {
    const { totals } = await settings();
    for (const [name, amount] of Object.entries(change)) totals[name] += amount;
    await chrome.storage.local.set({ totals });
  });
}

const withoutHash = (url) => url.split("#")[0];
const siteOf = (url) => new URL(url).host;

/** Adds, updates or removes a script that has to be there before a page starts. */
async function keepScript(script, wanted) {
  const [registered] = await chrome.scripting.getRegisteredContentScripts({ ids: [script.id] });
  if (wanted) await chrome.scripting[registered ? "updateContentScripts" : "registerContentScripts"]([script]);
  else if (registered) await chrome.scripting.unregisterContentScripts({ ids: [script.id] });
}

/** Chooses what runs on the pages opened from now on, while SkyMux is on. */
function updateScripts() {
  return oneAtATime(async () => {
    const { wordsFirst, savedScreens, holdVideos, offSites } = await settings();
    const skymux = await status();
    const everywhere = {
      matches: ["https://*/*"],
      excludeMatches: offSites.map((site) => `https://${site}/*`),
      runAt: "document_start",
      persistAcrossSessions: false,
    };
    const videos = { ...everywhere, id: "videos", js: ["videos.js"], allFrames: true, world: "MAIN" };
    await keepScript(videos, holdVideos && skymux !== null);
    const slow = skymux?.avg_rtt_ms >= SLOW_MS;
    const screens = { ...everywhere, id: "screens", js: ["links.js", "screens.js"] };
    await keepScript(screens, savedScreens && slow);
    const words = { ...everywhere, id: "words", js: ["words.js"] };
    await keepScript(words, wordsFirst && slow);
  });
}
updateScripts();
// SkyMux may have been turned on, or the Wi-Fi changed, since the last page. The site's reply takes
// far longer than asking SkyMux, so what is chosen now still counts for the page that is starting.
chrome.webNavigation.onBeforeNavigate.addListener(({ frameId }) => frameId === 0 && updateScripts());

const ports = new Set();
/** Pages loading ahead right now, oldest first. */
const loading = new Set();

function tell(port, message) {
  try {
    port.postMessage(message);
  } catch {
    // The reader has already left that page.
  }
}

function finish(page) {
  loading.delete(page);
  // Pages that didn't come through SkyMux are missing from its counter. Use the browser's own size.
  if (page.size > page.bytes) count({ bytes: page.size - page.bytes });
  tell(page.port, { loaded: page.url });
}

function cancel(page) {
  loading.delete(page);
  changeSession((state) => (state.ready = state.ready.filter(({ tab, url }) => tab !== page.tab || url !== page.url)));
  tell(page.port, { drop: page.url });
}

// Bytes that arrive while a page loads ahead are counted as its cost. A guess only starts on a quiet
// connection, so there is little else to count, and anything else makes the total too high, never
// too low.
let metering = false;
async function meter() {
  if (metering) return;
  metering = true;
  let last = await received();
  while (loading.size) {
    await sleep(TICK_MS);
    const bytes = await received();
    const used = bytes === null || last === null ? 0 : Math.max(0, bytes - last);
    last = bytes ?? last;
    if (used) await count({ bytes: used });
    const newest = [...loading].at(-1);
    if (newest) newest.bytes += used;
    const quiet = used < QUIET_BYTES;
    for (const page of [...loading]) {
      if (!quiet) page.heard = now();
      if (page.loadedAt && (quiet || now() - page.loadedAt > SILENCE_LIMIT_MS)) finish(page);
      else if (
        page.bytes > PAGE_LIMIT_BYTES ||
        now() - page.since > LOAD_LIMIT_MS ||
        now() - page.heard > SILENCE_LIMIT_MS
      )
        cancel(page);
    }
    await chrome.storage.session.set({ awake: now() }); // Keeps this worker running until the loop ends.
  }
  metering = false;
}

function load(port, url, guessed) {
  const tab = port.sender.tab.id;
  // What the reader points at matters more than a page that is still loading.
  for (const page of [...loading]) cancel(page);
  loading.add({ url, tab, port, bytes: 0, size: 0, since: now(), heard: now(), loadedAt: 0 });
  changeSession(({ ready }) => ready.push({ tab, url, site: siteOf(url), guessed }));
  tell(port, { load: url, guessed });
  meter();
}

async function allowed(site) {
  const { on, offSites } = await settings();
  return on && !offSites.includes(site) && !(await session()).swaps[site];
}

/** Waits for a quiet connection, then loads the first of `urls` that hasn't been read. */
async function guess(port, urls) {
  const mine = (port.guess = {});
  const stillWanted = () => ports.has(port) && port.guess === mine;
  const site = siteOf(port.sender.url);
  if (!(await allowed(site))) return;
  await queue;
  const { read, wrong } = await session();
  const url = urls.find((candidate) => !read.includes(candidate));
  if (!url || (wrong[site] ?? 0) >= WRONG_GUESSES_ALLOWED) return;

  // A page nobody opens isn't worth the mobile data that someone added to weak Wi-Fi.
  if ((await status())?.extra_network?.on) return;

  const giveUp = now() + WAIT_FOR_QUIET_MS;
  let before = await received();
  while (now() < giveUp) {
    await sleep(QUIET_MS);
    const after = await received();
    if (!stillWanted() || !(await allowed(site))) return;
    // One late answer happens on a busy computer. After two, SkyMux is off.
    if (after === null && before === null) return;
    if (after !== null && before !== null && after - before < QUIET_BYTES && !loading.size) return load(port, url, true);
    before = after;
  }
}

async function hover(port, url) {
  if (!(await allowed(siteOf(url))) || (await received()) === null) tell(port, { close: true });
  else if (ports.has(port)) load(port, url, false);
}

/** Tells a page whether it may load what the reader points at without asking first. */
async function describe(port) {
  const ready = await allowed(siteOf(port.sender.url));
  const skymux = await status();
  const quick = skymux?.avg_rtt_ms < SLOW_MS && !skymux.extra_network?.on;
  tell(port, { state: { ready: ready && skymux !== null, quick } });
}

/** Counts what a page fetched without its pictures cost. While a page loads, meter() does. */
async function peeked() {
  if (metering) return;
  const before = await received();
  await sleep(PEEK_MS);
  const after = await received();
  if (!metering && before !== null && after > before) count({ bytes: after - before });
}

/** A tab moved to a new page. Guesses still waiting there were wrong. */
function arrived(tab, url) {
  return changeSession((state) => {
    state.read.push(url);
    const missed = new Set(state.ready.filter((page) => page.tab === tab && page.guessed).map((page) => page.site));
    for (const site of missed) state.wrong[site] = (state.wrong[site] ?? 0) + 1;
    state.ready = state.ready.filter((page) => page.tab !== tab);
  });
}

chrome.runtime.onConnect.addListener((port) => {
  ports.add(port);
  const { tab, url } = port.sender;
  port.onMessage.addListener(async (message) => {
    if (message.arrived) {
      describe(port);
      await arrived(tab.id, withoutHash(url));
      updateScripts();
    }
    if (message.guess) guess(port, message.guess);
    if (message.hover) hover(port, message.hover);
    if (message.peek) peeked();
    if (message.swapsPages) {
      tell(port, { close: true });
      changeSession(({ swaps }) => (swaps[siteOf(url)] = true));
    }
  });
  port.onDisconnect.addListener(() => {
    ports.delete(port);
    for (const page of loading) if (page.port === port) loading.delete(page);
  });
});

chrome.runtime.onMessage.addListener((message, sender) => {
  if (!message.ahead || !sender.tab) return;
  const tab = sender.tab.id;
  const url = withoutHash(sender.url);
  if (message.ahead === "opened") {
    changeSession((state) => {
      state.read.push(url);
      // A redirect changes the address, so fall back to the last page loaded for this tab.
      const pages = state.ready.filter((page) => page.tab === tab);
      const page = pages.find((page) => page.url === url) ?? pages.at(-1);
      if (!page) return; // The site loads pages ahead by itself.
      state.ready = state.ready.filter((other) => other.tab !== tab);
      state.wrong[page.site] = 0;
      count({ opened: 1, loaded: message.unseen ? 1 : 0 });
    });
    return;
  }
  const mine = [...loading].filter((page) => page.tab === tab);
  const page = mine.find((page) => page.url === url) ?? mine.at(-1);
  if (!page) return;
  if (message.ahead === "started") count({ loaded: 1 });
  if (message.ahead === "loaded") Object.assign(page, { size: message.bytes, loadedAt: now() });
});

// Someone signed out, in or changed something on a site. Its other tabs may hold copies from before.
chrome.runtime.onMessage.addListener(async (message, sender) => {
  if (!message.forget || !sender.tab) return;
  // Accounts often have an address of their own. Forgetting too much does no harm.
  const family = siteOf(sender.url).split(":")[0].split(".").slice(-2).join(".");
  for (const { id } of await chrome.tabs.query({ url: `https://*.${family}/*` })) {
    if (id !== sender.tab.id) chrome.tabs.sendMessage(id, { forget: true }).catch(() => {});
  }
});

// Turning it off stops what is loading, not only what would come next.
chrome.storage.onChanged.addListener(async (changes, area) => {
  if (area !== "local") return;
  if (changes.wordsFirst || changes.savedScreens || changes.holdVideos || changes.offSites) updateScripts();
  if (!(changes.on || changes.offSites)) return;
  for (const port of ports) {
    if (await allowed(siteOf(port.sender.url))) continue;
    for (const page of loading) if (page.port === port) loading.delete(page);
    tell(port, { close: true });
  }
});

finishDownloads(async () => (await received()) !== null);
