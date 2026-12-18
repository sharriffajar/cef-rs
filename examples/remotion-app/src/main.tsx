import React, { useEffect, useRef } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { Player, type PlayerRef } from "@remotion/player";
import {
  AbsoluteFill,
  Img,
  Sequence,
  interpolate,
  spring,
  useCurrentFrame,
  useVideoConfig,
} from "remotion";

const BADGE_SVG_DATA_URI =
  "data:image/svg+xml;utf8," +
  encodeURIComponent(
    `<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96" viewBox="0 0 96 96">
      <rect width="96" height="96" rx="20" fill="#2563eb"/>
      <path d="M26 30 L48 18 L70 30 L70 66 L48 78 L26 66 Z" fill="none" stroke="#ffffff" stroke-width="6"/>
      <circle cx="48" cy="48" r="10" fill="#f59e0b"/>
    </svg>`
  );

const DemoComposition: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps, durationInFrames, width, height } = useVideoConfig();

  const introScale = spring({
    frame,
    fps,
    config: { damping: 14, stiffness: 120 },
  });

  const progress = interpolate(frame, [0, durationInFrames - 1], [0, 1], {
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });

  const badgeRotate = interpolate(frame, [0, durationInFrames], [0, 360]);

  return (
    <AbsoluteFill
      style={{
        backgroundColor: "#0f172a",
        color: "#f8fafc",
        fontFamily: "system-ui, -apple-system, sans-serif",
        padding: 40,
        display: "flex",
        flexDirection: "column",
        justifyContent: "space-between",
      }}
    >
      <div style={{ display: "flex", alignItems: "center", gap: 20 }}>
        <div
          style={{
            transform: `scale(${0.6 + introScale * 0.4}) rotate(${badgeRotate}deg)`,
            width: 72,
            height: 72,
          }}
        >
          <Img src={BADGE_SVG_DATA_URI} style={{ width: 72, height: 72, display: "block" }} />
        </div>
        <div>
          <div style={{ fontSize: 30, fontWeight: 700, letterSpacing: "-0.02em" }}>
            Real Remotion Composition
          </div>
          <div style={{ fontSize: 16, color: "#94a3b8", fontFamily: "monospace", marginTop: 4 }}>
            useCurrentFrame() = {String(frame).padStart(3, "0")} / {durationInFrames} | {width}x
            {height} @ {fps}fps
          </div>
        </div>
      </div>

      <Sequence from={10} layout="none">
        <div
          style={{
            background: "rgba(37, 99, 235, 0.18)",
            border: "1px solid #3b82f6",
            borderRadius: 10,
            padding: "14px 20px",
            fontSize: 18,
            color: "#bfdbfe",
            fontWeight: 600,
          }}
        >
          Sequence(from=10) Active — spring() &amp; interpolate() verified
        </div>
      </Sequence>

      <div>
        <div
          style={{
            width: "100%",
            height: 18,
            backgroundColor: "#1e293b",
            borderRadius: 9,
            overflow: "hidden",
            border: "1px solid #334155",
          }}
        >
          <div
            style={{
              width: `${Math.max(2, Math.round(progress * 100))}%`,
              height: "100%",
              backgroundColor: "#3b82f6",
            }}
          />
        </div>
      </div>
    </AbsoluteFill>
  );
};

const App: React.FC = () => {
  const playerRef = useRef<PlayerRef>(null);
  const w = Math.max(16, window.innerWidth || 640);
  const h = Math.max(16, window.innerHeight || 360);

  useEffect(() => {
    const adapter = (window as unknown as {
      __REMOTION_ADAPTER__?: {
        attachPlayer: (opts: {
          playerRef: React.RefObject<PlayerRef | null>;
          flushSync?: typeof flushSync;
        }) => void;
      };
    }).__REMOTION_ADAPTER__;

    if (adapter && playerRef.current) {
      adapter.attachPlayer({ playerRef, flushSync });
    }
  }, []);

  return (
    <Player
      ref={playerRef}
      component={DemoComposition}
      durationInFrames={60}
      compositionWidth={w}
      compositionHeight={h}
      fps={30}
      controls={false}
      autoPlay={false}
      style={{ width: "100vw", height: "100vh" }}
    />
  );
};

createRoot(document.getElementById("root")!).render(<App />);
