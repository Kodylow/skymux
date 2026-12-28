// Prototype "pictures": asks again for the pictures that hold.js kept waiting, once the page's words
// can be read. The browser then loads those near the screen, and others when the reader comes near.
(() => {
  if (top !== self || !(document.documentElement instanceof HTMLHtmlElement) || globalThis.skymuxPictures) return;
  globalThis.skymuxPictures = true; // hold.js may bring a second copy.
  const LONGEST_MS = 11_000; // By then hold.js has given up.

  let isHeld = true;
  const waiting = new Set();
  /** Picture to the address that it was asked for again. */
  const done = new WeakMap();
  const isEmpty = (image) => image.complete && image.naturalWidth * image.naturalHeight === 1 && image.currentSrc.startsWith("https:");
  // The page must not take the empty picture for the real one, nor one that a rule of the site stopped
  // for one that is missing.
  const onAnswer = (event) => {
    const { target } = event;
    if (!(target instanceof HTMLImageElement) || !target.currentSrc.startsWith("https:")) return;
    if (done.get(target) === target.currentSrc) return; // This time it is the site's own answer.
    if (event.type === "load" && target.naturalWidth * target.naturalHeight !== 1) return;
    event.stopImmediatePropagation();
    if (isHeld) waiting.add(target);
    else again(target);
  };
  // Not on the window, which hears of no load but its own.
  for (const type of ["load", "error"]) document.addEventListener(type, onAnswer, true);

  function again(image) {
    if (done.get(image) === image.currentSrc) return;
    done.set(image, image.currentSrc);
    image.loading = "lazy";
    // Setting either one to what it already is makes the browser ask again.
    if (image.hasAttribute("src")) image.src = image.getAttribute("src");
    else image.srcset = image.srcset;
  }

  /** Pictures in the page and in the frames that it writes itself. hold.js leaves other frames alone. */
  function* everyPicture(page = document) {
    yield* page.images;
    for (const frame of page.querySelectorAll("iframe,frame")) {
      let inside = null;
      try {
        inside = frame.contentDocument;
      } catch {} // Another site's.
      if (inside) yield* everyPicture(inside);
    }
  }

  const stylesAreIn = () => document.body && [...document.querySelectorAll("head link[rel~=stylesheet i]")].every((link) => link.sheet || link.disabled || !matchMedia(link.media).matches);

  /** Those on the first screen come as soon as the page has a shape, not only when all of it is there. */
  const asked = new Set();
  function firstScreen() {
    if (!isHeld) return;
    const near = stylesAreIn() ? [...waiting].filter((image) => !asked.has(image.currentSrc) && isOnFirstScreen(image)) : [];
    for (const image of near) asked.add(image.currentSrc);
    if (near.length) ask(near.map((image) => image.currentSrc));
    setTimeout(firstScreen, 100);
  }
  const ask = (pictures) => chrome.runtime.sendMessage({ pictures }).catch(() => {});
  chrome.runtime.onMessage.addListener(({ pictures }) => {
    if (pictures === "now") release();
    else if (pictures) {
      for (const image of waiting) {
        if (!pictures.includes(image.currentSrc)) continue;
        waiting.delete(image);
        again(image);
      }
    }
  });
  function isOnFirstScreen(image) {
    const { top, bottom } = image.getBoundingClientRect();
    return top < innerHeight && bottom >= 0 && image.checkVisibility();
  }
  setTimeout(firstScreen, 100);

  /**
   * Pictures from style sheets. The browser remembers the empty one while a rule names it, and Chromium 158
   * until the page has been drawn without it, so the rules do without for a frame.
   */
  function backgroundsAgain() {
    const back = [];
    const reread = (rules) => {
      for (const rule of rules) {
        const { style } = rule;
        const names = style && !(rule instanceof CSSFontFaceRule) ? [...style].filter((name) => /url\((?!"?data:)/.test(style.getPropertyValue(name))) : [];
        for (const name of names) {
          const value = [name, style.getPropertyValue(name), style.getPropertyPriority(name)];
          style.setProperty(name, name.startsWith("--") ? " " : "none", value[2]);
          back.push(() => style.setProperty(...value));
        }
        if (rule.styleSheet) rereadSheet(rule.styleSheet);
        else if (rule.cssRules?.length) reread(rule.cssRules);
      }
    };
    const rereadSheet = (sheet) => {
      let rules;
      try {
        rules = sheet.cssRules;
      } catch {
        // Another site's. A second copy, from the browser's cache, takes over once it is there.
        const link = sheet.ownerNode;
        if (!(link instanceof HTMLLinkElement)) return;
        const copy = link.cloneNode();
        copy.onload = () => link.remove();
        copy.onerror = () => copy.remove();
        return link.before(copy);
      }
      reread(rules);
    };
    for (const sheet of [...document.styleSheets]) rereadSheet(sheet);
    for (const part of document.querySelectorAll("[style*='url(']")) reread([part]);
    // Not after two frames alone: a tab in the background draws none.
    const restore = () => back.splice(0).forEach((put) => put());
    requestAnimationFrame(() => requestAnimationFrame(restore));
    setTimeout(restore, 200);
  }

  const everythingEmpty = () => [...everyPicture()].filter(isEmpty).forEach(again);

  /** Call once the browser lets pictures through again. */
  function release() {
    if (!isHeld) {
      // The reader began to leave and stayed, so what this page asked for in between is empty.
      for (const image of everyPicture()) if (isEmpty(image)) done.delete(image);
      return everythingEmpty();
    }
    isHeld = false;
    clearTimeout(limit);
    for (const image of waiting) again(image);
    waiting.clear();
    // Some were answered before this script was there, or in a frame.
    everythingEmpty();
    // The page is still being told about the last empty ones.
    setTimeout(() => {
      for (const type of ["load", "error"]) document.removeEventListener(type, onAnswer, true);
      everythingEmpty();
      backgroundsAgain();
    }, 300);
  }
  const limit = setTimeout(release, LONGEST_MS);
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", () => ask("now"), { once: true });
  else ask("now");
})();
