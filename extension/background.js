// Decides when a page may be loaded ahead: SkyMux is on, the connection is quiet, and guesses on
// this site have been paying off. Also counts what it cost.
//
// Also decides when videos.js keeps videos from starting by themselves.
//
// Site names and addresses are kept in memory only (storage.session). What reaches the disk is the
// five switches and today's totals.

import { finishDownloads } from "./downloads.js";
import { explainFailures } from "./faults.js";
import { holdPictures } from "./hold.js";

// Saying who asks keeps browsers on SkyMux without a relay, where they would leave it on far links.
const STATUS_URL = "http://127.0.0.1:19840/status?from=extension";
const QUIET_MS = 1500; // Longer than a satellite round trip, or a reply on its way looks like silence.
const QUIET_BYTES = 8 * 1024;
const WAIT_FOR_QUIET_MS = 45_000;
const TICK_MS = 1000;
const LOAD_LIMIT_MS = 90_000;
const SILENCE_LIMIT_MS = 10_000;
const PAGE_LIMIT_BYTES = 8 * 1024 * 1024;
const WORDS_LIMIT_BYTES = 3 * 1024 * 1024; // For all pages of which only the words are loaded at a time.
const WORDS_WAIT_MS = 6000; // Some pages never go quiet, and the words of the next ones are small.
const WRONG_GUESSES_ALLOWED = 4; // Pages in a row on one site where the guess was not opened.
const REFUSALS_ALLOWED = 2; // Some sites refuse to be loaded ahead. A click then waits for that answer first.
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
 * - `ready`: pages loaded ahead, or only their words, and not opened yet, as { tab, url, site, guessed }
 * - `wrong`: site to wrong guesses in a row
 * - `refused`: site to pages in a row that it didn't let the browser load ahead
 * - `swaps`: sites that change pages by themselves, so a page loaded ahead is never used
 */
const session = async () => ({
  read: [],
  ready: [],
  wrong: {},
  refused: {},
  swaps: {},
  ...(await chrome.storage.session.get(["read", "ready", "wrong", "refused", "swaps"])),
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
  const saved = await chrome.storage.local.get({ on: true, wordsFirst: true, savedScreens: true, holdVideos: true, offSites: [], prototype: null, totals: null });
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

/** Which sites' pictures don't wait, or null while none do. */
let picturesWait = null;

/** Chooses what runs on the pages opened from now on, while SkyMux is on. */
function updateScripts() {
  return oneAtATime(async () => {
    const { wordsFirst, savedScreens, holdVideos, offSites, prototype } = await settings();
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
    const pictures = { ...everywhere, id: "pictures", js: ["pictures.js"] };
    picturesWait = prototype?.words === "pictures" && slow ? { offSites } : null;
    await keepScript(pictures, picturesWait !== null);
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
  tell(page.port, { loaded: true });
}

function cancel(page) {
  loading.delete(page);
  const urls = page.words ?? [page.url];
  changeSession((state) => (state.ready = state.ready.filter(({ tab, url }) => tab !== page.tab || !urls.includes(url))));
  tell(page.port, page.words ? { dropWords: urls } : { drop: page.url });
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
        page.bytes > (page.words ? WORDS_LIMIT_BYTES : PAGE_LIMIT_BYTES) ||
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
  for (const page of [...loading]) if (!page.words) cancel(page);
  loading.add({ url, tab, port, bytes: 0, size: 0, since: now(), heard: now(), loadedAt: 0 });
  changeSession(({ ready }) => ready.push({ tab, url, site: siteOf(url), guessed }));
  tell(port, { load: url, guessed });
  meter();
}

async function allowed(site) {
  const { on, offSites } = await settings();
  const { swaps, refused } = await session();
  return on && !offSites.includes(site) && !swaps[site] && !(refused[site] >= REFUSALS_ALLOWED);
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

  if (await quiet(WAIT_FOR_QUIET_MS, async () => stillWanted() && (await allowed(site)), () => !loading.size)) load(port, url, true);
}

/**
 * Waits until little arrives, and gives up after `limitMs`, when it's no longer `wanted`, or when SkyMux
 * is off. Never says yes while SkyMux adds mobile data to weak Wi-Fi: a page nobody opens isn't worth it.
 */
async function quiet(limitMs, wanted, isFree = () => true, goAnyway = false) {
  const giveUp = now() + limitMs;
  let before = await status();
  while (true) {
    await sleep(QUIET_MS);
    const after = await status();
    if (!(await wanted())) return false;
    // One late answer happens on a busy computer. After two, SkyMux is off.
    if (after === null && before === null) return false;
    if (after?.extra_network?.on) return false;
    const isLate = now() >= giveUp;
    if (after !== null && isFree() && (before !== null && after.bytes_rx - before.bytes_rx < QUIET_BYTES || (isLate && goAnyway))) return true;
    if (isLate) return false;
    before = after;
  }
}

/**
 * Loads only the words of several pages: each page itself, without what belongs to it. words.js shows
 * them the moment one is opened, so on a slow connection a right guess needn't be the first one.
 */
async function loadWords(port, urls) {
  const mine = (port.words = {});
  const { wordsFirst } = await settings();
  const site = siteOf(port.sender.url);
  if (!wordsFirst || !(await allowed(site))) return;
  const state = await status();
  if (!(state?.avg_rtt_ms >= SLOW_MS)) return;
  await queue;
  const { read, ready, wrong } = await session();
  const tab = port.sender.tab.id;
  const fresh = urls.filter((url) => !read.includes(url) && !ready.some((page) => page.tab === tab && page.url === url));
  if (!fresh.length || (wrong[site] ?? 0) >= WRONG_GUESSES_ALLOWED) return;
  if (!(await quiet(WORDS_WAIT_MS, async () => ports.has(port) && port.words === mine && (await settings()).wordsFirst && (await allowed(site)), undefined, true))) return;
  const page = { words: fresh, tab, port, bytes: 0, size: 0, since: now(), heard: now(), loadedAt: 0 };
  loading.add(page);
  setTimeout(() => (page.loadedAt = now()), 3 * state.avg_rtt_ms);
  changeSession((state) => state.ready.push(...fresh.map((url) => ({ tab, url, site, guessed: true, words: true }))));
  count({ loaded: fresh.length });
  tell(port, { words: fresh });
  meter();
}

async function hover(port, url) {
  if (!(await allowed(siteOf(url))) || (await received()) === null) tell(port, { drop: url });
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

/** A tab moved to a new page, for which the browser `asked` the site. Guesses still waiting there were wrong. */
function arrived(tab, url, asked) {
  return changeSession((state) => {
    state.read.push(url);
    // The right page, but the browser had to ask for it again.
    const page = state.ready.find((page) => page.tab === tab && page.url === url);
    if (page && asked) state.refused[page.site] = (state.refused[page.site] ?? 0) + 1;
    if (page) state.wrong[page.site] = 0;
    if (page) return (state.ready = state.ready.filter((other) => other.tab !== tab));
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
      await arrived(tab.id, withoutHash(url), message.asked);
      updateScripts();
    }
    if (message.guess) guess(port, message.guess);
    if (message.words) loadWords(port, message.words);
    if (message.hover) hover(port, message.hover);
    if (message.peek) peeked();
    // Mobile data may have been added since, or SkyMux turned off.
    if (message.hover || message.peek) describe(port);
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
      state.refused[page.site] = 0;
      count({ opened: 1, loaded: message.unseen && !page.words ? 1 : 0 });
    });
    return;
  }
  const mine = [...loading].filter((page) => page.tab === tab);
  const page = mine.find((page) => page.url === url) ?? mine.at(-1);
  if (!page) return;
  // Its words may have been loaded before, and counted then.
  if (message.ahead === "started") {
    session().then(({ ready }) => ready.some((one) => one.words && one.tab === tab && one.url === page.url) || count({ loaded: 1 }));
  }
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
  if (changes.prototype || changes.wordsFirst || changes.savedScreens || changes.holdVideos || changes.offSites) updateScripts();
  if (changes.wordsFirst?.newValue === false) for (const page of [...loading]) if (page.words) cancel(page);
  if (!(changes.on || changes.offSites)) return;
  for (const port of ports) {
    if (await allowed(siteOf(port.sender.url))) continue;
    for (const page of loading) if (page.port === port) loading.delete(page);
    tell(port, { close: true });
  }
});

explainFailures(async () => (await settings()).prototype?.trouble);
holdPictures((site) => picturesWait !== null && !picturesWait.offSites.includes(site));
finishDownloads(async () => (await received()) !== null);
