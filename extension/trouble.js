// The page shown instead of one that didn't open. Keeps looking, and corrects itself when the cause changes.
import { findTrouble } from "./faults.js";

const LOOK_AGAIN_MS = 2000;
const HIDDEN_MS = 15_000; // Someone who went to another tab still finds the page there later.
// Goes around SkyMux, and a network that wants a sign-in answers it with its own page.
const SIGN_IN_PAGE = "http://connectivitycheck.gstatic.com/generate_204";

const about = new URLSearchParams(location.hash.slice(1));
const url = about.get("url");
const returns = about.has("returns");
if (!/^https?:/.test(url)) throw new Error("not a page");
const site = new URL(url).host.replace(/^www\./, "");
const $ = (id) => document.getElementById(id);
const back = `Your page opens by itself when it's back.`;

/** Cause, what happens next, and the one thing to do. */
const WORDS = {
  no_network: ["This computer isn't on any network", returns ? `Connect it to the Wi-Fi. ${back}` : "Connect it to the Wi-Fi."],
  no_internet: ["This Wi-Fi has no internet right now", `Nothing answers, with or without SkyMux.${returns ? ` ${back}` : ""}`],
  sign_in: ["This Wi-Fi wants you to sign in", returns ? "Your page opens by itself once you have." : "", "Open the sign-in page", SIGN_IN_PAGE],
  refused: ["The SkyMux server refused your pass", "Turn SkyMux off to go on now, or connect it again with a new code."],
  server: ["The SkyMux server doesn't answer", "The internet works without it. Turn SkyMux off to go on now."],
  none: [`${site} didn't open`, "Another site just answered through SkyMux, so it's probably this one."],
  unsure: ["Something is wrong, and it isn't clear what", ""],
};

async function open() {
  await chrome.runtime.sendMessage({ asksAgain: true }).catch(() => {});
  location.replace(url);
}

let shown = null;
function show(trouble) {
  if (trouble === shown || !WORDS[trouble]) return;
  shown = trouble;
  const [cause, next, act = "Try again", to = url] = WORDS[trouble];
  document.title = cause;
  // Unchanged words are left alone, so that a screen reader says them once.
  $("cause").textContent = cause;
  $("next").textContent = next;
  $("act").textContent = act;
  $("act").href = to;
  $("act").target = to === url ? "" : "_blank";
}

$("page").textContent = url;
$("act").addEventListener("click", (event) => {
  if ($("act").target) return;
  event.preventDefault();
  open();
});

const first = about.get("trouble");
show(first);
if (returns && first !== "none") {
  while (true) {
    const trouble = await findTrouble();
    if (trouble === "none") {
      await open();
      break;
    }
    if (trouble) show(trouble);
    await new Promise((done) => {
      setTimeout(done, document.hidden ? HIDDEN_MS : LOOK_AGAIN_MS);
      document.addEventListener("visibilitychange", done, { once: true });
    });
  }
}
