// Shows what a page says while its styles and scripts are still on their way, then steps aside.
// background.js, and BrowserActivity.kt in the Android app, turn this on only while SkyMux runs on a
// slow connection. Everything here comes from the reply the browser is receiving anyway: the site gets
// no extra request, and nothing is stored.
(() => {
  const root = document.documentElement;
  if (top !== self || !(root instanceof HTMLHtmlElement) || document.contentType !== "text/html" || document.body) return;

  const ENOUGH_CHARS = 200;
  const WAIT_MS = 150; // Pages with everything in the browser's cache draw themselves by then.
  const GIVE_UP_MS = 20_000;
  const BLOCK =
    "h1,h2,h3,h4,h5,h6,p,li,dt,dd,td,th,pre,blockquote,figcaption,div,section,article,main,header,body,script,style,template,textarea,title";
  const NOT_THE_STORY =
    "nav,aside,footer,form,button,dialog,menu,noscript,script,style,template,textarea,svg,[hidden],[aria-hidden=true],[role=navigation],[role=dialog]";
  const LOOK = `main { display: block; box-sizing: border-box; height: 100%; overflow: auto; padding: 16px;
      background: #fff; color: #0f1b2d; font: 17px/1.55 system-ui, sans-serif; overflow-wrap: anywhere; }
    main > * { max-width: 40rem; margin: 0 auto 1em; }
    h1 { font-size: 1.6em; line-height: 1.2; }
    h2, h3 { font-size: 1.15em; line-height: 1.3; }
    @media (prefers-color-scheme: dark) { main { background: #090d16; color: #f8fafc; } }`;
  // What direction A adds: one line below the words, first text and then a button.
  const BAR = `main { flex: 1; min-height: 0; overscroll-behavior: contain; outline: none; }
    p.bar { flex: none; margin: 0; padding: 8px 16px; min-height: 60px; box-sizing: border-box; display: flex;
      align-items: center; justify-content: center; text-align: center;
      background: #e9eef4; color: #4b5b70; font: 16px/1.4 system-ui, sans-serif; }
    button { min-height: 44px; padding: 8px 24px; border: 0; border-radius: 12px; cursor: pointer;
      background: #0b7268; color: #fff; font: 600 16px/1.4 system-ui, sans-serif;
      transition: transform 120ms cubic-bezier(.23,1,.32,1); }
    button:active { transform: scale(.97); }
    button:focus-visible { outline: 3px solid #0f1b2d; outline-offset: 2px; }
    @media (prefers-reduced-motion: reduce) { button { transition: none; } button:active { transform: none; opacity: .8; } }
    @media (prefers-color-scheme: dark) { p.bar { background: #1b2740; color: #a3b1c6; }
      button { background: #2dd4bf; color: #06231f; } button:focus-visible { outline-color: #f8fafc; } }`;
  const READING_SPEED = 20; // Characters a second, about 240 words a minute.
  const KEEP_LINE_MS = 3000; // Pictures and late styles push text around for this long after the swap.
  const started = performance.now();

  // Prototype: "stay" keeps the words until the reader asks for the page, "line" keeps the line being
  // read where it is when the page takes over. Without it, the page takes over as it always did.
  let way = null;
  globalThis.chrome?.storage?.local.get("prototype").then(({ prototype }) => (way = prototype?.words), () => {});

  let over = false;
  let body = null; // The page's own, once the browser gets that far.
  let host = null;
  let shown = null;
  let waiting = [];
  let characters = 0;
  let mayStyle = true;
  let bar = null; // Only with "stay".
  let stays = false; // The page is ready, and waits for the reader.
  let overflow = ""; // What the page itself says about its scroll bar.
  let movedAt = 0; // When the reader last moved the words, or first saw them.

  // The browser draws nothing before there is a body, and only until then do styles and scripts in the
  // head hold up drawing. So it gets an empty one in advance. The head still loads in its own order.
  const early = document.createElement("body");
  root.append(early);
  const watch = new MutationObserver((changes) => {
    for (const { addedNodes } of changes) {
      for (const node of addedNodes) {
        if (node === early || !/^(?:body|frameset)$/.test(node.localName)) continue;
        watch.disconnect();
        body = node;
        // Scripts in the head may have used the early one.
        const first = body.firstChild;
        for (const part of [...early.childNodes]) {
          // An ordinary move would load a frame again. Chromium has had this one since 133.
          if (body.moveBefore) body.moveBefore(part, first);
          else body.insertBefore(part, first);
        }
        early.remove();
        return settle();
      }
    }
  });
  watch.observe(root, { childList: true });

  const failed = new Set();
  const onError = ({ target }) => failed.add(target);
  addEventListener("error", onError, true);
  const missesStyles = () =>
    [...document.querySelectorAll("head link[rel~=stylesheet i]")].some(
      (link) =>
        !link.sheet && !link.disabled && !failed.has(link) && !/\balternate\b/i.test(link.rel) && matchMedia(link.media).matches,
    );

  function settle() {
    if (over || stays) return;
    if (bar && !body.inert) keepOut();
    if (!missesStyles() && (document.readyState !== "loading" || (body.innerText.trim() && lineIsThere()))) finish();
    else setTimeout(settle, host && way === "line" ? 200 : 50);
  }
  const giveUp = setTimeout(() => finish(true), GIVE_UP_MS);

  /** The page below must not take keys or be read out while the words are in front of it. */
  function keepOut() {
    if (body.inert) return;
    body.inert = true;
    if (document.activeElement !== host) shown.focus({ preventScroll: true });
  }

  /** Lets the reader decide when the page takes over. */
  function offer(isLate) {
    stays = true;
    clearTimeout(giveUp);
    if (body) keepOut();
    const button = document.createElement("button");
    button.textContent = isLate ? "Show what has loaded" : "Show full page";
    button.onclick = leave;
    bar.replaceChildren(button);
    shown.addEventListener("keydown", ({ key }) => key === "Escape" && leave());
  }
  function leave() {
    if (over) return;
    if (body) body.inert = false;
    root.style.overflow = overflow;
    if (!root.getAttribute("style")) root.removeAttribute("style");
    stays = false;
    finish();
  }

  const plain = (element) => element.textContent.replace(/\s+/g, " ").trim();

  function finish(isLate = false) {
    if (over || stays) return;
    if (bar?.firstElementChild === null) return offer(isLate);
    over = true;
    clearTimeout(giveUp);
    watch.disconnect();
    removeEventListener("error", onError, true);
    early.remove();
    if (!host) return;
    // The page is drawn underneath first, or it would flash.
    requestAnimationFrame(() =>
      requestAnimationFrame(() => {
        if (way === "line" || bar) {
          keepLine();
        } else if (shown.scrollTop > 0) {
          const reading = [...shown.children].find((part) => part.offsetTop + part.offsetHeight > shown.scrollTop);
          const text = reading?.textContent;
          [...document.querySelectorAll(BLOCK)].find((part) => text && plain(part) === text)?.scrollIntoView();
        }
        host.remove();
      }),
    );
  }

  /** The words the reader is at, by when they last moved them: { text, part, share, y }. */
  function reading() {
    const { top, bottom } = shown.getBoundingClientRect();
    const inView = [...shown.children].filter((part) => {
      const box = part.getBoundingClientRect();
      return box.bottom > top + 20 && box.top < bottom - 20;
    });
    let read = ((performance.now() - movedAt) / 1000) * READING_SPEED;
    let at = null;
    for (const part of inView) {
      const box = part.getBoundingClientRect();
      const text = plain(part);
      const cutOff = Math.max(0, (top - box.top) / box.height);
      const share = Math.min(1, cutOff + read / text.length);
      const y = box.top + share * box.height;
      if (at && y > bottom) break; // Nobody reads what isn't on the screen.
      at = { part, text, share: Math.min(share, (bottom - box.top) / box.height), y: Math.min(y, bottom) };
      read -= text.length * (1 - cutOff);
      if (read <= 0) break;
    }
    return at;
  }

  /** Where the page has the line being read: { twin, share, y, isSame }. Null if there is nothing to keep. */
  function findLine() {
    const isElsewhere = scrollY > 0 || location.hash; // The browser went back to a place in the page.
    const at = !(isElsewhere && shown.scrollTop === 0) && reading();
    if (!at) return null;
    const blocks = new Map();
    for (const part of document.querySelectorAll(BLOCK)) {
      if (part.matches("script,style,template,textarea,title") || part.querySelector(BLOCK) || !part.getClientRects().length) continue;
      const text = plain(part);
      if (!text) continue;
      if (blocks.has(text)) blocks.get(text).push(part);
      else blocks.set(text, [part]);
    }
    const parts = [...shown.children];
    const from = parts.indexOf(at.part);
    // A headline may stand in several places.
    const find = (part) => part && blocks.get(plain(part))?.[parts.slice(0, parts.indexOf(part)).filter((other) => plain(other) === plain(part)).length];
    const same = find(at.part);
    if (same) return { twin: same, share: at.share, y: at.y, isSame: true };
    // The page may leave out or change what its first version said. Then the nearest words count.
    for (let step = 1; step < parts.length; step++) {
      for (const part of [parts[from - step], parts[from + step]]) {
        const twin = find(part);
        if (twin) return { twin, share: 0, y: part.getBoundingClientRect().top, isSame: false };
      }
    }
    return null;
  }

  function scrollerOf(part) {
    let scroller = part.parentElement;
    while (scroller && !(/auto|scroll/.test(getComputedStyle(scroller).overflowY) && scroller.scrollHeight > scroller.clientHeight + 1)) scroller = scroller.parentElement;
    return !scroller || scroller === document.body || scroller === root ? (document.scrollingElement ?? root) : scroller;
  }
  const distance = ({ twin, share, y }) => {
    const box = twin.getBoundingClientRect();
    return box.top + share * box.height - y;
  };

  /** Whether the part of the page that has arrived reaches far enough to put the line in its place. */
  function lineIsThere() {
    if (way !== "line" || !host) return true;
    const mark = findLine();
    if (!mark?.isSame) return false;
    const { scrollTop, scrollHeight, clientHeight } = scrollerOf(mark.twin);
    return scrollTop + distance(mark) <= scrollHeight - clientHeight;
  }

  /** Puts the line being read where it was, and keeps it there while the page still moves. */
  function keepLine() {
    const mark = findLine();
    if (!mark) return;
    const { twin } = mark;
    if (document.activeElement === host) {
      // The keyboard and a screen reader go on from here, too.
      // Text isn't a control, so it gets no frame.
      const { outline } = twin.style;
      const had = twin.getAttribute("tabindex");
      twin.tabIndex = -1;
      twin.style.outline = "none";
      twin.focus({ preventScroll: true });
      twin.addEventListener("blur", () => {
        twin.style.outline = outline;
        if (had === null) twin.removeAttribute("tabindex");
      }, { once: true });
    }
    const scroller = scrollerOf(twin);
    const place = () => {
      const off = distance(mark);
      if (Math.abs(off) > 1) scroller.scrollBy({ top: off, behavior: "instant" });
    };
    place();
    host.remove();
    // A bar that the site keeps at the top must not cover the line.
    let cover = document.elementFromPoint(twin.getBoundingClientRect().left + 8, Math.max(1, mark.y - 12));
    while (cover && !/fixed|sticky/.test(getComputedStyle(cover).position)) cover = cover.parentElement;
    if (cover && !cover.contains(twin)) {
      const { bottom } = cover.getBoundingClientRect();
      if (bottom > mark.y - 24 && bottom < innerHeight / 3) mark.y = bottom + 32;
    }
    const until = performance.now() + KEEP_LINE_MS;
    const theirs = new AbortController();
    // The browser would scroll by itself when the page grows, and that couldn't be told from a reader.
    const { overflowAnchor } = scroller.style;
    scroller.style.overflowAnchor = "none";
    let leftAt = scroller.scrollTop;
    /** A key, a search in the page, a screen reader or the site itself. A page that got shorter is none. */
    const someoneScrolled = () => {
      const { scrollTop, scrollHeight, clientHeight } = scroller;
      return Math.abs(scrollTop - leftAt) > 1 && !(scrollTop < leftAt && scrollTop >= scrollHeight - clientHeight - 1);
    };
    const stop = () => {
      theirs.abort();
      scroller.style.overflowAnchor = overflowAnchor;
      if (!scroller.getAttribute("style")) scroller.removeAttribute("style");
    };
    for (const name of ["wheel", "touchstart", "pointerdown", "keydown"]) addEventListener(name, () => theirs.abort(), { capture: true, passive: true, signal: theirs.signal });
    const keep = () => {
      if (theirs.signal.aborted || performance.now() > until || !twin.isConnected || someoneScrolled()) return stop();
      place();
      leftAt = scroller.scrollTop;
      requestAnimationFrame(keep);
    };
    keep();
  }

  function show() {
    if (over || (stays && !host) || characters < ENOUGH_CHARS) return;
    if (!host) {
      host = document.createElement("div");
      host.style.cssText =
        "all: initial !important; display: block !important; position: fixed !important; inset: 0 !important; z-index: 2147483647 !important";
      const inside = host.attachShadow({ mode: "closed" });
      const look = way === "stay" ? LOOK + BAR : LOOK;
      if (mayStyle) {
        // The browser looks again whether it may draw when it parses a <style>. Adding one made by
        // createElement, or a style sheet object, does not have that effect.
        inside.innerHTML = `<style>${look}</style><main></main>`;
      } else {
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(look);
        inside.adoptedStyleSheets = [sheet];
        inside.append(document.createElement("main"));
      }
      shown = inside.querySelector("main");
      if (way === "stay") {
        host.style.setProperty("display", "flex", "important");
        host.style.setProperty("flex-direction", "column", "important");
        shown.tabIndex = 0;
        // A second scroll bar would appear beside the words, and break their lines anew.
        overflow = root.style.overflow;
        root.style.overflow = "hidden";
        bar = document.createElement("p");
        bar.className = "bar";
        bar.role = "status";
        bar.textContent = "Loading the full page";
        inside.append(bar);
      }
      root.append(host);
      movedAt = performance.now();
      shown.addEventListener("scroll", () => (movedAt = performance.now()), { passive: true });
      // The first style sheet of a page holds up drawing even with a body there. Off and on again
      // corrects that. The load that is under way goes on, and scripts still wait for it.
      const link = document.querySelector("head link[rel~=stylesheet i]");
      if (link && !link.sheet && !link.disabled) {
        link.disabled = true;
        link.disabled = false;
      }
    }
    for (const [name, text] of waiting) shown.appendChild(document.createElement(name)).textContent = text;
    waiting = [];
  }

  let last = null; // The last piece of text that was taken.
  /** Takes the words of `copy` that have not been taken yet, a block at a time. */
  function take(copy, isWhole) {
    if (!copy.body) return;
    const walk = copy.createTreeWalker(copy.body, NodeFilter.SHOW_TEXT);
    if (last) walk.currentNode = last;
    let block = null;
    let text = "";
    let end = null;
    const finishBlock = () => {
      if (end) last = end;
      if (block) add(block, text.replace(/\s+/g, " ").trim());
    };
    while (walk.nextNode()) {
      const node = walk.currentNode;
      const parent = node.parentElement?.closest(BLOCK);
      if (parent !== block) {
        finishBlock();
        [block, text] = [parent, ""];
      }
      text += node.data;
      end = node;
    }
    // The last block may still be arriving.
    if (isWhole) finishBlock();
    const early = WAIT_MS - (performance.now() - started);
    if (early > 0) setTimeout(show, early);
    else show();
  }
  const seen = new Set();
  function add(block, text) {
    const isHeading = /^h[1-3]$/.test(block.localName);
    // Shorter ones are mostly labels and menus.
    if (text.length < (isHeading ? 3 : block.localName === "p" ? 40 : 25)) return;
    if (block.closest(NOT_THE_STORY) || (!isHeading && block.closest("header"))) return;
    if (way === "stay" && seen.size === seen.add(text).size) return; // Once is enough where the words stay.
    waiting.push([isHeading ? block.localName : "p", text]);
    characters += text.length;
  }

  /** The reply that is on its way to this page. Never asks the site for anything. */
  async function onTheWay() {
    // The browser hands it over only if this looks like the request that it sent. Many sites answer by
    // Accept, which newer versions word differently, and some set a cookie that wasn't sent yet. Pages
    // that were loaded ahead are asked for without signed exchanges.
    const signed = ",application/signed-exchange;v=b3;q=0.7";
    for (const [jxl, last] of [["image/jxl,", signed], ["image/jxl,", ""], ["", signed], ["", ""]]) {
      const accept = `text/html,application/xhtml+xml,application/xml;q=0.9,${jxl}image/avif,image/webp,image/apng,*/*;q=0.8${last}`;
      for (const credentials of ["include", "omit"]) {
        try {
          return await fetch(location.href, { cache: "only-if-cached", mode: "same-origin", credentials, headers: { accept } });
        } catch {} // Not the same request.
      }
    }
  }

  /**
   * What the site forbids on its pages. An extension is exempt. In the Android app this script is not,
   * and the site would get a report of what the browser blocked.
   */
  function rulesOf({ headers }) {
    if (globalThis.chrome?.runtime?.id) return "";
    return ["content-security-policy", "content-security-policy-report-only"].map((name) => headers.get(name) ?? "").join().toLowerCase();
  }
  function allowsInlineStyles(rules) {
    return rules.split(",").every((policy) => {
      const lines = policy.split(";").map((line) => line.trim());
      const rule = ["style-src-elem", "style-src", "default-src"].map((name) => lines.find((line) => line.split(/\s/)[0] === name)).find(Boolean);
      return rule === undefined || (rule.includes("'unsafe-inline'") && !/'(?:nonce|sha\d+)-/.test(rule));
    });
  }

  async function readReply() {
    const reply = await onTheWay();
    if (!reply?.ok || !/\bhtml\b/i.test(reply.headers.get("content-type"))) return;
    const rules = rulesOf(reply);
    if (rules.includes("require-trusted-types-for")) return; // Then nothing here may parse HTML.
    mayStyle = allowsInlineStyles(rules);
    const decoder = new TextDecoder(document.characterSet);
    // Nothing in a document like this runs or loads.
    const copy = document.implementation.createHTMLDocument("");
    copy.open();
    for await (const bytes of reply.body) {
      if (over) return;
      copy.write(decoder.decode(bytes, { stream: true }));
      take(copy, false);
    }
    copy.close();
    take(copy, true);
  }
  readReply().catch(() => {}); // Then the page appears as it always does.
})();
