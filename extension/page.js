// Runs in every https page. Finds likely next pages, and asks the browser to load one when
// background.js says the connection is free. The browser does the loading, so the pages stay
// encrypted and never pass through this extension.
(() => {
  const { safeLink, likelyNext, isPrivate } = globalThis.SkyMuxLinks;
  const MAX_PAGES = 2;
  const MAX_HOVERS = 6;
  const HOVER_MS = 200;
  const PEEK_MS = 65; // Every second link that is pointed at for this long gets clicked (instant.page).
  const MAX_PEEKS = 20;
  const SETTLE_MS = 1000;
  const send = (message) => chrome.runtime.sendMessage(message).catch(() => {});

  let port = null;
  let guesses = 0;
  let hovers = 0;
  let peeks = 0;
  let peekTimer, hoverTimer, settleTimer;
  let loaded = false;
  /** SkyMux is on and this site is allowed, as far as the last answer from background.js goes. */
  let ready = false;
  /** The connection answers so soon that pointing at a link leaves time to load the page behind it. */
  let quick = false;
  /** Address to its <script type="speculationrules">, oldest first. Removing one stops its load. */
  const rules = new Map();

  function addRule(kind, url) {
    const script = document.createElement("script");
    script.type = "speculationrules";
    script.textContent = JSON.stringify({ [kind]: [{ urls: [url], eagerness: "immediate" }] });
    document.documentElement.append(script);
    return script;
  }

  function start(url) {
    if (rules.has(url)) return;
    while (rules.size >= MAX_PAGES) stop(rules.keys().next().value);
    rules.set(url, addRule("prerender", url));
  }

  function stop(url) {
    rules.get(url)?.remove();
    rules.delete(url);
  }

  function connect() {
    if (port) return port;
    port = chrome.runtime.connect();
    port.onMessage.addListener(({ state, load, guessed, drop, loaded, close }) => {
      if (state) ({ ready, quick } = state);
      if (load) {
        start(load);
        if (guessed) guesses += 1;
        else hovers += 1;
      }
      if (drop) stop(drop);
      if (loaded) guess();
      if (close) {
        ready = false;
        for (const url of [...rules.keys()]) stop(url);
      }
    });
    port.onDisconnect.addListener(() => (port = null));
    return port;
  }

  function guess() {
    if (!loaded || guesses >= MAX_PAGES || document.visibilityState !== "visible" || isPrivate(document)) return;
    const urls = likelyNext(document).filter((url) => !rules.has(url));
    if (urls.length) connect().postMessage({ guess: urls });
  }

  function settle() {
    clearTimeout(settleTimer);
    settleTimer = setTimeout(guess, SETTLE_MS);
  }

  /** The address behind `link` if it may be loaded now. On a slow connection this page goes first. */
  const wanted = (link) => {
    if (!loaded && !quick) return null;
    const url = safeLink(link, location.href);
    return url && !rules.has(url) && !isPrivate(document) ? url : null;
  };

  /** Asks the site for the page itself, without its styles, scripts and pictures. */
  function peek(link) {
    const url = ready && quick && peeks < MAX_PEEKS && wanted(link);
    if (!url) return;
    peeks += 1;
    addRule("prefetch", url);
    connect().postMessage({ peek: true });
  }

  function open(link) {
    const url = wanted(link);
    if (!url) return;
    // Asking first would cost some of the moment that is left before the click.
    if (ready) start(url);
    connect().postMessage({ hover: url });
  }

  const linkAt = (event) => (event.pointerType !== "touch" && event.target.closest?.("a[href]")) || null;

  function watch() {
    connect().postMessage({ arrived: true });
    whenLoaded(() => {
      loaded = true;
      settle();
    });
    addEventListener("scroll", settle, { passive: true });
    document.addEventListener("visibilitychange", settle);
    let pointed = null;
    document.addEventListener(
      "pointerover",
      (event) => {
        const link = linkAt(event);
        if (link && link === pointed) return; // Moved to another part of the same link.
        pointed = link;
        clearTimeout(peekTimer);
        clearTimeout(hoverTimer);
        if (!link) return;
        peekTimer = setTimeout(peek, PEEK_MS, link);
        hoverTimer = setTimeout(() => hovers < MAX_HOVERS && open(link), HOVER_MS);
      },
      { passive: true },
    );
    // The click comes when the button is let go, a moment later.
    document.addEventListener(
      "pointerdown",
      (event) => {
        const link = linkAt(event);
        if (link && event.button === 0 && !(event.ctrlKey || event.metaKey || event.shiftKey || event.altKey)) open(link);
      },
      { passive: true, capture: true },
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
    document.addEventListener("prerenderingchange", () => (send({ ahead: "opened" }), watch()), { once: true });
  } else {
    // A page can also be opened while its first bytes are still on the way, before this script ran.
    if (performance.getEntriesByType("navigation")[0]?.activationStart > 0) send({ ahead: "opened", unseen: true });
    watch();
  }
})();
