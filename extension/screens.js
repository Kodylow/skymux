// Shows a screen of a web app the moment it is opened again, from a copy of how it looked last time,
// until the app has the real one. background.js turns this on only on a slow connection.
//
// The app never gets old data from here: the copy lies on top of the page and nothing in it runs, so
// all it can do is show and scroll. A copy says how old it is. Copies stay in this page's memory and go
// when it is closed or loaded again. The site gets no request because of them, except for a style sheet
// or picture that the browser did not keep.
(() => {
  const { PRIVATE_FIELD, actsItself, isAction, isSensitive } = globalThis.SkyMuxLinks;
  if (top !== self || document.contentType !== "text/html" || !globalThis.navigation) return;

  const KEPT_SCREENS = 20;
  const KEPT_MS = 30 * 60_000;
  const MOST_NODES = 12_000;
  const MOST_CANVAS_PIXELS = 8e6;
  const QUIET_MS = 500; // Without changes for this long, a screen counts as finished.
  const NEVER_QUIET_MS = 5_000; // Clocks and tickers must not keep a screen from being copied.
  const APP_HEAD_START_MS = 150; // Many apps show what they still have by themselves.
  const LOOK_MS = 100;
  const DIFFERENT_MS = 2_500; // Longer than a satellite round trip, or waiting looks like the end.
  const GIVE_UP_MS = 15_000;
  const ACCEPTED_MS = 30_000; // An app may show a message as sent before the site has it.
  const TYPING_MS = 1_000; // Someone typing into a copy goes on for a moment when it is gone.
  const NOT_OPENED_MS = 6_000; // The address didn't change, so the link did something else.
  const FEWEST_NEWS = 3; // With less than this to show, a copy is only an empty frame.

  /** Address to { body, attributes, styles, texts, scrolls, page, at }, least recently copied first. */
  const screens = new Map();
  let shown = null;
  let changedAt = performance.now();
  let copiedAt = 0;
  let movedAt = -Infinity; // When the address last changed.
  let isCopied = false;
  let touchedAt = -Infinity; // When the person last did more than read and open links.
  let copyTimer = 0;
  let typedAt = -Infinity; // The last key pressed in a copy, or right after one.
  let isAsking = false; // For a password or a card number.

  // ---- Copying ----

  /** Every piece of text under `root`, shadow roots included. */
  function textsOf(root, found = new Set()) {
    const walk = document.createTreeWalker(root, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT);
    while (walk.nextNode()) {
      const node = walk.currentNode;
      if (node.nodeType === Node.ELEMENT_NODE) {
        const inside = node.localName.includes("-") && shadowOf(node);
        if (inside) textsOf(inside, found);
        continue;
      }
      const text = node.data.trim();
      if (text.length > 2 && !/^(?:script|style|noscript|template)$/.test(node.parentNode.localName)) found.add(text);
    }
    return found;
  }

  const shadowOf = (element) => chrome.dom.openOrClosedShadowRoot(element);

  /** Whether a field for a password or card number is on the screen. Many sites hide one in every page. */
  function asksForSecret(root = document) {
    if ([...root.querySelectorAll(PRIVATE_FIELD)].some((field) => field.checkVisibility())) return true;
    return [...root.querySelectorAll("*")].some((element) => {
      const inside = element.localName.includes("-") && shadowOf(element);
      return inside && asksForSecret(inside);
    });
  }

  const absolute = (url) => (URL.canParse(url, document.baseURI) ? new URL(url, document.baseURI).href : url);

  /** A copy is shown under another address, where a relative one would lead elsewhere. */
  function fixAddresses(element, twin) {
    for (const name of ["href", "src", "xlink:href"]) {
      const value = twin.getAttribute(name);
      if (value && !value.startsWith("#")) twin.setAttribute(name, absolute(value));
    }
    if (element.localName === "a" && element.getAttribute("href")?.startsWith("#")) twin.setAttribute("href", absolute(element.getAttribute("href")));
    if (element.localName === "img" && element.currentSrc) twin.src = element.currentSrc;
    twin.removeAttribute("srcset");
    if (twin.getAttribute("style")?.includes("url(")) twin.style.cssText = twin.style.cssText.replace(/url\("(?!#)([^"]*)"\)/g, (_, url) => `url("${absolute(url)}")`);
  }

  const styleTexts = new WeakMap();
  /** The rules of a style sheet as text that works anywhere, or null if the browser won't show them. */
  function rulesOf(sheet) {
    let rules;
    try {
      rules = sheet.cssRules;
    } catch {
      return null; // From another site.
    }
    const known = styleTexts.get(sheet);
    if (known?.count === rules.length) return known.text;
    const base = sheet.href ?? document.baseURI;
    let text = "";
    for (const rule of rules) text += rule instanceof CSSImportRule ? (rulesOf(rule.styleSheet) ?? "") : rule.cssText + "\n";
    text = text
      .replace(/url\("(?!data:|blob:|#)([^"]*)"\)/g, (whole, url) => (URL.canParse(url, base) ? `url("${new URL(url, base)}")` : whole))
      // Nothing is defined in a copy, and apps hide what isn't.
      .replaceAll(":not(:defined)", ":not(*)");
    if (sheet.media?.mediaText) text = `@media ${sheet.media.mediaText} {${text}}`;
    styleTexts.set(sheet, { count: rules.length, text });
    return text;
  }

  const stylesOf = (root) =>
    [...root.styleSheets, ...root.adoptedStyleSheets]
      .filter((sheet) => !sheet.disabled)
      .map((sheet) => ({ text: rulesOf(sheet), href: sheet.href, media: sheet.media?.mediaText ?? "" }));

  // Without a window: nothing in it loads or runs, and custom elements stay plain ones.
  const shelf = document.implementation.createHTMLDocument("");
  const scrollers = new Set();

  /** A copy of `live`, or null if nothing of it belongs into one. */
  function copyTree(live, scrolls, pixels) {
    const copy = shelf.importNode(live, true);
    const from = [live, ...live.querySelectorAll("*")];
    const to = [copy, ...copy.querySelectorAll("*")];
    const drop = [];
    from.forEach((element, i) => {
      const twin = to[i];
      fixAddresses(element, twin);
      if (element.matches(PRIVATE_FIELD) || element.type === "hidden") drop.push(twin);
      if (/^(?:input|textarea)$/.test(element.localName)) twin.readOnly = true;
      if (twin.hasAttribute("contenteditable")) twin.setAttribute("contenteditable", "false");
      if (scrollers.has(element)) scrolls.set(element, { twin, to: [element.scrollLeft, element.scrollTop] });
      if (/^(?:script|noscript|style|link|meta|template|base)$/.test(element.localName)) drop.push(twin);
      else if (/^(?:iframe|frame|object|embed|video|audio)$/.test(element.localName)) {
        for (const name of ["src", "srcdoc", "data", "poster"]) twin.removeAttribute(name);
        twin.replaceChildren();
      } else if (element.localName === "canvas") {
        pixels.left -= element.width * element.height;
        if (pixels.left > 0) twin.getContext("2d")?.drawImage(element, 0, 0);
      }
      const inside = (element.localName.includes("-") || element.shadowRoot) && shadowOf(element);
      if (inside) twin.skymuxShadow = { ...copyShadow(inside, scrolls, pixels), styles: stylesOf(inside) };
    });
    for (const twin of drop) twin.remove();
    return drop.includes(copy) ? null : copy;
  }

  function copyShadow(root, scrolls, pixels) {
    // A shadow root can't be copied itself, only what is in it.
    const copy = (node) => (node.nodeType === Node.ELEMENT_NODE ? copyTree(node, scrolls, pixels) : shelf.importNode(node));
    return { parts: [...root.childNodes].map(copy).filter(Boolean) };
  }

  function copyScreen() {
    const url = location.href;
    if (shown || document.hidden || !document.body || isSensitive(url)) return;
    if (checkForSecret()) return;
    if (document.getElementsByTagName("*").length > MOST_NODES) return;
    const texts = textsOf(document.body);
    // An app that is still waiting shows less than it did last time.
    if (texts.size < (screens.get(url)?.texts.size ?? 0) / 2) return;
    const scrolls = new Map();
    const screen = {
      body: copyTree(document.body, scrolls, { left: MOST_CANVAS_PIXELS }),
      attributes: [...document.documentElement.attributes].map(({ name, value }) => [name, value]),
      styles: stylesOf(document),
      texts,
      scrolls,
      page: [scrollX, scrollY],
      at: Date.now(),
    };
    screens.delete(url);
    screens.set(url, screen);
    for (const oldest of screens.keys()) {
      if (screens.size <= KEPT_SCREENS && Date.now() - screens.get(oldest).at < KEPT_MS) break;
      screens.delete(oldest);
    }
  }

  function copySoon() {
    clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      const now = performance.now();
      if (isCopied) return;
      checkForSecret();
      // Right after a tap the old screen may still be there, under the new address.
      if (now - movedAt < DIFFERENT_MS || now - touchedAt < ACCEPTED_MS) return copySoon();
      if (now - changedAt < QUIET_MS && now - Math.max(copiedAt, movedAt) < NEVER_QUIET_MS) return copySoon();
      requestIdleCallback(
        () => {
          if (now < Math.max(movedAt, touchedAt)) return copySoon();
          isCopied = true; // Also when it may not be copied, until something changes.
          copiedAt = performance.now();
          copyScreen();
        },
        { timeout: 2000 },
      );
    }, QUIET_MS);
  }

  function changed() {
    changedAt = performance.now();
    if (!isCopied) return; // A copy is planned already.
    isCopied = false;
    copySoon();
  }

  // ---- Showing ----

  const LABEL = `.label { position: fixed; left: 50%; bottom: 24px; transform: translateX(-50%); padding: 8px 16px;
      border-radius: 99px; background: #102742; color: #faf6eb; font: 400 14px/20px system-ui, sans-serif;
      box-shadow: 0 8px 24px rgb(16 39 66 / .16); white-space: nowrap; pointer-events: none; }
    iframe { position: fixed; inset: 0; width: 100vw; height: 100vh; border: 0; background: Canvas; }`;

  function age(at) {
    const minutes = Math.floor((Date.now() - at) / 60_000);
    return minutes < 1 ? "less than a minute ago" : minutes === 1 ? "1 minute ago" : `${minutes} minutes ago`;
  }

  /** Gives `root` the styles of the copy. Rules are added as objects, which a strict page allows. */
  function dress(root, styles, view) {
    const links = [];
    root.adoptedStyleSheets = styles.flatMap(({ text, href, media }) => {
      if (text === null) {
        const link = view.document.createElement("link");
        Object.assign(link, { rel: "stylesheet", href, media });
        links.push(link);
        return [];
      }
      const sheet = new view.CSSStyleSheet();
      sheet.replaceSync(text);
      return [sheet];
    });
    (root.head ?? root).prepend(...links);
    return links.map((link) => new Promise((done) => (link.onload = link.onerror = done)));
  }

  /** Adds what copying `tree` left out of `copy`: shadow roots and drawings. Returns its elements in order. */
  function complete(tree, copy, view) {
    const from = [tree, ...tree.querySelectorAll("*")];
    const to = [copy, ...copy.querySelectorAll("*")];
    from.forEach((element, i) => {
      const inside = element.skymuxShadow;
      if (element.localName === "canvas" && element.width && element.height) to[i].getContext("2d")?.drawImage(element, 0, 0);
      if (!inside) return;
      const root = to[i].attachShadow({ mode: "open" });
      dress(root, inside.styles, view);
      for (const part of inside.parts) {
        const twin = view.document.importNode(part, true);
        root.append(twin);
        if (part.nodeType === Node.ELEMENT_NODE) complete(part, twin, view);
      }
    });
    return to;
  }

  function show(url, { news, from, menuLink, isBack }) {
    const screen = screens.get(url);
    hide();
    const host = document.createElement("div");
    host.style.cssText = "all: initial !important; display: block !important; position: fixed !important; inset: 0 !important; z-index: 2147483647 !important";
    const inside = host.attachShadow({ mode: "closed" });
    const frame = document.createElement("iframe");
    frame.setAttribute("sandbox", "allow-same-origin"); // No scripts, forms or new windows.
    frame.title = "Saved copy of this screen";
    const look = new CSSStyleSheet();
    look.replaceSync(LABEL);
    inside.adoptedStyleSheets = [look];
    const label = document.createElement("div");
    label.className = "label";
    label.setAttribute("role", "status");
    label.textContent = `Saved copy from ${age(screen.at)}. Updating…`;
    inside.append(frame, label);
    host.style.visibility = "hidden";
    document.documentElement.append(host);

    const page = frame.contentDocument;
    page.open();
    page.write("<!doctype html><html><head></head><body></body></html>");
    page.close();
    for (const [name, value] of screen.attributes) page.documentElement.setAttribute(name, value);
    const styled = dress(page, screen.styles, frame.contentWindow);
    const body = page.importNode(screen.body, true);
    page.documentElement.replaceChild(body, page.body);
    const parts = complete(screen.body, body, frame.contentWindow);
    const originals = [screen.body, ...screen.body.querySelectorAll("*")];

    const mine = (shown = { url, news, from, host, frame, label, since: performance.now(), wanted: null, scrolled: false, timer: 0, places: [], focus: document.activeElement });
    const reveal = () => {
      if (shown !== mine) return;
      if (isBack) frame.contentWindow.scrollTo(...screen.page);
      for (const [live, { twin, to }] of screen.scrolls) {
        // A new visit starts at the top, except in the menu that holds the link.
        const isMenu = menuLink && live.contains(menuLink) && [...twin.querySelectorAll("a")].some((link) => link.getAttribute("href") === menuLink.href);
        const part = parts[originals.indexOf(twin)];
        if (isBack) part.scrollTo(...to);
        else if (isMenu) part.scrollTo(live.scrollLeft, live.scrollTop);
        mine.places.push([live, part]);
      }
      host.style.visibility = "visible";
      frame.contentWindow.focus(); // Or a shortcut would act on a screen that nobody sees.
      requestAnimationFrame(() => page.addEventListener("scroll", () => (mine.scrolled = true), { capture: true, passive: true }));
    };
    if (styled.length) Promise.race([Promise.all(styled), new Promise((done) => setTimeout(done, 400))]).then(reveal);
    else reveal();
    page.addEventListener("click", clickInCopy, true);
    page.addEventListener("auxclick", (event) => event.preventDefault(), true);
    page.addEventListener("mousedown", (event) => event.target.closest?.(CONTROLS) && event.preventDefault(), true);
    for (const type of KEYS) page.addEventListener(type, keyInCopy, true);
    wait();

    function wait() {
      if (shown !== mine) return;
      if (hasArrived(mine)) return hide();
      mine.timer = setTimeout(wait, LOOK_MS);
    }
  }

  function shareOnPage(news) {
    const live = textsOf(document.body);
    return news.filter((text) => live.has(text)).length / news.length;
  }

  /** Whether the app has put the real screen under the copy. */
  function hasArrived(mine) {
    const waited = performance.now() - mine.since;
    if (waited > GIVE_UP_MS) return true;
    if (location.href === mine.from) return waited > NOT_OPENED_MS;
    if (changedAt < mine.since) return false;
    const quiet = performance.now() - changedAt;
    const share = shareOnPage(mine.news);
    return share >= 0.9 || (share >= 0.4 && quiet > QUIET_MS) || quiet > DIFFERENT_MS;
  }

  function hide() {
    if (!shown) return;
    const { host, frame, wanted, scrolled, timer, places, focus } = shown;
    clearTimeout(timer);
    if (scrolled && !wanted) {
      scrollTo(frame.contentWindow.scrollX, frame.contentWindow.scrollY);
      for (const [live, part] of places) live.scrollTo(part.scrollLeft, part.scrollTop);
    }
    const hadFocus = document.activeElement === host;
    host.remove();
    shown = null;
    if (hadFocus && focus?.isConnected) focus.focus({ preventScroll: true });
    changed();
    if (wanted) liveLink(wanted)?.click();
  }

  const CONTROLS = "button, input, select, textarea, [role=button], [contenteditable]";
  const KEYS = ["keydown", "keypress", "keyup"];
  const nameOf = (link) => (link.textContent.trim() || link.getAttribute("aria-label") || link.title || "").replace(/\s+/g, " ").slice(0, 200);

  const namesAction = (element) => isAction(nameOf(element)) || isAction(element.getAttribute("aria-label") ?? "");

  /** Whether a link only opens an address. Many that do something else are links to "#". */
  const leadsAway = (link) =>
    typeof link.href === "string" &&
    /^https?:/.test(link.href) &&
    !/^#(?![!/])/.test(link.getAttribute("href")) &&
    !link.href.endsWith("#") &&
    !actsItself(link) &&
    !namesAction(link);

  const opensScreen = (link) => leadsAway(link) && link.origin === location.origin && link.href !== location.href && !isSensitive(link.href);

  /** The app's own link for one in a copy. Several can share an address, and one of them may delete. */
  const liveLink = ({ href, name }) => [...document.links].find((link) => link.href === href && nameOf(link) === name && opensScreen(link));

  function clickInCopy(event) {
    event.preventDefault();
    const link = event.composedPath().find((part) => part.localName === "a" && part.href);
    const wanted = link && nameOf(link) && opensScreen(link) && { href: link.href, name: nameOf(link) };
    if (wanted) {
      shown.wanted = wanted;
      if (liveLink(wanted)) {
        hide();
        open(wanted.href, { from: location.href });
      } else shown.label.textContent = "Opens as soon as this screen is up to date…";
    } else if (event.target.closest?.(`a, [role=link], ${CONTROLS}`)) {
      shown.label.textContent = "Still updating. Try again in a moment.";
    }
  }

  function keyInCopy(event) {
    if (event.key === "Escape" && event.type === "keydown" && shown) {
      shown.wanted = null;
      return hide();
    }
    if (event.ctrlKey || event.metaKey) return;
    typedAt = performance.now();
    const scrolls = /^(?:Arrow|Page|Home$|End$|Tab$)/.test(event.key) || (event.key === " " && !event.target.closest?.(CONTROLS));
    const follows = event.key === "Enter" && event.target.closest?.("a");
    if (!scrolls && !follows) event.preventDefault();
    event.stopImmediatePropagation();
  }

  // ---- What the person does ----

  /** Shows the copy of `url` unless the app is quicker. `from` is the address that has to change first. */
  function open(url, { from, menuLink, isBack } = {}) {
    if (checkForSecret()) return;
    const screen = screens.get(url);
    if (!screen || Date.now() - screen.at > KEPT_MS || shown?.url === url) return;
    // The menu around every screen says nothing about whether this one has arrived.
    const before = textsOf(document.body);
    const news = [...screen.texts].filter((text) => !before.has(text));
    if (news.length < FEWEST_NEWS) return;
    setTimeout(() => {
      if (shown?.url !== url && screens.has(url) && shareOnPage(news) < 0.9) show(url, { news, from, menuLink, isBack });
    }, APP_HEAD_START_MS);
  }

  addEventListener(
    "click",
    (event) => {
      if (!event.isTrusted) return;
      const path = event.composedPath();
      const link = path.find((part) => part.localName === "a" || part.getAttribute?.("role") === "link");
      const button = path.find((part) => part.matches?.("button, input, select, textarea, [role=button], [role=menuitem], [onclick]"));
      const pressed = button ?? link;
      // Sent, saved, deleted, signed out: whatever was copied may be wrong now.
      if (pressed && namesAction(pressed)) return forget();
      // Some apps open a screen from an element that only says it is a link.
      const isLink = link && !button && (link.hasAttribute("href") ? leadsAway(link) : link.getAttribute("role") === "link");
      if (!isLink) return touch();
      const plain = event.button === 0 && !event.ctrlKey && !event.metaKey && !event.shiftKey && !event.altKey;
      if (plain && link.hasAttribute("href") && opensScreen(link) && link.target !== "_blank") open(link.href, { from: location.href, menuLink: link });
    },
    true,
  );
  addEventListener("submit", () => forget(), true);
  addEventListener("input", (event) => (event.composedPath()[0].matches?.(PRIVATE_FIELD) ? forget() : touch()), true);
  addEventListener("drop", touch, true);
  for (const type of KEYS) {
    addEventListener(
      type,
      (event) => {
        if (!event.isTrusted) return;
        // Or a shortcut would act on a screen that nobody sees, or that has only just come up.
        if (shown || (performance.now() - typedAt < TYPING_MS && !event.ctrlKey && !event.metaKey)) return keyInCopy(event);
        // Web apps have shortcuts for sending, deleting and moving things.
        const follows = event.key === "Enter" && event.composedPath().some((part) => part.localName === "a");
        if (type === "keydown" && !follows && (event.key.length === 1 || /^(?:Delete|Backspace|Enter)$/.test(event.key))) touch();
      },
      true,
    );
  }
  addEventListener("pointerdown", () => (typedAt = -Infinity), true);

  /** Nothing is copied until the site has surely accepted this, and the old copy of this screen is wrong. */
  function touch() {
    touchedAt = performance.now();
    screens.delete(location.href);
  }

  /** Throws every copy away, also in other tabs of the site unless one of them said so. */
  function forget({ everywhere = true } = {}) {
    screens.clear();
    touch();
    if (shown) {
      shown.wanted = null;
      hide();
    }
    if (everywhere) chrome.runtime.sendMessage({ forget: true }).catch(() => {});
  }
  chrome.runtime.onMessage.addListener((message) => {
    if (message.forget) forget({ everywhere: false });
  });
  // While this page was put away, someone may have signed out.
  addEventListener("pageshow", ({ persisted }) => persisted && forget({ everywhere: false }));

  /** Someone who signs in may be another person than before. */
  function checkForSecret() {
    const before = isAsking;
    isAsking = isSensitive(location.href) || asksForSecret();
    if (isAsking && !before) forget();
    else if (isAsking) screens.clear();
    return isAsking;
  }

  addEventListener(
    "scroll",
    ({ target }) => {
      // An app also scrolls by itself while it changes screens.
      if (shown || performance.now() - movedAt < DIFFERENT_MS) return;
      const screen = screens.get(location.href);
      if (target === document) {
        if (screen) screen.page = [scrollX, scrollY];
      } else if (screen?.scrolls.has(target)) {
        screen.scrolls.get(target).to = [target.scrollLeft, target.scrollTop];
      } else if (!scrollers.has(target)) {
        scrollers.add(target);
        changed();
      }
    },
    { capture: true, passive: true },
  );

  let address = location.href;
  navigation.addEventListener("currententrychange", ({ navigationType }) => {
    if (location.href === address) return;
    address = location.href;
    movedAt = performance.now();
    for (const element of scrollers) if (!element.isConnected) scrollers.delete(element);
    checkForSecret();
    changed();
    open(address, { isBack: navigationType === "traverse" });
  });

  new MutationObserver((changes) => {
    if (changes.some(({ target }) => target !== document.documentElement) || !shown) changed();
  }).observe(document, { childList: true, subtree: true, characterData: true });
  copySoon();
})();
