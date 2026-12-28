// Prototype. When a page doesn't open, says whose fault it is instead of leaving that to the browser,
// which blames the site. SkyMux finds the cause by trying the internet without itself.
//
// `trouble` in the prototype setting: "answer" replaces the browser's error page. "return" also speaks up
// before the browser gives up, and opens the page by itself once the connection is back.

const TROUBLE_URL = "http://127.0.0.1:19840/trouble";
const PATIENCE_MS = 5000; // A page over a slow satellite has started to arrive by then.
/** Errors that say nothing about who failed. */
const NO_ANSWER =
  /^net::ERR_(?:NAME_NOT_RESOLVED|TIMED_OUT|CONNECTION_\w+|TUNNEL_CONNECTION_FAILED|EMPTY_RESPONSE|INTERNET_DISCONNECTED|ADDRESS_UNREACHABLE|NETWORK_\w+|HTTP2_PING_FAILED|QUIC_PROTOCOL_ERROR)$/;
const WRONG_ANSWER = /^net::ERR_(?:CERT_\w+|SSL_\w+)$/;

/** What SkyMux found, or null if it is off. Takes up to nine seconds. */
export async function findTrouble() {
  try {
    const reply = await fetch(TROUBLE_URL, { cache: "no-store", signal: AbortSignal.timeout(12_000) });
    return reply.ok ? (await reply.json()).trouble : null;
  } catch {
    return null;
  }
}

/** `chosen` tells which prototype is on, if any. */
export function explainFailures(chosen) {
  /** Tab to the page it is waiting for. */
  const waiting = new Map();
  // Opening a form's address again would lose what was typed, so a tab that sends one keeps the browser's
  // own page. Kept in the session, because the browser may stop this worker while a page loads.
  const formKey = (tab) => `form-${tab}`;

  /** Tab to the page that it was last told about, until the reader asks for that page again. */
  const told = new Map();

  function show(tab, url, trouble, returns) {
    const page = new URL(chrome.runtime.getURL("trouble.html"));
    page.hash = new URLSearchParams({ url, trouble, ...(returns && { returns }) });
    told.set(tab, url);
    chrome.tabs.update(tab, { url: page.href }).catch(() => {}); // Closed meanwhile.
  }

  const isTopPage = ({ frameId, url }) => frameId === 0 && /^https?:/.test(url);
  const sentForm = async (tab) => Boolean((await chrome.storage.session.get(formKey(tab)))[formKey(tab)]);

  chrome.runtime.onMessage.addListener((message, sender) => {
    if (message.sendsForm && sender.tab) chrome.storage.session.set({ [formKey(sender.tab.id)]: true });
    if (message.asksAgain && sender.tab) told.delete(sender.tab.id);
  });

  chrome.webNavigation.onBeforeNavigate.addListener(async (page) => {
    if (page.frameId !== 0) return;
    const mine = { url: page.url };
    waiting.set(page.tabId, mine);
    if (!isTopPage(page) || (await chosen()) !== "return") return;
    await new Promise((done) => setTimeout(done, PATIENCE_MS));
    while (waiting.get(page.tabId) === mine && !(await sentForm(page.tabId))) {
      const trouble = await findTrouble();
      if (waiting.get(page.tabId) !== mine || trouble === null) return;
      if (!["none", "checking", "unsure"].includes(trouble)) {
        waiting.delete(page.tabId);
        return show(page.tabId, page.url, trouble, true);
      }
      await new Promise((done) => setTimeout(done, PATIENCE_MS));
    }
  });
  chrome.webNavigation.onCommitted.addListener(({ tabId, frameId, url }) => {
    if (frameId !== 0) return;
    waiting.delete(tabId);
    if (!isTopPage({ frameId, url })) return;
    told.delete(tabId);
    chrome.storage.session.remove(formKey(tabId));
  });
  chrome.tabs.onRemoved.addListener((tab) => {
    waiting.delete(tab);
    chrome.storage.session.remove(formKey(tab));
    told.delete(tab);
  });

  chrome.webNavigation.onErrorOccurred.addListener(async (page) => {
    if (!isTopPage(page)) return;
    waiting.delete(page.tabId);
    const isWrong = WRONG_ANSWER.test(page.error);
    if (!isWrong && !NO_ANSWER.test(page.error)) return;
    const prototype = await chosen();
    if (!prototype || (await sentForm(page.tabId))) return;
    // The reader went back from our page and met the failed one again. Go on to the one before.
    if (told.get(page.tabId) === page.url) return chrome.tabs.goBack(page.tabId).catch(() => {});
    const trouble = await findTrouble();
    // Off, or a warning about the site's certificate that only the browser may answer.
    if (trouble === null || (isWrong && trouble !== "sign_in")) return;
    const tab = await chrome.tabs.get(page.tabId).catch(() => null);
    if (waiting.has(page.tabId) || !tab || (tab.pendingUrl ?? tab.url) !== page.url) return; // The reader went on.
    show(page.tabId, page.url, trouble, prototype === "return");
  });
}
