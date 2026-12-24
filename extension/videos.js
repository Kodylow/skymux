// Runs inside the page, before its own scripts. Keeps silent videos that start by themselves from
// loading until someone presses play. To the page this looks like a browser that doesn't allow
// autoplay, which sites already have to handle.
(() => {
  const media = HTMLMediaElement.prototype;
  const { play } = media;
  const src = Object.getOwnPropertyDescriptor(media, "src");
  const { revokeObjectURL } = URL;
  /** Videos that were pressed. They act as if this script weren't here. */
  const started = new WeakSet();
  /** Video to the address of the stream it asked for, if any. */
  const held = new Map();
  /** Addresses that the page gave up while a held video still needs them. */
  const outdated = new Set();

  const isSilent = (video) => video.muted || video.defaultMuted || video.volume === 0;
  const mayPlay = (video) =>
    !(video instanceof HTMLVideoElement) ||
    started.has(video) ||
    !isSilent(video) ||
    navigator.userActivation.isActive ||
    // A camera or a call, which arrives whether or not it is shown.
    video.srcObject;

  /** Until then nothing loads, and the browser's own controls would be dead. */
  const hasFile = (video) => video.hasAttribute("src") || video.querySelector("source");

  function hold(video, stream) {
    if (held.has(video)) {
      if (stream) held.set(video, stream);
      return;
    }
    for (const other of held.keys()) if (!other.isConnected) held.delete(other);
    held.set(video, stream);
    // Otherwise the space would stay empty, and nothing would show that a video is there.
    if (!video.poster && hasFile(video)) video.controls = true;
    video.autoplay = false;
    // Even its first picture can cost megabytes, because the browser reads on while it can.
    video.preload = "none";
  }

  function release(video) {
    started.add(video);
    const stream = held.get(video);
    held.delete(video);
    if (!stream) return;
    src.set.call(video, stream);
    if (outdated.delete(stream)) {
      video.addEventListener("loadeddata", () => revokeObjectURL.call(URL, stream), { once: true });
    }
  }

  media.play = function () {
    if (mayPlay(this)) {
      release(this);
      return play.call(this);
    }
    hold(this);
    return Promise.reject(new DOMException("play() failed because the user didn't interact with the document first.", "NotAllowedError"));
  };

  // A player with a stream of its own loads ahead as soon as the video takes the stream.
  Object.defineProperty(media, "src", {
    ...src,
    get() {
      return held.get(this) ?? src.get.call(this);
    },
    set(value) {
      if (String(value).startsWith("blob:") && !mayPlay(this)) {
        hold(this, String(value));
        return;
      }
      if (held.has(this)) held.set(this, undefined);
      src.set.call(this, value);
      // Before the browser starts on it.
      if (this instanceof HTMLVideoElement && this.isConnected) check(this);
    },
  });
  URL.revokeObjectURL = function (address) {
    if ([...held.values()].includes(address)) outdated.add(address);
    else revokeObjectURL.call(URL, address);
  };

  /** Holds a video that is in the page, whether it starts by itself or only loads ahead. */
  function check(video) {
    if (started.has(video) || !video.paused || (!video.autoplay && video.preload === "none")) return;
    if (!hasFile(video)) return;
    // Unlike a player's own video, one with a file address needs nothing from it before it is pressed.
    const isPlayer = !video.autoplay && !isSilent(video) && !video.controls;
    if (isPlayer || (video.autoplay && mayPlay(video))) return;
    hold(video);
  }
  const watch = new MutationObserver((changes) => {
    for (const { target, addedNodes } of changes) {
      if (target instanceof HTMLVideoElement) check(target);
      for (const node of addedNodes) {
        if (node instanceof HTMLVideoElement) check(node);
        else if (node instanceof HTMLSourceElement && target instanceof HTMLVideoElement) check(target);
        else if (node instanceof Element) node.querySelectorAll("video").forEach(check);
      }
    }
  });
  watch.observe(document, { subtree: true, childList: true, attributes: true, attributeFilter: ["autoplay", "preload", "src"] });

  // A press on a held video starts it, unless it belongs to something that the page does itself.
  const isOver = ({ clientX: x, clientY: y }, video) => {
    const { left, right, top, bottom } = video.getBoundingClientRect();
    return left <= x && x <= right && top <= y && y <= bottom;
  };
  addEventListener(
    "click",
    (event) => {
      if (!event.isTrusted || !held.size) return;
      const [target] = event.composedPath();
      if (!(target instanceof Element)) return;
      for (const video of [...held.keys()]) {
        if (!isOver(event, video)) continue;
        release(video);
        if (target !== video && target.closest("a, button, input, [role=button]")) continue;
        // The browser's own controls may do nothing yet, or may have started it by then.
        setTimeout(() => video.paused && play.call(video).catch(() => {}));
      }
    },
    true,
  );
})();
