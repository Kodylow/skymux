// Prototype "pictures": asks again for the pictures that hold.js kept waiting, once the page's words
// can be read. The browser then loads those near the screen, and others when the reader comes near.
(() => {
  if (top !== self || !(document.documentElement instanceof HTMLHtmlElement)) return;
  const LONGEST_MS = 11_000; // By then hold.js has given up.

  let isHeld = true;
  const waiting = new Set();
  const done = new WeakSet();
  // The page must not take the empty picture for the real one, nor one that a rule of the site stopped
  // for one that is missing.
  const onAnswer = (event) => {
    const { target } = event;
    if (!(target instanceof HTMLImageElement) || !target.currentSrc.startsWith("https:")) return;
    if (done.has(target)) return; // This time it is the site's own answer.
    if (event.type === "load" && target.naturalWidth * target.naturalHeight !== 1) return;
    event.stopImmediatePropagation();
    if (isHeld) waiting.add(target);
    else again(target);
  };
  // Not on the window, which hears of no load but its own.
  for (const type of ["load", "error"]) document.addEventListener(type, onAnswer, true);

  function again(image) {
    if (done.has(image)) return;
    done.add(image);
    image.loading = "lazy";
    // Setting either one to what it already is makes the browser ask again.
    if (image.hasAttribute("src")) image.src = image.getAttribute("src");
    else image.srcset = image.srcset;
  }

  const stylesAreIn = () => document.body && [...document.querySelectorAll("head link[rel~=stylesheet i]")].every((link) => link.sheet || link.disabled || !matchMedia(link.media).matches);

  /** Those on the first screen come as soon as the page has a shape, not only when all of it is there. */
  async function firstScreen() {
    const near = stylesAreIn() ? [...waiting].filter(isOnFirstScreen) : [];
    if (near.length) await chrome.runtime.sendMessage({ pictures: near.map((image) => image.currentSrc) }).catch(() => {});
    if (!isHeld) return;
    for (const image of near) {
      waiting.delete(image);
      again(image);
    }
    setTimeout(firstScreen, 100);
  }
  function isOnFirstScreen(image) {
    const { top, bottom } = image.getBoundingClientRect();
    return top < innerHeight && bottom >= 0 && image.checkVisibility();
  }
  setTimeout(firstScreen, 100);

  /** Pictures from style sheets. The browser remembers the empty one until the rule is read again. */
  function backgroundsAgain() {
    const reread = (rules) => {
      for (const rule of rules) {
        if (rule.style && /url\((?!"?data:)/.test(rule.style.cssText)) {
          const text = rule.style.cssText;
          rule.style.cssText = "";
          rule.style.cssText = text;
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
  }

  async function release() {
    if (!isHeld) return;
    clearTimeout(limit);
    document.removeEventListener("DOMContentLoaded", release);
    await chrome.runtime.sendMessage({ pictures: "now" }).catch(() => {});
    isHeld = false;
    for (const image of waiting) again(image);
    waiting.clear();
    // The page is still being told about the last empty ones.
    setTimeout(() => {
      for (const type of ["load", "error"]) document.removeEventListener(type, onAnswer, true);
      backgroundsAgain();
    }, 300);
  }
  const limit = setTimeout(release, LONGEST_MS);
  document.addEventListener("DOMContentLoaded", release);
})();
