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
  const started = performance.now();

  let over = false;
  let body = null; // The page's own, once the browser gets that far.
  let host = null;
  let shown = null;
  let waiting = [];
  let characters = 0;
  let mayStyle = true;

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
    if (over) return;
    if (!missesStyles() && (document.readyState !== "loading" || body.innerText.trim())) finish();
    else setTimeout(settle, 50);
  }
  const giveUp = setTimeout(finish, GIVE_UP_MS);

  const plain = (element) => element.textContent.replace(/\s+/g, " ").trim();

  function finish() {
    if (over) return;
    over = true;
    clearTimeout(giveUp);
    watch.disconnect();
    removeEventListener("error", onError, true);
    early.remove();
    if (!host) return;
    // The page is drawn underneath first, or it would flash.
    requestAnimationFrame(() =>
      requestAnimationFrame(() => {
        if (shown.scrollTop > 0) {
          const reading = [...shown.children].find((part) => part.offsetTop + part.offsetHeight > shown.scrollTop);
          const text = reading?.textContent;
          [...document.querySelectorAll(BLOCK)].find((part) => text && plain(part) === text)?.scrollIntoView();
        }
        host.remove();
      }),
    );
  }

  function show() {
    if (over || characters < ENOUGH_CHARS) return;
    if (!host) {
      host = document.createElement("div");
      host.style.cssText =
        "all: initial !important; display: block !important; position: fixed !important; inset: 0 !important; z-index: 2147483647 !important";
      const inside = host.attachShadow({ mode: "closed" });
      if (mayStyle) {
        // The browser looks again whether it may draw when it parses a <style>. Adding one made by
        // createElement, or a style sheet object, does not have that effect.
        inside.innerHTML = `<style>${LOOK}</style><main></main>`;
      } else {
        const look = new CSSStyleSheet();
        look.replaceSync(LOOK);
        inside.adoptedStyleSheets = [look];
        inside.append(document.createElement("main"));
      }
      shown = inside.querySelector("main");
      root.append(host);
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
  function add(block, text) {
    const isHeading = /^h[1-3]$/.test(block.localName);
    // Shorter ones are mostly labels and menus.
    if (text.length < (isHeading ? 3 : block.localName === "p" ? 40 : 25)) return;
    if (block.closest(NOT_THE_STORY) || (!isHeading && block.closest("header"))) return;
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
