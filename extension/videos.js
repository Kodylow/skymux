// Runs inside the page, before its own scripts. Keeps silent videos that start by themselves from
// loading until someone presses play. To the page this looks like a browser that doesn't allow
// autoplay, which sites already have to handle.
(() => {
  const media = HTMLMediaElement.prototype;
  const { play } = media;
  const src = Object.getOwnPropertyDescriptor(media, "src");
  /** Videos that were pressed. They act as if this script weren't here. */
  const started = new WeakSet();
  /** Video to the stream address it asked for, null if it has none, or undefined if not held. */
  const held = new Map();

  const isSilent = (video) => video.muted || video.defaultMuted || video.volume === 0;
  const mayPlay = (video) =>
    !(video instanceof HTMLVideoElement) || started.has(video) || !isSilent(video) || navigator.userActivation.isActive;

  function hold(video, isStream = false) {
    if (held.has(video)) return;
    for (const other of held.keys()) if (!other.isConnected) held.delete(other);
    held.set(video, null);
    // Otherwise the space would stay empty, and nothing would show that a video is there.
    if (!video.poster && !isStream) video.controls = true;
    // Even its first picture can cost megabytes, because the browser reads on while it can.
    video.preload = "none";
  }

  function release(video) {
    started.add(video);
    const stream = held.get(video);
    held.delete(video);
    if (stream) src.set.call(video, stream);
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
        hold(this, true);
        held.set(this, String(value));
        return;
      }
      if (held.get(this)) held.set(this, null);
      src.set.call(this, value);
    },
  });

  /** Holds a video that is in the page, whether it starts by itself or only loads ahead. */
  function check(video) {
    if (started.has(video) || !video.paused || (!video.autoplay && video.preload === "none")) return;
    // Unlike a player's own video, one with a file address needs nothing from it before it is pressed.
    const isPlayer = !video.autoplay && !isSilent(video) && !video.controls;
    if (isPlayer || (video.autoplay && mayPlay(video))) return;
    video.autoplay = false;
    hold(video);
  }
  const watch = new MutationObserver((changes) => {
    for (const { target, addedNodes } of changes) {
      if (target instanceof HTMLVideoElement) check(target);
      for (const node of addedNodes) {
        if (node instanceof HTMLVideoElement) check(node);
        else if (node instanceof Element) node.querySelectorAll("video").forEach(check);
      }
    }
  });
  watch.observe(document, { subtree: true, childList: true, attributes: true, attributeFilter: ["autoplay", "preload"] });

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
