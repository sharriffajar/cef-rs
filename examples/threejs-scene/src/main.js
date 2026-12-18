import * as THREE from "three";
import { EffectComposer } from "three/examples/jsm/postprocessing/EffectComposer.js";
import { RenderPass } from "three/examples/jsm/postprocessing/RenderPass.js";
import { UnrealBloomPass } from "three/examples/jsm/postprocessing/UnrealBloomPass.js";
import { OutputPass } from "three/examples/jsm/postprocessing/OutputPass.js";

const width = Math.max(16, window.innerWidth || 640);
const height = Math.max(16, window.innerHeight || 360);

const renderer = new THREE.WebGLRenderer({
  antialias: true,
  powerPreference: "high-performance",
  preserveDrawingBuffer: true,
});
renderer.setSize(width, height, false);
renderer.setPixelRatio(1);
renderer.shadowMap.enabled = true;
renderer.shadowMap.type = THREE.PCFSoftShadowMap;
renderer.toneMapping = THREE.ACESFilmicToneMapping;
renderer.toneMappingExposure = 1.15;
document.body.appendChild(renderer.domElement);

const scene = new THREE.Scene();
scene.background = new THREE.Color("#0b1120");
scene.fog = new THREE.Fog("#0b1120", 7, 18);

const camera = new THREE.PerspectiveCamera(42, width / height, 0.1, 100);
camera.position.set(0, 2.2, 6.2);
camera.lookAt(0, 0.4, 0);

// Studio 3-point lighting with real PCF soft shadows
const ambient = new THREE.AmbientLight(0xcbd5e1, 0.45);
scene.add(ambient);

const keyLight = new THREE.DirectionalLight(0xffffff, 2.4);
keyLight.position.set(4, 7, 5);
keyLight.castShadow = true;
keyLight.shadow.mapSize.set(1024, 1024);
keyLight.shadow.camera.near = 1;
keyLight.shadow.camera.far = 20;
scene.add(keyLight);

const rimLight = new THREE.PointLight(0x38bdf8, 12, 16);
rimLight.position.set(-4, 3, -2);
scene.add(rimLight);

const warmFill = new THREE.PointLight(0xf59e0b, 8, 14);
warmFill.position.set(3.5, 1.5, -2.5);
scene.add(warmFill);

// Procedural canvas PBR texture (tests Texture upload + mipmaps)
const texCanvas = document.createElement("canvas");
texCanvas.width = 256;
texCanvas.height = 256;
const tctx = texCanvas.getContext("2d");
tctx.fillStyle = "#1e293b";
tctx.fillRect(0, 0, 256, 256);
tctx.strokeStyle = "#334155";
tctx.lineWidth = 4;
for (let i = 0; i <= 256; i += 32) {
  tctx.beginPath();
  tctx.moveTo(i, 0);
  tctx.lineTo(i, 256);
  tctx.stroke();
  tctx.beginPath();
  tctx.moveTo(0, i);
  tctx.lineTo(256, i);
  tctx.stroke();
}
const floorTex = new THREE.CanvasTexture(texCanvas);
floorTex.wrapS = THREE.RepeatWrapping;
floorTex.wrapT = THREE.RepeatWrapping;
floorTex.repeat.set(8, 8);
floorTex.colorSpace = THREE.SRGBColorSpace;

const floor = new THREE.Mesh(
  new THREE.PlaneGeometry(24, 24),
  new THREE.MeshStandardMaterial({
    map: floorTex,
    roughness: 0.65,
    metalness: 0.2,
  })
);
floor.rotation.x = -Math.PI / 2;
floor.position.y = -1.25;
floor.receiveShadow = true;
scene.add(floor);

// Hero metallic PBR TorusKnot
const hero = new THREE.Mesh(
  new THREE.TorusKnotGeometry(0.95, 0.3, 128, 24),
  new THREE.MeshStandardMaterial({
    color: 0x3b82f6,
    roughness: 0.22,
    metalness: 0.78,
    emissive: 0x0f172a,
  })
);
hero.position.set(0, 0.5, 0);
hero.castShadow = true;
hero.receiveShadow = true;
scene.add(hero);

// Orbiting emissive satellites (exercises UnrealBloomPass)
const satellites = [];
const satColors = [0xf59e0b, 0x10b981, 0x38bdf8, 0xf43f5e];
for (let i = 0; i < 4; i++) {
  const mesh = new THREE.Mesh(
    new THREE.OctahedronGeometry(0.24, 0),
    new THREE.MeshStandardMaterial({
      color: satColors[i],
      emissive: satColors[i],
      emissiveIntensity: 1.4,
      roughness: 0.3,
      metalness: 0.4,
    })
  );
  mesh.castShadow = true;
  scene.add(mesh);
  satellites.push(mesh);
}

// Multi-pass EffectComposer (RenderPass -> UnrealBloomPass -> OutputPass)
const composer = new EffectComposer(renderer);
composer.setSize(width, height);
composer.addPass(new RenderPass(scene, camera));
composer.addPass(new UnrealBloomPass(new THREE.Vector2(width, height), 0.45, 0.4, 0.72));
composer.addPass(new OutputPass());

function renderAtFrame(frame, fps) {
  const w = Math.max(16, window.innerWidth || 640);
  const h = Math.max(16, window.innerHeight || 360);
  if (renderer.domElement.width !== w || renderer.domElement.height !== h) {
    renderer.setSize(w, h, false);
    composer.setSize(w, h);
    camera.aspect = w / h;
    camera.updateProjectionMatrix();
  }

  const t = frame / Math.max(1, fps);
  hero.rotation.x = 0.4 + t * 1.1;
  hero.rotation.y = 0.3 + t * 1.65;
  hero.position.y = 0.45 + Math.sin(t * Math.PI * 2) * 0.18;

  satellites.forEach((sat, idx) => {
    const angle = t * 2.2 + (idx * Math.PI) / 2;
    sat.position.set(Math.cos(angle) * 2.35, 0.4 + Math.sin(angle * 2) * 0.55, Math.sin(angle) * 2.35);
    sat.rotation.x = t * 2.5 + idx;
    sat.rotation.y = t * 1.8;
  });

  const camAngle = t * 0.45;
  camera.position.set(Math.sin(camAngle) * 6.0, 2.0 + Math.cos(t * 1.2) * 0.25, Math.cos(camAngle) * 6.0);
  camera.lookAt(0, 0.35, 0);

  composer.render();
}

renderAtFrame(0, 30);

if (new URLSearchParams(window.location.search).get("gpu_hud") === "1") {
  const gl = renderer.getContext();
  const dbg = gl.getExtension("WEBGL_debug_renderer_info");
  const vendor = dbg ? gl.getParameter(dbg.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR);
  const gpuRenderer = dbg
    ? gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL)
    : gl.getParameter(gl.RENDERER);
  const hud = document.createElement("div");
  hud.style.cssText =
    "position:fixed;top:12px;left:12px;padding:8px 12px;background:rgba(2,6,23,0.85);color:#38bdf8;font:600 13px/1.4 monospace;border:1px solid #38bdf8;border-radius:6px;z-index:99;";
  hud.textContent = `WEBGL: ${vendor} | ${gpuRenderer}`;
  document.body.appendChild(hud);
}

if (window.__RENDER_BRIDGE__) {
  window.__RENDER_BRIDGE__.register({
    gl: renderer.getContext(),
    onSeekFrame(frame, fps) {
      renderAtFrame(frame, fps);
    },
  });
}
