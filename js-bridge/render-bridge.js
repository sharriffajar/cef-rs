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
  const nativeRaf = window.requestAnimationFrame.bind(window);
  const nativeLog = console.log.bind(console);
  const nativeError = console.error.bind(console);
  const active2dContexts = new Set();
  let damageSentinel = null;
  let damageToggle = false;
  const markCompositorDamage = () => {
    const root = document.body || document.documentElement;
    if (!root) return;
    if (!damageSentinel || !damageSentinel.isConnected) {
      damageSentinel = document.createElement("div");
      damageSentinel.setAttribute("aria-hidden", "true");
      damageSentinel.style.cssText =
        "position:fixed;left:0;top:0;width:1px;height:1px;pointer-events:none;z-index:-2147483648;background:#000;";
      root.appendChild(damageSentinel);
    }
    damageToggle = !damageToggle;
    // Alpha 0.001 vs 0.0015 both quantize to 0 in 8-bit BGRA (zero visual change)
    // while guaranteeing a non-empty Blink/Viz paint commit even on 100% static hold frames.
    damageSentinel.style.opacity = damageToggle ? "0.001" : "0.0015";
  };

  const flushRafQueue = () => {
    rafFlushScheduled = false;
    if (rafQueue.length === 0 || rafPassesThisFrame >= MAX_RAF_PASSES) return;
    rafPassesThisFrame++;
    const pending = rafQueue;
    rafQueue = [];
    for (const entry of pending) entry.cb(activeVirtualTs);
  };

  // Preserve WebGL drawing buffer for OSR capture and track 2D contexts for Skia flushing.
  const origGetContext = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function (type, attrs) {
    if (type === "webgl" || type === "webgl2") {
      return origGetContext.call(this, type, { ...attrs, preserveDrawingBuffer: true });
    }
    const ctx = origGetContext.call(this, type, attrs);
    if (type === "2d" && ctx) active2dContexts.add(ctx);
    return ctx;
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

    async seekFrame(frame, fps, totalFrames = null) {
      if (!userSeekHandler) {
        nativeError("__CEF_BRIDGE_ERROR__:init:no_handler");
        return;
      }
      activeFrame = frame;
      activeVirtualTs = (frame * 1000) / fps;
      rafPassesThisFrame = 0;
      seekingActive = true;
      try {
        if (!fontsReadyLatched && document.fonts && document.fonts.ready) {
          await document.fonts.ready;
          fontsReadyLatched = true;
        }
        await userSeekHandler(frame, fps, totalFrames);
        for (let i = 0; rafQueue.length > 0 && rafPassesThisFrame < MAX_RAF_PASSES && i < MAX_RAF_PASSES; i++) {
          flushRafQueue();
          await new Promise((r) => setTimeout(r, 0));
        }
        if (glContext) {
          // Ensure WebGL draw calls complete before Blink commits the texture mailbox to Viz.
          glContext.finish();
        }
        for (const ctx2d of active2dContexts) {
          try {
            if (ctx2d.canvas?.width > 0 && ctx2d.canvas?.height > 0) ctx2d.getImageData(0, 0, 1, 1);
          } catch (_) {}
        }
        markCompositorDamage();
        if (document.documentElement) void document.documentElement.offsetHeight;
        // Mandatory 2-phase Blink/Viz commit barrier for ALL scenes (WebGL + DOM + 2D Canvas).
        // Guarantees Blink commits both DOM and WebGL texture mailbox to Viz before TriggerPaint.
        await new Promise((resolve) => {
          nativeRaf(() => {
            nativeRaf(resolve);
            nativeLog(`__CEF_FRAME_COMMIT__:${frame}`);
          });
          nativeLog(`__CEF_FRAME_SEEKED__:${frame}`);
        });
        nativeLog(`__CEF_FRAME_READY__:${frame}`);
      } catch (err) {
        nativeError(`__CEF_BRIDGE_ERROR__:${frame}:${err?.message || err}`);
      } finally {
        seekingActive = false;
        activeFrame = null;
      }
    },
  };
})();
