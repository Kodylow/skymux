// Runs in the finished page, in a world of its own that the page's scripts cannot touch. Returns
// the page as plain HTML: what is on screen, with the styles that scripts made and without what
// scripts would be needed for. The result is as untrusted as the page.
(() => {
  const styles = [];
  const readSheet = (sheet, host) => {
    let rules;
    try { rules = sheet.cssRules; } catch { return; }
    const print = sheet.media && /^print$/i.test(sheet.media.mediaText);
    if (sheet.disabled || print) return;
    let css = "";
    for (const rule of rules) {
      if (rule.styleSheet) readSheet(rule.styleSheet, host);
      else css += rule.cssText + "\n";
    }
    if (host) css = css.replace(/:host(\([^)]*\))?/g, host);
    const media = sheet.media && sheet.media.mediaText;
    styles.push(media ? `@media ${media}{${css}}` : css);
  };
  const readSheets = (root, host) => {
    for (const sheet of root.styleSheets) readSheet(sheet, host);
    for (const sheet of root.adoptedStyleSheets) readSheet(sheet, host);
  };
  readSheets(document, null);

  const DROPPED = new Set(["SCRIPT", "NOSCRIPT", "STYLE", "LINK", "TEMPLATE", "IFRAME", "OBJECT",
    "EMBED", "VIDEO", "AUDIO", "BASE"]);
  const screen = innerWidth * innerHeight;
  // Sign-up and consent boxes that lie over the page. Nothing could close them.
  const isOverlay = (el, style) => {
    if (style.position !== "fixed" && !(style.position === "absolute" && +style.zIndex > 99)) {
      return false;
    }
    if (el.matches("dialog,[role=dialog],[role=alertdialog],[aria-modal=true]")) return true;
    if (/cookie|consent|gdpr|onetrust|paywall/i.test(`${el.id} ${el.getAttribute("class")}`)) {
      return true;
    }
    const box = el.getBoundingClientRect();
    const covers = box.width * Math.min(box.height, innerHeight) > screen * 0.5;
    return style.position === "fixed" && covers && !el.querySelector("main,article,h1");
  };
  const webUrl = (css) => {
    const found = /url\("(https?:[^"]+)"\)/.exec(css);
    return found && found[1];
  };

  const absolute = (address) => {
    try { return new URL(address, document.baseURI).href; } catch { return ""; }
  };

  let nodes = 0;
  const copiedForms = new Set();
  const copyChildren = (from, to) => {
    for (const child of from) {
      const copied = copy(child);
      if (copied) to.append(copied);
    }
  };
  const copy = (node) => {
    if (node.nodeType === Node.TEXT_NODE) return document.createTextNode(node.data);
    if (node.nodeType !== Node.ELEMENT_NODE || DROPPED.has(node.tagName) || ++nodes > 50000) {
      return null;
    }
    if (node instanceof SVGElement) return node.cloneNode(true);
    const style = getComputedStyle(node);
    const isPage = node === document.documentElement || node === document.body;
    const inHead = document.head && document.head.contains(node);
    if (!isPage && !inHead) {
      if (style.display === "none" || isOverlay(node, style)) return null;
    }
    if (node.tagName === "SLOT" && node.getRootNode() instanceof ShadowRoot) {
      const part = document.createDocumentFragment();
      const given = node.assignedNodes({ flatten: true });
      copyChildren(given.length ? given : node.childNodes, part);
      return part;
    }
    if (node.tagName === "CANVAS") {
      if (node.width < 60 || node.height < 30) return null;
      const image = document.createElement("img");
      try { image.src = node.toDataURL("image/webp", 0.6); } catch { return null; }
      image.className = node.className;
      image.width = Math.round(node.getBoundingClientRect().width);
      return image;
    }
    const element = node.cloneNode(false);
    if (node.tagName === "IMG") {
      for (const { name } of [...node.attributes]) {
        if (/^(data-|srcset$|sizes$)/.test(name)) element.removeAttribute(name);
      }
      if (node.currentSrc || node.src) element.setAttribute("src", node.currentSrc || node.src);
    } else if (!isPage && !inHead) {
      const url = webUrl(style.backgroundImage);
      if (url && node.offsetWidth >= 100 && node.offsetHeight >= 60) {
        element.style.backgroundImage = `url("${url}")`;
      }
      // Things still waiting to fade in.
      if (+style.opacity < 0.1 && node.textContent.trim().length > 40) element.style.opacity = "1";
    }
    if (node.tagName === "FORM") {
      copiedForms.add(node);
      const action = node.getAttribute("action");
      if (action) element.setAttribute("action", absolute(action));
    }
    // Absolute, because a <base> does not survive.
    if (node.tagName === "A" && !/^(#|$)/.test(node.getAttribute("href") || "")) {
      element.setAttribute("href", node.href);
    }
    if (node.shadowRoot) {
      readSheets(node.shadowRoot, node.localName);
      copyChildren(node.shadowRoot.childNodes, element);
    } else {
      copyChildren(node.childNodes, element);
    }
    return element;
  };

  const page = copy(document.documentElement);
  // Searches that a button would open. The relay offers them in a place of its own.
  const hidden = document.createElement("div");
  hidden.setAttribute("style", "display:none!important");
  for (const form of [...document.querySelectorAll("form[action]")].slice(0, 20)) {
    if (copiedForms.has(form) || !form.getAttribute("action")) continue;
    const kept = form.cloneNode(false);
    kept.setAttribute("action", absolute(form.getAttribute("action")));
    if (form.closest("[role=search]")) kept.setAttribute("role", "search");
    for (const field of form.querySelectorAll("input,textarea")) kept.append(field.cloneNode(false));
    hidden.append(kept);
  }
  const body = page.querySelector("body");
  if (body && hidden.firstChild) body.append(hidden);
  const sheet = document.createElement("style");
  sheet.textContent = styles.join("\n");
  (page.querySelector("head") || page).append(sheet);
  return { html: "<!doctype html>" + page.outerHTML, url: location.href };
})()
