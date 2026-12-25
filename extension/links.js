// Which links on a page are safe to load early, and which one the reader is likely to open next.
// Shared by the content script and the tests, so it only adds one name to its own world.
globalThis.SkyMuxLinks = (() => {
  // Opening one of these could change something: sign the reader out, buy, delete, send.
  const ACTIONS = new Set(
    `logout logoff signout signoff login logon signin signup register auth oauth oauth2 sso session
    cart basket checkout buy purchase pay payment donate booking reserve
    add remove delete destroy cancel edit update create new save submit post send reply
    confirm verify activate deactivate enable disable approve reject accept decline
    subscribe unsubscribe follow unfollow vote upvote downvote like unlike hide flag report share invite join leave
    download export print install switch toggle set reset revoke redirect out goto random
    admin account settings preferences password api ajax rpc graphql webhook
    abmelden ausloggen warenkorb kasse loeschen deconnexion panier supprimer salir carrito eliminar
    sair carrinho excluir esci carrello elimina uitloggen winkelwagen verwijderen logga utloggning`.split(/\s+/),
  );
  // Links with these are not opened early either. In saved screens they are ordinary buttons.
  const LINK_ACTIONS = new Set(
    `${[...ACTIONS].join(" ")}
    reboot restart shutdown start stop execute apply mark unmark trash archive unarchive star unstar pin unpin
    publish unpublish restore clear block unblock mute unmute renew rate close reopen clone fork undo redo redeem
    unread snooze dismiss resolve merge rename lock unlock ban kick retry refresh sync poweroff wipe`.split(/\s+/),
  );
  const ACTION_PHRASES = /(?:log|sign)[-_ ]?(?:out|off|in|up)|cerrar[-_ ]?sesi|(?:one|1)[-_ ]?click/i;
  const ACTION_KEYS =
    /^(?:action|act|do|op|cmd|command|method|_method|task|token|_token|csrf\w*|nonce|_wpnonce|sig|signature|key|code|state|ticket|sid|sessionid|add-to-cart|replytocom)$/i;
  const NOT_A_PAGE = /\.(?!html?$|php$|aspx?$|jsp$|cgi$|shtml$)[a-z][a-z0-9]{1,4}$/i;
  // A longer path part is a headline such as "how-to-cancel-a-flight-and-get-paid".
  const TITLE_WORDS = 5;

  const words = (text) => text.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter(Boolean);

  function isAction(text, actions = ACTIONS) {
    const parts = words(text);
    if (parts.length >= TITLE_WORDS) return actions.has(parts[0]) && actions.has(parts[1]);
    return ACTION_PHRASES.test(text) || parts.some((word) => actions.has(word));
  }
  const isLinkAction = (text) => isAction(text, LINK_ACTIONS);

  function decode(text) {
    try {
      return decodeURIComponent(text);
    } catch {
      return null;
    }
  }

  /** Routers, printers and the like often act on a plain request, and don't show who is signed in. */
  const isAtHome = (host) =>
    host.startsWith("[") || /^[\d.]+$/.test(host) || !host.replace(/\.$/, "").includes(".") || /\.(?:local|localdomain|lan|home|internal|intranet|corp|private|home\.arpa)\.?$/i.test(host);

  /** The address to load for `href`, or null when it must not be loaded before a real click. */
  function safeUrl(href, pageUrl) {
    let url, page;
    try {
      page = new URL(pageUrl);
      url = new URL(href, page);
    } catch {
      return null;
    }
    if (url.protocol !== "https:" || url.origin !== page.origin || url.username || url.password) return null;
    url.hash = "";
    page.hash = "";
    if (url.href === page.href || isAtHome(url.hostname)) return null;

    const path = decode(url.pathname);
    if (path === null || NOT_A_PAGE.test(path)) return null;
    // News sites keep stories under addresses such as /archive/2026/12.
    const parts = path.replace(/\/archives?(?=\/(?:19|20)\d\d\/)/i, "").split("/");
    if (parts.some((part) => part && isLinkAction(part))) return null;
    for (const [key, value] of url.searchParams) {
      if (ACTION_KEYS.test(key) || isLinkAction(key) || isLinkAction(value)) return null;
      if (/^(?=.*\d)[\w-]{20,}$/.test(value)) return null; // A one-time or signed link.
    }
    return url.href;
  }

  /** Whether the page says that a link does something other than open its address. */
  const actsItself = (link) =>
    link.hasAttribute("download") ||
    (link.getAttribute("role") ?? "link") !== "link" ||
    link.getAttributeNames().some((name) => /^(?:onclick|ping|data-(?:method|confirm|remote|turbo-method)|hx-|aria-haspopup)/.test(name));

  /** The same check for a link on the page, using what the page says about it as well. */
  function safeLink(link, pageUrl) {
    if (!link.href || typeof link.href !== "string") return null;
    if (actsItself(link) || (link.target && link.target !== "_self")) return null;
    if (/\b(?:nofollow|external)\b/i.test(link.rel)) return null;
    if (link.closest("form, [contenteditable]")) return null;
    if (namesOf(link).some(isLinkAction)) return null;
    return safeUrl(link.href, pageUrl);
  }

  const NEXT = /^(?:next(?: (?:page|chapter|article|story|part))?|older(?: posts)?|continue(?: reading)?)\W*$/i;
  const ENOUGH = 40;

  function score(link, rect, view) {
    if (/\bnext\b/i.test(link.rel) || NEXT.test(link.textContent.trim())) return 100;
    if (rect.bottom <= 0 || rect.top >= view.height || rect.right <= 0 || rect.left >= view.width) return 0;
    if (link.closest("nav, header, footer, aside, [role=navigation], [role=banner], [role=contentinfo]")) {
      // Stories often have their own <header>; only the page's own one is a menu.
      if (!link.closest("article, h1, h2, h3")) return 0;
    }
    const heading = link.closest("h1, h2, h3, h4") ?? link.querySelector("h1, h2, h3, h4");
    const text = link.textContent.trim();
    // Many sites don't mark headlines as headings, so large, sentence-length links count too.
    if (heading ? text.length < 12 : text.split(/\s+/).length < 5) return 0;
    const inner = heading ?? [...link.querySelectorAll("*")].find((part) => part.textContent.trim() === text) ?? link;
    const size = parseFloat(getComputedStyle(inner).fontSize) || 16;
    if (!heading && size < 18) return 0;
    // Bigger headlines first, then the ones higher on the screen.
    return 25 + Math.min(size, 48) + 10 * (1 - Math.max(0, rect.top) / view.height);
  }

  /** Up to `limit` addresses worth loading without a sign from the reader, most likely first. */
  function likelyNext(document, limit = 5) {
    const view = { width: innerWidth, height: innerHeight };
    const best = new Map();
    for (const link of [...document.links].slice(0, 1500)) {
      const rect = link.getBoundingClientRect();
      if (rect.width < 2 || rect.height < 2) continue;
      const points = score(link, rect, view);
      if (points < ENOUGH) continue;
      const url = safeLink(link, document.location.href);
      if (url && points > (best.get(url) ?? 0)) best.set(url, points);
    }
    return [...best].sort((a, b) => b[1] - a[1]).slice(0, limit).map(([url]) => url);
  }

  const MENU = "nav, header, footer, aside, [role=navigation], [role=banner], [role=contentinfo]";

  /** Up to `limit` addresses of links on the screen that a reader could open, most likely first. */
  function onScreen(document, limit) {
    const links = [];
    for (const link of [...document.links].slice(0, 1500)) {
      const rect = link.getBoundingClientRect();
      if (rect.width < 2 || rect.height < 2 || rect.bottom <= 0 || rect.top >= innerHeight || rect.right <= 0 || rect.left >= innerWidth) continue;
      const isStory = link.closest("article, h1, h2, h3, h4") !== null || link.querySelector("h1, h2, h3, h4") !== null;
      // Headlines, then links in the text and in lists, then menus. Longer and higher ones first.
      const place = isStory ? 60 : link.closest(MENU) ? 0 : 30;
      const size = Math.min(parseFloat(getComputedStyle(link).fontSize) || 16, 40) / 2;
      const length = 2 * Math.min(link.textContent.trim().split(/\s+/).length, 8);
      links.push([place + size + length - 10 * (Math.max(0, rect.top) / innerHeight), link]);
    }
    links.sort((a, b) => b[0] - a[0]);
    const urls = new Set();
    for (const [, link] of links) {
      if (urls.size >= limit) break;
      const url = safeLink(link, document.location.href);
      if (url && !isMessage(url)) urls.add(url);
    }
    return [...urls];
  }

  const WORDS_AROUND = (names) => new RegExp(`(?<![\\p{L}\\p{N}])(?:${names})(?![\\p{L}\\p{N}])`, "iu");
  const SIGN_OUT = WORDS_AROUND(
    `(?:log|sign)(?:ging|ning)?[-_ ]?(?:out|off)|end[-_ ]?session|(?:ab|aus)(?:melden|loggen)|(?:se )?d[ée]connecter|d[ée]connexion|
    cerrar[-_ ]?sesi[óo]n|salir|desconectar(?:se)?|esci|disconnetti(?:ti)?|sair|terminar[-_ ]?sess[ãa]o|uitloggen|afmelden|logga[-_ ]?ut|logg[-_ ]?ut|log[-_ ]?ud|
    kirjaudu[-_ ]?ulos|wyloguj(?: się)?|odhl[áa]sit(?: se)?|odhl[áa]siť(?: sa)?|kijelentkez[ée]s|deconectare|çıkış(?: yap)?|oturumu kapat|αποσύνδεση|
    выйти|выход|вийти|вихід|изход|יציאה|התנתק(?:ות)?|تسجيل الخروج|خروج|đăng xuất|keluar`.replace(/\n\s*/g, ""),
  );
  // These don't put spaces around words.
  const SIGN_OUT_UNSPACED = /ログアウト|サインアウト|로그아웃|退出登[录錄入]|登出|注销|ออกจากระบบ|लॉग ?आउट/;
  const ACCOUNT = WORDS_AROUND("(?:my )?(?:account|profile)|mein konto|mon compte|mi cuenta");
  const SIGN_IN = WORDS_AROUND("(?:log|sign)[-_ ]?(?:in|on)|(?:sign|log)[-_ ]?up|register|anmelden|einloggen|se connecter|connexion|iniciar sesión|accedi|entrar|inloggen");

  /** Everything that says what a link or button does, also when it is only a picture. */
  function namesOf(element) {
    const names = [element.textContent.slice(0, 200)];
    for (const part of [element, ...[...element.querySelectorAll("img, svg, [aria-label], [title]")].slice(0, 10)]) {
      for (const name of ["aria-label", "title", "alt", "value"]) names.push(part.getAttribute(name) ?? "");
    }
    return names.filter((name) => name.trim());
  }

  /**
   * Whether someone seems to be signed in on this page: it offers to sign out, or leads to an account and
   * doesn't offer to sign in. Opening a page there can mark something as read.
   */
  function isSignedIn(document) {
    let account = false;
    let signIn = false;
    for (const one of document.querySelectorAll("a[href], button, input[type=submit], input[type=button], input[type=image], form[action], [role=menuitem], [role=button]")) {
      const address = (one.getAttribute("href") ?? one.getAttribute("action") ?? "").slice(0, 300);
      const names = one.localName === "form" ? [address] : [address, ...namesOf(one).map((name) => name.trim()).filter((name) => name.length < 60)];
      if (names.some((name) => SIGN_OUT.test(name) || SIGN_OUT_UNSPACED.test(name))) return true;
      signIn ||= names.some((name) => SIGN_IN.test(name));
      account ||= names.some((name) => ACCOUNT.test(name));
    }
    return account && !signIn;
  }

  const MESSAGES = /^(?:messages?|messaging|inbox|e?mails?|webmail|notifications?|chats?|conversations?|dms?|unread|nachrichten|mensajes|courrier)$/;
  /** Pages that may count as read once they were loaded, such as a message. */
  const isMessage = (href) => {
    const { pathname, search } = new URL(href);
    return (decode(pathname + search) ?? "inbox").split(/[/?&=]/).some((part) => {
      const parts = words(part);
      return parts.length < TITLE_WORDS && parts.some((word) => MESSAGES.test(word));
    });
  };

  const PRIVATE_FIELD = 'input[type=password], input[autocomplete^="cc-"], input[autocomplete="one-time-code"]';
  /** Pages that take a password or a card number are left alone. */
  const isPrivate = (document) => document.querySelector(PRIVATE_FIELD) !== null;

  const SENSITIVE =
    /^(?:log(?:in|on|out)|sign(?:in|on|up|out)|register|auth|oauth2?|sso|passwords?|2fa|mfa|cart|basket|checkout|pay|payments?|billing|invoices?|orders?|purchases?|buy|receipts?|bookings?|reservations?|transfers?|bank(?:ing)?|warenkorb|kasse|zahlung|panier|paiement|carrito|pago|carrello|carrinho)$/;

  /** Addresses for signing in, buying and money, where an old copy could mislead. */
  function isSensitive(href) {
    const url = new URL(href);
    const text = decode(url.pathname + url.search + url.hash);
    return text === null || ACTION_PHRASES.test(text) || words(text).some((word) => SENSITIVE.test(word));
  }

  return { PRIVATE_FIELD, actsItself, safeUrl, safeLink, likelyNext, onScreen, isSignedIn, isMessage, isAction, isPrivate, isSensitive };
})();
