// Carries on with downloads that broke off because the connection was lost, once SkyMux is connected
// again. The browser asks the site for the missing part only. Nothing here reads what is downloaded.

const ALARM = "downloads";
const POLL_MS = 1000;
const POLL_FOR_MS = 20_000; // The browser stops an idle worker after 30 seconds. An alarm takes over.
const GIVE_UP_AFTER_MS = 24 * 60 * 60 * 1000;
const TRIES_WITHOUT_PROGRESS = 5;
const LOST_CONNECTION = [
  "NETWORK_FAILED",
  "NETWORK_TIMEOUT",
  "NETWORK_DISCONNECTED",
  "NETWORK_SERVER_DOWN",
  "SERVER_UNREACHABLE",
  "SERVER_CONTENT_LENGTH_MISMATCH", // The connection closed before the end.
];

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** Downloads worth another try. What the reader cancelled or paused is not among them. */
async function broken() {
  const { finishDownloads } = await chrome.storage.local.get({ finishDownloads: true });
  if (!finishDownloads) return [];
  const { downloadTries = {} } = await chrome.storage.session.get("downloadTries");
  // Asking only for interrupted ones finds nothing in Chromium 159.
  const items = await chrome.downloads.search({ orderBy: ["-startTime"], limit: 200 });
  return items.filter(
    ({ id, state, canResume, error, startTime, bytesReceived }) =>
      state === "interrupted" &&
      canResume &&
      LOST_CONNECTION.includes(error) &&
      Date.now() - Date.parse(startTime) < GIVE_UP_AFTER_MS &&
      !(downloadTries[id]?.bytes === bytesReceived && downloadTries[id].tries >= TRIES_WITHOUT_PROGRESS),
  );
}

async function resume({ id, bytesReceived }) {
  const { downloadTries = {} } = await chrome.storage.session.get("downloadTries");
  const last = downloadTries[id];
  const tries = last?.bytes === bytesReceived ? last.tries + 1 : 1;
  await chrome.storage.session.set({ downloadTries: { ...downloadTries, [id]: { bytes: bytesReceived, tries } } });
  await chrome.downloads.resume(id).catch(() => {}); // It may be gone or running again by now.
}

let working = false;

/** Waits for SkyMux to be connected, then resumes what broke off. */
async function carryOn(isConnected) {
  if (working) return;
  working = true;
  try {
    const until = Date.now() + POLL_FOR_MS;
    let items = await broken();
    while (items.length && Date.now() < until) {
      if (await isConnected()) for (const item of items) await resume(item);
      await sleep(POLL_MS);
      items = await broken();
    }
    if (items.length) await chrome.alarms.create(ALARM, { delayInMinutes: 0.5 });
  } finally {
    working = false;
  }
}

export function finishDownloads(isConnected) {
  const look = () => carryOn(isConnected);
  chrome.downloads.onChanged.addListener(({ state }) => state?.current === "interrupted" && look());
  chrome.alarms.onAlarm.addListener(({ name }) => name === ALARM && look());
  chrome.storage.onChanged.addListener(({ finishDownloads }) => finishDownloads?.newValue && look());
  chrome.runtime.onStartup.addListener(look);
}
