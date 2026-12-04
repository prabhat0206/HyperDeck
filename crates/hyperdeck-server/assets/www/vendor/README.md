# Vendored frontend libraries

`vrm-bundle.js` — three.js 0.187.0 (MIT) + GLTFLoader + @pixiv/three-vrm 3.6.1 (MIT), bundled and
minified with esbuild for the OpenClaw Voice 3D avatar (`widgets/voice-avatar-3d.js`). It is only
loaded when a 3D character is selected. Licence texts are kept at the end of the file.

Rebuild:

```sh
mkdir /tmp/vrm && cd /tmp/vrm && npm init -y && npm i three@0.187.0 @pixiv/three-vrm@3.6.1
cat > entry.js <<'JS'
export * as THREE from 'three';
export { GLTFLoader } from 'three/examples/jsm/loaders/GLTFLoader.js';
export { VRMLoaderPlugin, VRMUtils, VRMExpressionPresetName, VRMHumanBoneName } from '@pixiv/three-vrm';
JS
npx esbuild entry.js --bundle --format=esm --minify --legal-comments=eof --target=es2020 --outfile=vrm-bundle.js
```
