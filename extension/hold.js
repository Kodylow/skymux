// Prototype "pictures": while a page's words are on their way on a slow connection, its pictures wait.
// The browser refuses them for one tab at a time, and pictures.js in the page asks for them again.
const HOLD_LIMIT_MS = 10_000; // Shorter than this worker's own life, so no tab is left without pictures.

/** Tab to the timer that ends its hold. The rule for a tab has the tab's number. */
const held = new Map();
const rules = (change) => chrome.declarativeNetRequest.updateSessionRules(change).catch(() => {});

async function release(tab) {
  clearTimeout(held.get(tab));
  held.delete(tab);
  await rules({ removeRuleIds: [tab] });
}

/** `isOn` says whether pictures of a site wait right now. */
export function holdPictures(isOn) {
  // Rules outlive this worker.
  chrome.declarativeNetRequest.getSessionRules().then((left) => {
    const removeRuleIds = left.map(({ id }) => id).filter((id) => !held.has(id));
    if (removeRuleIds.length) rules({ removeRuleIds });
  });
  chrome.webNavigation.onBeforeNavigate.addListener(({ tabId, frameId, url, documentLifecycle }) => {
    if (frameId !== 0 || documentLifecycle === "prerender" || !url.startsWith("https://")) return;
    if (!isOn(new URL(url).host)) return void (held.has(tabId) && release(tabId));
    clearTimeout(held.get(tabId));
    held.set(tabId, setTimeout(release, HOLD_LIMIT_MS, tabId));
    const rule = { id: tabId, action: { type: "block" }, condition: { tabIds: [tabId], resourceTypes: ["image"] } };
    rules({ removeRuleIds: [tabId], addRules: [rule] });
  });
  chrome.webNavigation.onErrorOccurred.addListener(({ tabId, frameId }) => frameId === 0 && held.has(tabId) && release(tabId));
  chrome.tabs.onRemoved.addListener((tabId) => held.has(tabId) && release(tabId));
  chrome.runtime.onMessage.addListener((message, sender, answer) => {
    if (message.pictures !== "now" || !sender.tab) return;
    release(sender.tab.id).then(answer);
    return true;
  });
}
