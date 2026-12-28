// Runs in every https page. Finds likely next pages, and asks the browser to load one when
// background.js says the connection is free. The browser does the loading, so the pages stay
// encrypted and never pass through this extension.
(() => {
  const { safeLink, likelyNext, onScreen, isSignedIn, isMessage, isPrivate } = globalThis.SkyMuxLinks;
  const MAX_PAGES = 2;
  const MAX_HOVERS = 6;
  const HOVER_MS = 120; // The browser starts at 200 ms, if it has the rule by then.
  const PEEK_MS = 65; // Every second link that is pointed at for this long gets clicked (instant.page).
  const PEEK_ANSWER_MS = 500; // The browser asks a slower site again when the click comes, see `start`.
  const MAX_PEEKS = 20;
  const PAGES_OF_WORDS = 12; // At a time. Only the page itself, without its pictures, styles and scripts.
  const MOST_PAGES_OF_WORDS = 36;
  const SETTLE_MS = 1000;
  const send = (message) => chrome.runtime.sendMessage(message).catch(() => {});
  // A page that says why nothing opens must not take the place of a form on its way.
  addEventListener("formdata", () => send({ sendsForm: true }), true);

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
    port.onMessage.addListener(({ state, load, guessed, drop, dropWords, loaded, close, words: urls }) => {
      if (state) ({ ready, quick } = state);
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
        ready = false;
        for (const url of [...rules.keys()]) stop(url);
        forgetWords();
      }
    });
    port.onDisconnect.addListener(() => (port = null));
    return port;
  }

  function guess() {
    if (!loaded || isPrivate(document) || document.visibilityState !== "visible") return;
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

  /** The address behind `link` if it may be loaded now. On a slow connection this page goes first. */
  const wanted = (link) => {
    if (!loaded && !quick) return null;
    const url = safeLink(link, location.href);
    return url && !rules.has(url) && !isPrivate(document) ? url : null;
  };

  /** Asks the site for the page itself, without its styles, scripts and pictures. */
  function peek(link) {
    const url = ready && quick && peeks < MAX_PEEKS && wanted(link);
    if (!url || words.has(url) || isMessage(url) || isSignedIn(document)) return;
    const [{ requestStart, responseStart }] = performance.getEntriesByType("navigation");
    if (responseStart - requestStart > PEEK_ANSWER_MS) return;
    peeks += 1;
    words.set(url, addRule({ prefetch: [{ urls: [url], eagerness: "immediate" }] }));
    connect().postMessage({ peek: true });
  }

  function open(link, eagerness) {
    const url = wanted(link);
    if (!url) return;
    // Asking first would cost some of the moment that is left before the click.
    if (ready) start(url, eagerness);
    connect().postMessage({ hover: url });
  }

  const linkAt = (event) => (event.pointerType !== "touch" && event.target.closest?.("a[href]")) || null;

  function watch(told = Promise.resolve()) {
    const { type, deliveryType, activationStart } = performance.getEntriesByType("navigation")[0] ?? {};
    const asked = type === "navigate" && deliveryType === "" && !activationStart;
    // After "opened", or background.js takes the page that was opened for a wrong guess.
    told.then(() => connect().postMessage({ arrived: true, asked }));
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
        hoverTimer = setTimeout(() => hovers < MAX_HOVERS && open(link, "moderate"), HOVER_MS);
      },
      { passive: true },
    );
    // The click comes when the button is let go, a moment later. That gains nothing on a slow connection.
    document.addEventListener(
      "pointerdown",
      (event) => {
        const link = quick && linkAt(event);
        if (link && event.button === 0 && !(event.ctrlKey || event.metaKey || event.shiftKey || event.altKey)) open(link, "immediate");
      },
      { passive: true, capture: true },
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
    document.addEventListener("prerenderingchange", () => watch(send({ ahead: "opened" })), { once: true });
  } else {
    // A page can also be opened while its first bytes are still on the way, before this script ran.
    const [opened] = performance.getEntriesByType("navigation");
    if (opened?.activationStart > 0) watch(send({ ahead: "opened", unseen: true }));
    else if (opened?.deliveryType === "navigational-prefetch") watch(send({ ahead: "opened" }));
    else watch();
  }
})();
