// 3D VRM character layer for the OpenClaw Voice avatar.
//
// voice-avatar.js owns the voice state machine and computes, every frame, how open the eyes are,
// how much she smiles, how far and how round the mouth opens, head tilt/nod and the sleep phase.
// This module turns those numbers into VRM expressions (blink, happy, relaxed, aa/ih/ou/ee/oh) and
// humanoid bone rotations (arms down, breathing, head, gaze), then lets three-vrm run spring-bone
// hair/cloth physics. It renders into a transparent canvas, so the background layer shows through.
// three.js + three-vrm are loaded lazily from ../vendor/vrm-bundle.js only when a 3D character is
// selected.

const BUNDLE_URL = new URL('../vendor/vrm-bundle.js', import.meta.url).href;

let bundlePromise = null;
const loadBundle = () => (bundlePromise ||= import(BUNDLE_URL));

// Imported models are addressed by content id, so a cached copy never goes stale; keep a few.
const MODEL_CACHE = 'oc-voice-avatars-v1';
const MODEL_CACHE_KEEP = 4;

async function fetchModel(url, headers) {
  const cache = typeof caches !== 'undefined' ? await caches.open(MODEL_CACHE).catch(() => null) : null;
  const hit = cache && await cache.match(url).catch(() => null);
  if (hit) return hit.arrayBuffer();
  const res = await fetch(url, { headers: headers || {}, cache: 'force-cache' });
  if (!res.ok) throw new Error(`model download failed (${res.status})`);
  const buf = await res.arrayBuffer();
  if (cache) {
    try {
      await cache.put(url, new Response(buf.slice(0), { headers: { 'Content-Type': 'model/gltf-binary' } }));
      const keys = await cache.keys();
      for (const k of keys.slice(0, Math.max(0, keys.length - MODEL_CACHE_KEEP))) await cache.delete(k);
    } catch (_) { /* storage full or unavailable: just don't cache */ }
  }
  return buf;
}

// Phones share a small GPU with the WebView compositor: a VRoid export can carry 250+ MB of
// textures (2048px atlases + mipmaps), enough to lose the WebGL context and crash Android's renderer.
// A head-and-shoulders shot on a ~1100px card does not need more than 1024px textures.
const IS_MOBILE = /Android|iPhone|iPad|Mobile/i.test(navigator.userAgent || '');
const MAX_TEXTURE_PX = IS_MOBILE ? 1024 : 2048;
const MAX_PIXEL_RATIO = IS_MOBILE ? 2 : 3;

function downscaleTextures(root) {
  const seen = new Set();
  root.traverse((o) => {
    for (const m of [].concat(o.material || [])) {
      // MToon keeps its textures in shader uniforms; standard materials as own properties.
      const candidates = [...Object.values(m), ...Object.values(m.uniforms || {}).map((u) => u && u.value)];
      for (const tex of candidates) {
        if (!tex || !tex.isTexture || seen.has(tex)) continue;
        seen.add(tex);
        const img = tex.image;
        const w = img?.width || 0;
        const h = img?.height || 0;
        if (Math.max(w, h) <= MAX_TEXTURE_PX) continue;
        const f = MAX_TEXTURE_PX / Math.max(w, h);
        const c = document.createElement('canvas');
        c.width = Math.max(1, Math.round(w * f));
        c.height = Math.max(1, Math.round(h * f));
        const ctx = c.getContext('2d');
        ctx.imageSmoothingQuality = 'high';
        ctx.drawImage(img, 0, 0, c.width, c.height);
        img.close?.(); // ImageBitmap: free the full-size copy now
        tex.image = c;
        tex.needsUpdate = true;
      }
    }
  });
}

let parking = null;
function parkCanvas(canvas) {
  if (!parking) {
    parking = document.createElement('div');
    parking.setAttribute('aria-hidden', 'true');
    parking.style.cssText = 'position:fixed;left:-10px;top:-10px;width:1px;height:1px;overflow:hidden;visibility:hidden;pointer-events:none';
    document.body.append(parking);
  }
  parking.append(canvas);
}
// Page reload/close: stop the compositor sampling any live avatar canvas before it is torn down.
window.addEventListener('pagehide', () => {
  for (const c of document.querySelectorAll('canvas.oc-vrm-canvas')) c.style.visibility = 'hidden';
});

function clamp(v, lo, hi) {
  return v < lo ? lo : v > hi ? hi : v;
}

export async function createVrmCharacter({ modelUrl, headers, tuning, onReady, onError, onContextLost } = {}) {
  const { THREE, GLTFLoader, VRMLoaderPlugin, VRMUtils } = await loadBundle();

  const canvas = document.createElement('canvas');
  canvas.className = 'oc-vrm-canvas';
  canvas.setAttribute('aria-hidden', 'true');

  const renderer = new THREE.WebGLRenderer({ canvas, alpha: true, antialias: true, powerPreference: 'low-power' });
  renderer.setClearColor(0x000000, 0);
  // A lost context leaves a dead frame that the compositor keeps reading; hide it at once and let
  // the owner rebuild the character (the model is cached, so that is quick).
  let contextLost = false;
  canvas.addEventListener('webglcontextlost', (e) => {
    e.preventDefault();
    contextLost = true;
    canvas.style.visibility = 'hidden';
    onContextLost?.();
  });
  renderer.outputColorSpace = THREE.SRGBColorSpace;
  // Full device sharpness (the card is small, so this stays cheap): hair edges alias badly below it.
  renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, MAX_PIXEL_RATIO));

  const scene = new THREE.Scene();
  const camera = new THREE.PerspectiveCamera(20, 1, 0.1, 20);
  // Soft portrait lighting: warm key from the front-right, low fill from the left, lavender rim behind.
  const key = new THREE.DirectionalLight(0xfff4ec, 1.35);
  key.position.set(0.8, 1.7, 2.4);
  const fill = new THREE.DirectionalLight(0xe8e2ff, 0.45);
  fill.position.set(-1.4, 1.3, 1.8);
  const rim = new THREE.DirectionalLight(0xc9b8ff, 1.2);
  rim.position.set(-1.0, 2.0, -1.6);
  const hemi = new THREE.HemisphereLight(0xfff0f6, 0x3a2c56, 0.3);
  scene.add(key, fill, rim, hemi);
  const baseLight = [key, fill, rim, hemi].map((l) => [l, l.intensity]);
  // Per-model tweaks from Mac Settings: zoom (closer > 1), height (metres up), brightness (x).
  let tune = { zoom: 1, height: 0, brightness: 1 };

  let wThink = 0; // smoothed pose weights (see update)
  let wWork = 0;
  const lookTarget = new THREE.Object3D();
  scene.add(lookTarget);

  let vrm = null;
  let disposed = false;
  let size = { W: 1, H: 1 };
  let frame = { T: null, face: false };
  // World-space anchors measured from the loaded model.
  const anchor = { head: new THREE.Vector3(0, 1.4, 0), chest: new THREE.Vector3(0, 1.2, 0), headTop: 1.55 };

  const loader = new GLTFLoader();
  loader.register((parser) => new VRMLoaderPlugin(parser));
  const onLoaded = (gltf) => {
      if (disposed) return;
      vrm = gltf.userData.vrm;
      downscaleTextures(gltf.scene);
      VRMUtils.removeUnnecessaryVertices(gltf.scene);
      if (VRMUtils.combineSkeletons) VRMUtils.combineSkeletons(gltf.scene);
      VRMUtils.rotateVRM0(vrm); // VRM 0.x faces -Z; normalise so every model faces the camera.
      const maxAniso = renderer.capabilities.getMaxAnisotropy();
      vrm.scene.traverse((o) => {
        o.frustumCulled = false;
        for (const m of [].concat(o.material || [])) {
          for (const k of ['map', 'shadeMultiplyTexture', 'normalMap', 'emissiveMap', 'matcapTexture']) {
            const tex = m[k];
            if (tex && tex.isTexture) {
              tex.anisotropy = maxAniso;
              tex.needsUpdate = true;
            }
          }
        }
      });
      scene.add(vrm.scene);
      if (vrm.lookAt) vrm.lookAt.target = lookTarget;
      vrm.update(0);
      const head = vrm.humanoid.getNormalizedBoneNode('head');
      const chest = vrm.humanoid.getNormalizedBoneNode('upperChest') || vrm.humanoid.getNormalizedBoneNode('chest');
      head.getWorldPosition(anchor.head);
      chest?.getWorldPosition(anchor.chest);
      const box = new THREE.Box3().setFromObject(vrm.scene);
      anchor.headTop = box.max.y;
      applyCamera();
      onReady?.();
  };
  fetchModel(modelUrl, headers)
    .then((buf) => {
      if (disposed) return;
      loader.parse(buf, '', onLoaded, (err) => onError?.(err));
    })
    .catch((err) => onError?.(err));

  // Frame head-and-shoulders (or just the face) into the free card region T, like the 2D layer.
  function applyCamera() {
    const { W, H } = size;
    const T = frame.T && frame.T.w > 40 && frame.T.h > 40 ? frame.T : { x: 0, y: 0, w: W, h: H };
    // Head-and-shoulders bust (or just the face on short cards), like a portrait.
    const top = anchor.headTop + 0.025;
    const bottom = frame.face ? anchor.head.y - 0.1 : anchor.chest.y + 0.02;
    const extent = Math.max(0.15, top - bottom) / clamp(tune.zoom, 0.6, 1.8);
    const centerY = (top + bottom) / 2 + clamp(tune.height, -0.3, 0.3);
    // Height of the whole canvas at the subject's depth, so `extent` fills T.h.
    const viewH = (extent * H) / Math.max(1, Math.min(T.h, (T.w * 1.6 * H) / W));
    const dist = viewH / (2 * Math.tan(THREE.MathUtils.degToRad(camera.fov / 2)));
    camera.aspect = W / H;
    camera.position.set(anchor.head.x, centerY, anchor.head.z + dist);
    camera.lookAt(anchor.head.x, centerY, anchor.head.z);
    // Shift the projection so the subject's centre lands on T's centre instead of the canvas centre.
    camera.setViewOffset(W, H, W / 2 - (T.x + T.w / 2), H / 2 - (T.y + T.h / 2), W, H);
    camera.updateProjectionMatrix();
  }

  function setTuning(t = {}) {
    const next = { zoom: Number(t.zoom) || 1, height: Number(t.height) || 0, brightness: Number(t.brightness) || 1 };
    if (next.zoom === tune.zoom && next.height === tune.height && next.brightness === tune.brightness) return;
    tune = next;
    for (const [l, base] of baseLight) l.intensity = base * clamp(tune.brightness, 0.4, 1.8);
    applyCamera();
  }
  if (tuning) setTuning(tuning);

  function layout(W, H, T, opts = {}) {
    if (!(W > 0 && H > 0)) return;
    size = { W, H };
    frame = { T, face: !!opts.face };
    renderer.setSize(W, H, false);
    applyCamera();
  }

  const setExpr = (name, v) => vrm?.expressionManager?.setValue(name, clamp(v, 0, 1));
  const bone = (name) => vrm?.humanoid?.getNormalizedBoneNode(name);

  // Point an arm's upper bone along `upperDir` and its forearm along `lowerDir` (world space).
  // Normalised VRM bones rest at identity, so a rest T-pose arm points along -X (right) / +X (left).
  const _pw = new THREE.Quaternion();
  const _r1 = new THREE.Quaternion();
  const _r2 = new THREE.Quaternion();
  const _q = new THREE.Quaternion();
  const _rest = new THREE.Vector3();
  function aimArm(side, upperDir, lowerDir) {
    const upper = bone(side === 'right' ? 'rightUpperArm' : 'leftUpperArm');
    const lower = bone(side === 'right' ? 'rightLowerArm' : 'leftLowerArm');
    if (!upper || !upper.parent) return;
    upper.parent.updateWorldMatrix(true, false);
    upper.parent.getWorldQuaternion(_pw);
    _rest.set(side === 'right' ? -1 : 1, 0, 0).applyQuaternion(_pw);
    _r1.setFromUnitVectors(_rest, upperDir);
    // local = parentWorld^-1 * R * parentWorld (rest local rotation is identity)
    _q.copy(_pw).invert().multiply(_r1).multiply(_pw);
    upper.quaternion.copy(_q);
    if (!lower) return;
    const upperWorld = _r1.clone().multiply(_pw);
    _rest.set(side === 'right' ? -1 : 1, 0, 0).applyQuaternion(upperWorld);
    _r2.setFromUnitVectors(_rest, lowerDir);
    _q.copy(upperWorld).invert().multiply(_r2).multiply(upperWorld);
    lower.quaternion.copy(_q);
  }

  // Curl a hand's fingers (0 open .. ~1.2 fist). Normalised fingers rest along the arm (±X) with the
  // palm down, so curling toward the palm is a rotation about Z (positive for the right hand).
  const FINGERS = ['Index', 'Middle', 'Ring', 'Little'];
  const JOINTS = ['Proximal', 'Intermediate', 'Distal'];
  function curlFingers(side, amount) {
    const sign = side === 'right' ? 1 : -1;
    for (const f of FINGERS) {
      JOINTS.forEach((j, i) => bone(`${side}${f}${j}`)?.rotation.set(0, 0, sign * amount * (i === 0 ? 0.8 : 1)));
    }
    bone(`${side}ThumbProximal`)?.rotation.set(0, sign * -amount * 0.4, 0);
  }

  // p: { open, joy, mouth, round, tiltDeg, nod, sleeping (0..1), level, tSec, thinking, surprised }
  function update(dtSec, p) {
    if (!vrm || contextLost) return;
    const t = p.tSec;
    const sleep = clamp(p.sleeping, 0, 1);

    // Expressions.
    setExpr('blink', 1 - clamp(p.open, 0, 1));
    setExpr('happy', p.joy * 0.55 * (1 - sleep));
    setExpr('relaxed', Math.max(sleep * 0.8, wThink * 0.3));
    setExpr('surprised', (p.surprised || 0) * 0.5);
    const talk = clamp(p.mouth, 0, 1);
    setExpr('aa', talk * (1 - p.round) * 0.9);
    setExpr('oh', talk * p.round * 0.85);
    setExpr('ih', talk * 0.12);

    // Body language. Three target poses blend with smoothed weights so changes never snap:
    //   idle     - arms relaxed at the sides (the VRM rest pose is a T-pose)
    //   thinking - right hand to the chin, left forearm across the waist, head tilted into the hand
    //   working  - both hands forward at chest height, typing; head lowered toward the hands
    // Euler angles are for three-vrm's normalised bones (model faces +Z, character's right is -X).
    const breath = Math.sin(t * (sleep > 0.5 ? 1.05 : 1.9));
    const ease = clamp(dtSec * 3.2, 0.02, 0.25);
    wThink += ((p.thinking && !p.working ? 1 : 0) * (1 - sleep) - wThink) * ease;
    wWork += ((p.working ? 1 : 0) * (1 - sleep) - wWork) * ease;
    const wIdle = Math.max(0, 1 - wThink - wWork);
    const blend = (idle, think, work) => idle.map((v, i) => v * wIdle + think[i] * wThink + work[i] * wWork);
    const blendVec = (idle, think, work) => new THREE.Vector3(...blend(idle, think, work)).normalize();

    const tap = Math.sin(t * 13);           // typing rhythm, hands alternate
    const hmm = Math.pow(Math.max(0, Math.sin(t * 1.7)), 10); // occasional "hmm" nod
    const glanceUp = Math.pow(Math.max(0, Math.sin(t * 0.75)), 14); // look up from the work now and then

    const setRot = (name, [x, y, z]) => bone(name)?.rotation.set(x, y, z);

    const sway = Math.sin(t * 0.5);
    setRot('spine', blend(
      [0.02 + sleep * 0.06 + breath * 0.008, Math.sin(t * 0.37) * 0.025, Math.sin(t * 0.41) * 0.01],
      [0.03 + breath * 0.008, sway * 0.05, 0.02 + sway * 0.012],
      [0.07 + breath * 0.006, Math.sin(t * 0.9) * 0.02, 0]));
    setRot('upperChest', [breath * 0.018, 0, 0]);
    if (!bone('upperChest')) setRot('chest', [breath * 0.018, 0, 0]);

    // Arms are aimed by direction (shoulder->elbow, elbow->wrist) in world space, so the poses read
    // the same on any VRM: +Z toward the camera, +Y up, the character's right is -X. Values are
    // for her right arm; the left mirrors X.
    const drift = Math.sin(t * 0.8) * 0.02;
    const R = {
      upper: blendVec([-0.36, -0.93, 0.04 + drift], [-0.16, -0.86, 0.48], [-0.34, -0.84, 0.42]),
      lower: blendVec([-0.22, -0.96, 0.16], [0.4, 0.9, 0.1], [0.5, 0.16 + Math.max(0, tap) * 0.16, 0.85]),
    };
    const L = {
      upper: blendVec([0.36, -0.93, 0.04 - drift], [0.3, -0.9, 0.3], [0.34, -0.84, 0.42]),
      lower: blendVec([0.22, -0.96, 0.16], [-0.86, 0.06, 0.5], [-0.5, 0.16 + Math.max(0, -tap) * 0.16, 0.85]),
    };
    aimArm('right', R.upper, R.lower);
    aimArm('left', L.upper, L.lower);
    setRot('rightHand', blend([0, 0, 0], [0.35, 0.25, 0.25], [0, 0, 0.12]));
    setRot('leftHand', blend([0, 0, 0], [0, 0, 0], [0, 0, -0.12]));
    // Fingers: a loose fist under the chin while thinking, lightly curled while typing.
    curlFingers('right', 0.15 * wIdle + 1.05 * wThink + (0.35 + Math.max(0, tap) * 0.25) * wWork);
    curlFingers('left', 0.15 * wIdle + 0.45 * wThink + (0.35 + Math.max(0, -tap) * 0.25) * wWork);

    // Head and neck: the 2D layer's tilt/nod (nod in painting px, ~14 px = sleepy droop) on top.
    const tilt = THREE.MathUtils.degToRad(p.tiltDeg) * 2.2;
    const nod = clamp(p.nod / 40, -0.35, 0.6);
    const yaw = Math.sin(t * 0.31) * 0.06 * (1 - sleep);
    const [hx, hy, hz] = blend(
      [nod * 0.6 + sleep * 0.18, yaw * 0.6, tilt * 0.6],
      [-0.05 + hmm * 0.09, 0.08 + sway * 0.04, 0.14],
      [0.2 - glanceUp * 0.22, Math.sin(t * 0.6) * 0.06, 0]);
    setRot('neck', [hx * 0.4, hy * 0.4, hz * 0.4]);
    setRot('head', [hx * 0.6, hy * 0.6, hz * 0.6]);

    // Gaze: soft drift; up and away while thinking; scanning the hands while working.
    const gx = Math.sin(t * 0.45) * 0.12 * wIdle + 0.38 * wThink + Math.sin(t * 2.1) * 0.12 * wWork;
    const gy = Math.cos(t * 0.6) * 0.06 * wIdle + 0.3 * wThink + (-0.38 + glanceUp * 0.45) * wWork;
    lookTarget.position.set(anchor.head.x + gx, anchor.head.y + gy, anchor.head.z + 2.5);

    vrm.update(Math.min(dtSec, 0.05));
    renderer.render(scene, camera);
  }

  // Teardown order matters on Android WebView: detaching or freeing a WebGL canvas the compositor is
  // still sampling crashes its RenderThread. So: hide it, park it off-screen (the widget's box may be
  // removed right after this call), let two frames pass, free the GPU resources, then drop it.
  function destroy() {
    if (disposed) return;
    disposed = true;
    canvas.style.visibility = 'hidden';
    parkCanvas(canvas);
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (vrm) {
        scene.remove(vrm.scene);
        VRMUtils.deepDispose(vrm.scene);
        vrm = null;
      }
      renderer.dispose();
      setTimeout(() => {
        canvas.width = 1;
        canvas.height = 1;
        canvas.remove();
      }, 400);
    }));
  }

  // DevTools aid (canvas.__ocDebug()): pose weights and where the hands are, in world metres.
  canvas.__ocDebug = () => {
    const at = (n) => { const o = bone(n); if (!o) return null; const v = new THREE.Vector3(); o.updateWorldMatrix(true, false); o.getWorldPosition(v); return [v.x, v.y, v.z].map((x) => +x.toFixed(2)); };
    return { wThink: +wThink.toFixed(2), wWork: +wWork.toFixed(2), rightHand: at('rightHand'), leftHand: at('leftHand'), head: at('head') };
  };
  return { el: canvas, layout, update, setTuning, destroy, isReady: () => !!vrm };
}
