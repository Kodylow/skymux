// Runs in every https page. Finds likely next pages, and asks the browser to load one when
// background.js says the connection is free. The browser does the loading, so the pages stay
// encrypted and never pass through this extension.
(() => {
  const { safeLink, likelyNext, isPrivate } = globalThis.SkyMuxLinks;
  const MAX_PAGES = 2;
  const MAX_HOVERS = 6;
  const HOVER_MS = 200;
  const SETTLE_MS = 1000;
  const send = (message) => chrome.runtime.sendMessage(message).catch(() => {});

  let port = null;
  let guesses = 0;
  let hovers = 0;
  let hoverTimer, settleTimer;
  /** Address to its <script type="speculationrules">, oldest first. Removing one stops its load. */
  const rules = new Map();

  function start(url) {
    if (rules.has(url)) return;
    while (rules.size >= MAX_PAGES) stop(rules.keys().next().value);
    const script = document.createElement("script");
    script.type = "speculationrules";
    script.textContent = JSON.stringify({ prerender: [{ urls: [url], eagerness: "immediate" }] });
    document.documentElement.append(script);
    rules.set(url, script);
  }

  function stop(url) {
    rules.get(url)?.remove();
    rules.delete(url);
  }

  function connect() {
    if (port) return port;
    port = chrome.runtime.connect();
    port.onMessage.addListener(({ load, guessed, drop, loaded, close }) => {
      if (load) {
        start(load);
        if (guessed) guesses += 1;
        else hovers += 1;
      }
      if (drop) stop(drop);
      if (loaded) guess();
      if (close) for (const url of [...rules.keys()]) stop(url);
    });
    port.onDisconnect.addListener(() => (port = null));
    return port;
  }

  function guess() {
    if (guesses >= MAX_PAGES || document.visibilityState !== "visible") return;
    const urls = likelyNext(document).filter((url) => !rules.has(url));
    if (urls.length) connect().postMessage({ guess: urls });
  }

  function settle() {
    clearTimeout(settleTimer);
    settleTimer = setTimeout(guess, SETTLE_MS);
  }

  function watch() {
    connect().postMessage({ arrived: true });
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
    if (performance.getEntriesByType("navigation")[0]?.activationStart > 0) send({ ahead: "opened", unseen: true });
    whenLoaded(watch);
  }
})();
