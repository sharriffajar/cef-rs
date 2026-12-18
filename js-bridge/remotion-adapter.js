(() => {
  const POLL_INTERVAL_MS = 5;

  const waitForHandlesToDrain = (getPendingHandles) =>
    new Promise((resolve, reject) => {
      const check = () => {
        try {
          const pending = getPendingHandles();
          const count = Array.isArray(pending) ? pending.length : Number(pending || 0);
          if (count <= 0) {
            resolve();
            return;
          }
          setTimeout(check, POLL_INTERVAL_MS);
        } catch (err) {
          reject(err);
        }
      };
      check();
    });

  const waitForImagesToDecode = async () => {
    const imgs = Array.from(document.querySelectorAll("img"));
    if (imgs.length === 0) return;
    await Promise.all(
      imgs.map((img) => {
        if (img.complete && img.naturalWidth > 0) {
          return typeof img.decode === "function" ? img.decode().catch(() => {}) : Promise.resolve();
        }
        return new Promise((resolve) => {
          const done = () => {
            img.removeEventListener("load", done);
            img.removeEventListener("error", done);
            if (typeof img.decode === "function") {
              img.decode().catch(() => {}).finally(resolve);
            } else {
              resolve();
            }
          };
          img.addEventListener("load", done, { once: true });
          img.addEventListener("error", done, { once: true });
        });
      })
    );
  };

  /**
   * Dedicated Remotion adapter for cef-rs-renderer (Milestone 5).
   * Supports both custom delayRender/continueRender harnesses (`attach`)
   * and real `@remotion/player` instances (`attachPlayer`).
   */
  window.__REMOTION_ADAPTER__ = {
    attach({ setFrame, getPendingHandles, gl = null, waitForImages = true }) {
      if (!window.__RENDER_BRIDGE__) {
        throw new Error(
          "window.__RENDER_BRIDGE__ is missing. Ensure render-bridge.js is injected before attaching the Remotion adapter."
        );
      }
      if (typeof setFrame !== "function") {
        throw new Error("Remotion adapter requires a setFrame(frame, fps, totalFrames) callback.");
      }
      if (typeof getPendingHandles !== "function") {
        throw new Error("Remotion adapter requires a getPendingHandles() callback.");
      }

      window.__RENDER_BRIDGE__.register({
        gl,
        async onSeekFrame(frame, fps, totalFrames) {
          await setFrame(frame, fps, totalFrames);
          await waitForHandlesToDrain(getPendingHandles);
          if (waitForImages) {
            await waitForImagesToDecode();
          }
        },
      });
    },

    /**
     * Connects a real `@remotion/player` ref (exposing `.seekTo(frame)` and `.pause()`)
     * directly to `window.__RENDER_BRIDGE__` with synchronous/deterministic React commit
     * flushing, automatic image decoding, and optional pending handle draining.
     */
    attachPlayer({
      playerRef,
      flushSync = null,
      getPendingHandles = () => [],
      gl = null,
      waitForImages = true,
    }) {
      if (!playerRef) {
        throw new Error("Remotion adapter attachPlayer requires a React playerRef.");
      }
      const flushMacrotask = () =>
        new Promise((resolve) => {
          if (typeof MessageChannel !== "undefined") {
            const channel = new MessageChannel();
            channel.port1.onmessage = () => resolve();
            channel.port2.postMessage(null);
          } else {
            setTimeout(resolve, 0);
          }
        });

      this.attach({
        gl,
        waitForImages,
        getPendingHandles,
        async setFrame(frame) {
          const player = playerRef.current;
          if (!player || typeof player.seekTo !== "function") {
            throw new Error("Remotion Player ref is not mounted or missing seekTo().");
          }
          if (typeof player.pause === "function") {
            player.pause();
          }

          const currentBefore =
            typeof player.getCurrentFrame === "function" ? player.getCurrentFrame() : null;
          let waitSeekEvent = Promise.resolve();
          if (
            currentBefore !== frame &&
            typeof player.addEventListener === "function" &&
            typeof player.removeEventListener === "function"
          ) {
            waitSeekEvent = new Promise((resolve) => {
              let settled = false;
              const done = () => {
                if (settled) return;
                settled = true;
                player.removeEventListener("frameupdate", onUpdate);
                player.removeEventListener("seeked", onUpdate);
                resolve();
              };
              const onUpdate = () => {
                if (typeof player.getCurrentFrame !== "function" || player.getCurrentFrame() === frame) {
                  done();
                }
              };
              player.addEventListener("frameupdate", onUpdate);
              player.addEventListener("seeked", onUpdate);
              setTimeout(done, 40);
            });
          }

          if (typeof flushSync === "function") {
            flushSync(() => {
              player.seekTo(frame);
            });
          } else {
            player.seekTo(frame);
          }

          await waitSeekEvent;
          // Flush React 18 scheduler tasks and post-commit layout/passive effects.
          await flushMacrotask();
          await new Promise((resolve) => setTimeout(resolve, 0));
          await flushMacrotask();
          if (document.documentElement) {
            void document.documentElement.offsetHeight;
          }
        },
      });
    },
  };
})();
