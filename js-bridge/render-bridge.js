(() => {
  let userSeekHandler = null;
  let glContext = null;
  let fontsReadyLatched = false;
  let rafQueue = [];
  let nextRafId = 1;
  let activeFrame = null;
  let seekingActive = false;
  let activeVirtualTs = 0;
  let rafFlushScheduled = false;
  let rafPassesThisFrame = 0;
  const MAX_RAF_PASSES = 8;
  const nativeLog = console.log.bind(console);
  const nativeError = console.error.bind(console);

  // Bridge mode reserves one extra OSR row for the per-frame token sentinel. Hide that row from
  // responsive scene code while still allowing the fixed sentinel element to target it.
  const SENTINEL_ROWS = 2;
  const findPropertyGetter = (obj, prop) => {
    let cur = obj;
    while (cur) {
      const desc = Object.getOwnPropertyDescriptor(cur, prop);
      if (desc && typeof desc.get === "function") return desc.get;
      cur = Object.getPrototypeOf(cur);
    }
    return null;
  };
  const nativeInnerHeightGetter = findPropertyGetter(window, "innerHeight");
  const nativeViewportHeight = () => {
    if (nativeInnerHeightGetter) {
      try {
        const value = Number(nativeInnerHeightGetter.call(window));
        if (Number.isFinite(value)) return value;
      } catch (_) {}
    }
    return Number(window.innerHeight) || 0;
  };
  if (nativeInnerHeightGetter) {
    const innerHeightDescriptor = {
      configurable: true,
      enumerable: true,
      get() {
        return Math.max(0, Math.round(nativeViewportHeight()) - SENTINEL_ROWS);
      },
    };
    try {
      Object.defineProperty(window, "innerHeight", innerHeightDescriptor);
    } catch (_) {
      if (typeof Window !== "undefined") {
        try {
          Object.defineProperty(Window.prototype, "innerHeight", innerHeightDescriptor);
        } catch (_) {}
      }
    }
  }

  let frameSentinel = null;
  const setImportantStyle = (el, prop, value) => {
    el.style.setProperty(prop, value, "important");
  };
  const frameSentinelToken = (frame) => {
    return ((((frame >>> 0) + 1) & 0xFFFFFF) || 1) >>> 0;
  };
  const ensureFrameSentinel = () => {
    const root = document.body || document.documentElement;
    if (!root) return null;
    if (!frameSentinel || !frameSentinel.isConnected) {
      frameSentinel = document.createElement("div");
      frameSentinel.setAttribute("aria-hidden", "true");
      frameSentinel.setAttribute("data-cef-rs-frame-sentinel", "1");
      const top = Math.max(0, Math.round(nativeViewportHeight()) - SENTINEL_ROWS);
      setImportantStyle(frameSentinel, "position", "fixed");
      setImportantStyle(frameSentinel, "left", "0px");
      setImportantStyle(frameSentinel, "top", `${top}px`);
      setImportantStyle(frameSentinel, "width", "4px");
      setImportantStyle(frameSentinel, "height", "1px");
      setImportantStyle(frameSentinel, "min-width", "0");
      setImportantStyle(frameSentinel, "min-height", "0");
      setImportantStyle(frameSentinel, "max-width", "4px");
      setImportantStyle(frameSentinel, "max-height", "1px");
      setImportantStyle(frameSentinel, "padding", "0");
      setImportantStyle(frameSentinel, "margin", "0");
      setImportantStyle(frameSentinel, "border", "0");
      setImportantStyle(frameSentinel, "box-shadow", "none");
      setImportantStyle(frameSentinel, "transform", "none");
      setImportantStyle(frameSentinel, "opacity", "1");
      setImportantStyle(frameSentinel, "visibility", "visible");
      setImportantStyle(frameSentinel, "display", "block");
      setImportantStyle(frameSentinel, "pointer-events", "none");
      setImportantStyle(frameSentinel, "z-index", "2147483647");
      root.appendChild(frameSentinel);
    }
    return frameSentinel;
  };
  const paintFrameSentinel = (frame) => {
    const el = ensureFrameSentinel();
    if (!el) return;
    const token = frameSentinelToken(frame);
    const r = token & 0xFF;
    const g = (token >>> 8) & 0xFF;
    const b = (token >>> 16) & 0xFF;
    // Explicit alpha=1 keeps the sentinel strip opaque in transparent mode so RGB_premul == RGB_straight.
    // Changing the sentinel color every frame also guarantees a non-empty Blink/Viz paint commit
    // without dirtying (0, 0) and inflating the viewport damage bounding box.
    setImportantStyle(el, "background-color", `rgba(${r}, ${g}, ${b}, 1)`);
  };

  const flushRafQueue = () => {
    rafFlushScheduled = false;
    if (rafQueue.length === 0 || rafPassesThisFrame >= MAX_RAF_PASSES) return;
    rafPassesThisFrame++;
    const pending = rafQueue;
    rafQueue = [];
    for (const entry of pending) entry.cb(activeVirtualTs);
  };

  // Preserve the WebGL drawing buffer for OSR capture without touching 2D canvases.
  const origGetContext = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function (type, attrs) {
    if (type === "webgl" || type === "webgl2") {
      return origGetContext.call(this, type, { ...attrs, preserveDrawingBuffer: true });
    }
    return origGetContext.call(this, type, attrs);
  };

  // Deterministic rAF shim avoids external_begin_frame_enabled circular deadlock.
  window.requestAnimationFrame = (cb) => {
    const id = nextRafId++;
    rafQueue.push({ id, cb });
    if (seekingActive && !rafFlushScheduled && rafPassesThisFrame < MAX_RAF_PASSES) {
      rafFlushScheduled = true;
      setTimeout(flushRafQueue, 0);
    }
    return id;
  };
  window.cancelAnimationFrame = (id) => {
    rafQueue = rafQueue.filter((e) => e.id !== id);
  };

  window.addEventListener("error", (ev) => {
    nativeError(`__CEF_BRIDGE_ERROR__:${activeFrame ?? "init"}:${ev.message || "uncaught error"}`);
  });
  window.addEventListener("unhandledrejection", (ev) => {
    nativeError(`__CEF_BRIDGE_ERROR__:${activeFrame ?? "init"}:${ev.reason?.message || ev.reason || "unhandled rejection"}`);
  });

  window.__RENDER_BRIDGE__ = {
    register({ onSeekFrame, gl = null }) {
      userSeekHandler = onSeekFrame;
      glContext = gl;
      nativeLog("__CEF_BRIDGE_READY__");
    },

    seekFrame(frame, fps, totalFrames = null) {
      if (!userSeekHandler) {
        nativeError("__CEF_BRIDGE_ERROR__:init:no_handler");
        return;
      }
      activeFrame = frame;
      activeVirtualTs = (frame * 1000) / fps;
      rafPassesThisFrame = 0;
      seekingActive = true;
      const finishSync = () => {
        if (glContext) {
          glContext.flush();
        }
        paintFrameSentinel(frame);
        seekingActive = false;
        activeFrame = null;
        nativeLog(`__CEF_FRAME_READY__:${frame}`);
      };
      // Fast synchronous path (zero Promise/microtask allocations when fonts are latched
      // and onSeekFrame is synchronous with no queued rAF callbacks).
      if (fontsReadyLatched) {
        try {
          const res = userSeekHandler(frame, fps, totalFrames);
          if (!(res && typeof res.then === "function") && rafQueue.length === 0) {
            finishSync();
            return;
          }
          Promise.resolve(res).then(async () => {
            for (let i = 0; rafQueue.length > 0 && rafPassesThisFrame < MAX_RAF_PASSES && i < MAX_RAF_PASSES; i++) {
              flushRafQueue();
              await new Promise((r) => setTimeout(r, 0));
            }
            finishSync();
          }).catch((err) => {
            seekingActive = false;
            activeFrame = null;
            nativeError(`__CEF_BRIDGE_ERROR__:${frame}:${err?.message || err}`);
          });
          return;
        } catch (err) {
          seekingActive = false;
          activeFrame = null;
          nativeError(`__CEF_BRIDGE_ERROR__:${frame}:${err?.message || err}`);
          return;
        }
      }
      (async () => {
        try {
          if (document.fonts && document.fonts.ready) {
            await document.fonts.ready;
          }
          fontsReadyLatched = true;
          await userSeekHandler(frame, fps, totalFrames);
          for (let i = 0; rafQueue.length > 0 && rafPassesThisFrame < MAX_RAF_PASSES && i < MAX_RAF_PASSES; i++) {
            flushRafQueue();
            await new Promise((r) => setTimeout(r, 0));
          }
          finishSync();
        } catch (err) {
          seekingActive = false;
          activeFrame = null;
          nativeError(`__CEF_BRIDGE_ERROR__:${frame}:${err?.message || err}`);
        }
      })();
    },
  };
})();
