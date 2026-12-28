// Prototype "pictures": asks again for the pictures that hold.js kept waiting, once the page's words
// can be read. The browser then loads those near the screen, and others when the reader comes near.
(() => {
  if (top !== self || !(document.documentElement instanceof HTMLHtmlElement)) return;
  const LONGEST_MS = 11_000; // By then hold.js has given up.

  let isHeld = true;
  const waiting = new Set();
  const done = new WeakSet();
  // The page must not take a picture that waits for one that is missing.
  const onError = (event) => {
    const { target } = event;
    if (!(target instanceof HTMLImageElement) || !target.currentSrc.startsWith("https:")) return;
    if (done.has(target)) return; // It really is missing.
    event.stopImmediatePropagation();
    if (isHeld) waiting.add(target);
    else again(target);
  };
  addEventListener("error", onError, true);

  function again(image) {
    if (done.has(image)) return;
    done.add(image);
    image.loading = "lazy";
    // Setting either one to what it already is makes the browser ask again.
    if (image.hasAttribute("src")) image.src = image.getAttribute("src");
    else image.srcset = image.srcset;
  }

  /** Pictures from style sheets. The browser remembers a refusal until the rule is read again. */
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
    // What was refused a moment ago is still being told to the page.
    setTimeout(() => {
      removeEventListener("error", onError, true);
      backgroundsAgain();
    }, 300);
  }
  const limit = setTimeout(release, LONGEST_MS);
  document.addEventListener("DOMContentLoaded", release);
})();
