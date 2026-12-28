// Prototype "pictures": while a page's words are on their way on a slow connection, its pictures wait.
// The browser puts an empty one in their place, for one tab at a time, and pictures.js in the page asks for them again.
const HOLD_LIMIT_MS = 10_000; // Shorter than this worker's own life, so no tab is left without pictures.

const MOST_EARLY = 12; // Pictures on the first screen that may come before the rest.
// The page gives a picture that is refused no room, but this one keeps the room that the page set aside.
const EMPTY = "data:image/gif;base64,R0lGODlhAQABAAAAACH5BAEKAAEALAAAAAABAAEAAAICTAEAOw==";

/** Tab to { timer, ids }: what ends its hold, and the rules for it. */
const held = new Map();
let nextId = 1 + Math.floor(Math.random() * 1e9); // Unlike those of a worker before this one.
const rules = (change) => chrome.declarativeNetRequest.updateSessionRules(change).catch(() => {});

/**
 * Tells the page in a tab which pictures may come: "now" for all of them. An answer to its own message
 * won't do, because another listener in this worker may answer first, before the rules have changed.
 */
const tell = (tab, pictures) => chrome.tabs.sendMessage(tab, { pictures }, { frameId: 0 }).catch(() => {});

async function release(tab) {
  const { timer, ids = [] } = held.get(tab) ?? {};
  clearTimeout(timer);
  held.delete(tab);
  await rules({ removeRuleIds: ids });
  tell(tab, "now");
}

/** Lets a held tab have these pictures, which are on its screen. */
async function letThrough(tab, urls) {
  const hold = held.get(tab);
  if (!hold) return tell(tab, "now");
  const plain = urls.filter((url) => !/[*^|]/.test(url) && !url.includes("#") && url.length < 2000).slice(0, MOST_EARLY);
  const addRules = plain.map((url) => ({
    id: nextId++, priority: 2, action: { type: "allow" }, condition: { tabIds: [tab], resourceTypes: ["image"], urlFilter: `|${url}|` },
  }));
  hold.ids.push(...addRules.map(({ id }) => id));
  await rules({ addRules });
  tell(tab, plain);
}

/** What waits in a tab: the pictures of the page itself, but none in a frame that has an address. */
function hold(tabId, host) {
  const { timer, ids: old = [] } = held.get(tabId) ?? {};
  clearTimeout(timer);
  const ids = [nextId++, nextId++];
  held.set(tabId, { timer: setTimeout(release, HOLD_LIMIT_MS, tabId), ids, host });
  return rules({
    removeRuleIds: old,
    addRules: [
      { id: ids[0], action: { type: "redirect", redirect: { url: EMPTY } }, condition: { tabIds: [tabId], resourceTypes: ["image"], initiatorDomains: [host] } },
      { id: ids[1], priority: 3, action: { type: "allowAllRequests" }, condition: { tabIds: [tabId], resourceTypes: ["sub_frame"] } },
    ],
  });
}

/** `isOn` says whether pictures of a site wait right now. */
export function holdPictures(isOn) {
  // Rules outlive this worker.
  chrome.declarativeNetRequest.getSessionRules().then((left) => {
    const removeRuleIds = left.map(({ id }) => id).filter((id) => ![...held.values()].some(({ ids }) => ids.includes(id)));
    if (removeRuleIds.length) rules({ removeRuleIds });
  });
  chrome.webNavigation.onBeforeNavigate.addListener(({ tabId, frameId, url, documentLifecycle }) => {
    if (frameId !== 0 || documentLifecycle === "prerender" || !url.startsWith("https://")) return;
    const { host, hostname } = new URL(url);
    if (isOn(host)) hold(tabId, hostname);
    else if (held.has(tabId)) release(tabId);
  });
  chrome.webNavigation.onCommitted.addListener(({ tabId, frameId, url, documentLifecycle }) => {
    if (frameId !== 0 || documentLifecycle === "prerender" || !held.has(tabId)) return;
    if (!url.startsWith("https://")) return void release(tabId);
    const { hostname } = new URL(url); // The site may have sent the browser elsewhere.
    if (hostname !== held.get(tabId).host) hold(tabId, hostname);
    // Whether pictures.js runs is decided apart from the hold. Without it nothing would bring them back.
    const target = { tabId, frameIds: [0] };
    chrome.scripting.executeScript({ target, files: ["pictures.js"], injectImmediately: true }).catch(() => release(tabId));
  });
  chrome.webNavigation.onErrorOccurred.addListener(({ tabId, frameId }) => frameId === 0 && held.has(tabId) && release(tabId));
  chrome.tabs.onRemoved.addListener((tabId) => held.has(tabId) && release(tabId));
  chrome.runtime.onMessage.addListener((message, sender) => {
    if (!message.pictures || !sender.tab) return;
    if (message.pictures === "now") release(sender.tab.id);
    else letThrough(sender.tab.id, message.pictures);
  });
}
