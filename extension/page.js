// Runs in every https page. Finds likely next pages, and asks the browser to load one when
// background.js says the connection is free. The browser does the loading, so the pages stay
// encrypted and never pass through this extension.
(() => {
  const { safeLink, likelyNext, onScreen, isSignedIn, isPrivate } = globalThis.SkyMuxLinks;
  const MAX_PAGES = 2;
  const MAX_HOVERS = 6;
  const HOVER_MS = 120; // The browser starts at 200 ms, if it has the rule by then.
  const PAGES_OF_WORDS = 12; // At a time. Only the page itself, without its pictures, styles and scripts.
  const MOST_PAGES_OF_WORDS = 36;
  const SETTLE_MS = 1000;
  const send = (message) => chrome.runtime.sendMessage(message).catch(() => {});

  let port = null;
  let guesses = 0;
  let hovers = 0;
  let hoverTimer, settleTimer;
  /** Address to its <script type="speculationrules">, oldest first. Removing one stops its load. */
  const rules = new Map();

  /** Pages of which only the words are loaded ahead: address to <script type="speculationrules">. */
  const words = new Map();

  function addRule(rule) {
    const script = document.createElement("script");
    script.type = "speculationrules";
    script.textContent = JSON.stringify(rule);
    document.documentElement.append(script);
    return script;
  }

  /**
   * A click while a page is on its way waits for it. If its first bytes take longer than a second, the
   * browser gives up on an "immediate" one and asks again, so the click takes a second longer than
   * without us. It has patience with a "moderate" one, which it starts itself once the pointer rests there.
   */
  function start(url, eagerness) {
    if (rules.has(url)) return;
    while (rules.size >= MAX_PAGES) stop(rules.keys().next().value);
    rules.set(url, addRule({ prerender: [{ urls: [url], eagerness }] }));
  }

  function stop(url) {
    rules.get(url)?.remove();
    rules.delete(url);
  }

  function forgetWords() {
    for (const script of words.values()) script.remove();
    words.clear();
  }

  function connect() {
    if (port) return port;
    port = chrome.runtime.connect();
    port.onMessage.addListener(({ load, guessed, drop, dropWords, loaded, close, words: urls }) => {
      if (urls) for (const url of urls) if (!words.has(url)) words.set(url, addRule({ prefetch: [{ urls: [url], eagerness: "immediate" }] }));
      if (load) {
        start(load, guessed ? "immediate" : "moderate");
        if (guessed) guesses += 1;
        else hovers += 1;
      }
      if (drop) stop(drop);
      for (const url of dropWords ?? []) words.get(url)?.remove();
      if (loaded) guess();
      if (close) {
        for (const url of [...rules.keys()]) stop(url);
        forgetWords();
      }
    });
    port.onDisconnect.addListener(() => (port = null));
    return port;
  }

  function guess() {
    if (document.visibilityState !== "visible") return;
    if (words.size < MOST_PAGES_OF_WORDS && !isSignedIn(document)) {
      const near = onScreen(document, PAGES_OF_WORDS).filter((url) => !words.has(url) && !rules.has(url));
      if (near.length) connect().postMessage({ words: near.slice(0, MOST_PAGES_OF_WORDS - words.size) });
    }
    if (guesses >= MAX_PAGES) return;
    const urls = likelyNext(document).filter((url) => !rules.has(url));
    if (urls.length) connect().postMessage({ guess: urls });
  }

  function settle() {
    clearTimeout(settleTimer);
    settleTimer = setTimeout(guess, SETTLE_MS);
  }

  function watch() {
    const { type, deliveryType, activationStart } = performance.getEntriesByType("navigation")[0] ?? {};
    connect().postMessage({ arrived: true, asked: type === "navigate" && deliveryType === "" && !activationStart });
    if (isPrivate(document)) return;
    addEventListener("scroll", settle, { passive: true });
    document.addEventListener("visibilitychange", settle);
    document.addEventListener(
      "pointerover",
      (event) => {
        clearTimeout(hoverTimer);
        const link = event.pointerType !== "touch" && event.target.closest?.("a[href]");
        if (!link) return;
        hoverTimer = setTimeout(() => {
          const url = safeLink(link, location.href);
          if (url && !rules.has(url) && hovers < MAX_HOVERS) connect().postMessage({ hover: url });
        }, HOVER_MS);
      },
      { passive: true },
    );
    // The browser drops loaded pages when this one is left, and it can come back from the cache.
    addEventListener("pageshow", ({ persisted }) => {
      if (!persisted) return;
      for (const url of [...rules.keys()]) stop(url);
      forgetWords();
      connect().postMessage({ arrived: true });
      settle();
    });
    // Some sites swap the page themselves on a click, so a page loaded ahead is never used.
    const path = location.pathname;
    globalThis.navigation?.addEventListener("currententrychange", () => {
      if (location.pathname !== path) connect().postMessage({ swapsPages: true });
    });
    settle();
  }

  const whenLoaded = (run) =>
    document.readyState === "complete" ? run() : addEventListener("load", run, { once: true });

  if (document.prerendering) {
    // This copy is being loaded ahead. Say how far it got, then act as a normal page once opened.
    const size = () =>
      ["navigation", "resource"]
        .flatMap((type) => performance.getEntriesByType(type))
        .reduce((sum, entry) => sum + entry.transferSize, 0);
    send({ ahead: "started" });
    whenLoaded(() => document.prerendering && send({ ahead: "loaded", bytes: size() }));
    document.addEventListener("prerenderingchange", () => (send({ ahead: "opened" }), whenLoaded(watch)), { once: true });
  } else {
    // A page can also be opened while its first bytes are still on the way, before this script ran.
    const [opened] = performance.getEntriesByType("navigation");
    if (opened?.activationStart > 0) send({ ahead: "opened", unseen: true });
    else if (opened?.deliveryType === "navigational-prefetch") send({ ahead: "opened" });
    whenLoaded(watch);
  }
})();
