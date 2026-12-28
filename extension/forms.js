// Tells background.js that this page sends a form, before the browser leaves it. See faults.js.
addEventListener("formdata", () => chrome.runtime.sendMessage({ sendsForm: true }).catch(() => {}), true);
