const $ = (id) => document.getElementById(id);
const STATUS_URL = "http://127.0.0.1:19840/status";

/** What SkyMux says about itself, or null while it is off. */
const status = () =>
  fetch(STATUS_URL, { cache: "no-store", signal: AbortSignal.timeout(1000) }).then(
    (reply) => (reply.ok ? reply.json() : null),
    () => null,
  );

async function currentPage() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  return tab?.url?.startsWith("https://") ? tab : null;
}

function size(bytes) {
  const mb = bytes / 1e6;
  if (bytes === 0) return "0 MB";
  return mb < 0.1 ? "under 0.1 MB" : `${mb.toFixed(mb < 10 ? 1 : 0)} MB`;
}

async function show(site, running) {
  const saved = await chrome.storage.local.get({ on: true, wordsFirst: true, savedScreens: true, holdVideos: true, finishDownloads: true, offSites: [], totals: null });
  const { on, wordsFirst, savedScreens, holdVideos, finishDownloads, offSites, totals } = saved;
  const siteOn = !offSites.includes(site);
  const today = totals?.day === new Date().toDateString() ? totals : { loaded: 0, opened: 0, bytes: 0 };
  $("on").checked = on;
  $("words").checked = wordsFirst;
  $("screens").checked = savedScreens;
  $("finish").checked = finishDownloads;
  $("about").textContent = !on
    ? "Turn on to load the page you may open next while you read."
    : !running
      ? "Waiting for SkyMux. Turn it on to start."
      : site && !siteOn
        ? "Off for this site."
        : "While you read, SkyMux loads pages you may open next. On slow Wi-Fi, only the words of most.";
  $("hold-videos").checked = holdVideos;
  $("site-row").hidden = !site || !(on || wordsFirst || savedScreens || holdVideos);
  $("site").textContent = site ? `On ${site}` : "";
  $("site-on").checked = siteOn;
  $("loaded").textContent = today.loaded;
  $("opened").textContent = today.opened;
  $("data").textContent = size(today.bytes);
}

/** Express needs a server. */
function offerExpress(page, skymux) {
  const port = skymux?.http_port;
  if (!page || skymux?.mode !== "relay" || !(skymux.healthy_carriers > 0) || !Number.isInteger(port)) return;
  $("express").hidden = false;
  $("open-express").addEventListener("click", async () => {
    await chrome.tabs.update(page.id, { url: `http://127.0.0.1:${port}/page?url=${encodeURIComponent(page.url)}` });
    close();
  });
}

const [page, skymux] = await Promise.all([currentPage(), status()]);
const site = page && new URL(page.url).host;
const running = skymux !== null;
await show(site, running);
// From here on a switch slides. Opening the popup only shows how they are set.
document.body.getBoundingClientRect();
document.body.classList.add("ready");
offerExpress(page, skymux);
chrome.storage.onChanged.addListener(() => show(site, running));
$("on").addEventListener("change", ({ target }) => chrome.storage.local.set({ on: target.checked }));
$("words").addEventListener("change", ({ target }) => chrome.storage.local.set({ wordsFirst: target.checked }));
$("screens").addEventListener("change", ({ target }) => chrome.storage.local.set({ savedScreens: target.checked }));
$("hold-videos").addEventListener("change", ({ target }) => chrome.storage.local.set({ holdVideos: target.checked }));
$("finish").addEventListener("change", ({ target }) => chrome.storage.local.set({ finishDownloads: target.checked }));
$("site-on").addEventListener("change", async ({ target }) => {
  const { offSites } = await chrome.storage.local.get({ offSites: [] });
  const others = offSites.filter((other) => other !== site);
  await chrome.storage.local.set({ offSites: target.checked ? others : [...others, site] });
});
