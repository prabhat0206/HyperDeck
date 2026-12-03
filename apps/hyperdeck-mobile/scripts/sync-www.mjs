import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const mobileRoot = path.resolve(__dirname, '..');
const repoRoot = path.resolve(mobileRoot, '../..');
const srcWww = path.join(repoRoot, 'crates/hyperdeck-server/assets/www');
const srcAssets = path.join(repoRoot, 'crates/hyperdeck-server/assets');
const distDir = path.join(mobileRoot, 'dist');

function copyDirRecursive(src, dst) {
  fs.mkdirSync(dst, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const s = path.join(src, entry.name);
    const d = path.join(dst, entry.name);
    if (entry.isDirectory()) {
      copyDirRecursive(s, d);
    } else if (entry.isFile()) {
      fs.copyFileSync(s, d);
    }
  }
}

if (!fs.existsSync(srcWww)) {
  console.error(`Missing source panel assets at: ${srcWww}`);
  process.exit(1);
}

fs.rmSync(distDir, { recursive: true, force: true });
copyDirRecursive(srcWww, distDir);

const brandMap = [
  ['hyperdeck-logo.svg', 'logo.svg'],
  ['hyperdeck-icon.png', 'icon.png'],
  ['hyperdeck.ico', 'favicon.ico'],
];

for (const [fromName, toName] of brandMap) {
  const fromPath = path.join(srcAssets, fromName);
  if (fs.existsSync(fromPath)) {
    fs.copyFileSync(fromPath, path.join(distDir, toName));
  }
}

console.log(`Synced HyperDeck panel assets -> ${distDir}`);
