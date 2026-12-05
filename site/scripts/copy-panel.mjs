// Copies the real phone panel (the same files the agent serves) into the site, so the demo is never out of date.
// Output is git-ignored: public/demo/panel/, public/demo/templates.json, public/brand/.
import { cpSync, mkdirSync, rmSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const site = join(dirname(fileURLToPath(import.meta.url)), '..');
const assets = join(site, '..', 'crates', 'hyperdeck-server', 'assets');
const panel = join(site, 'public', 'demo', 'panel');

rmSync(panel, { recursive: true, force: true });
mkdirSync(panel, { recursive: true });
cpSync(join(assets, 'www'), panel, { recursive: true });
cpSync(join(assets, 'templates.json'), join(site, 'public', 'demo', 'templates.json'));
mkdirSync(join(site, 'public', 'brand'), { recursive: true });
cpSync(join(assets, 'hyperdeck-logo.svg'), join(site, 'public', 'brand', 'logo.svg'));
cpSync(join(assets, 'hyperdeck-icon.png'), join(site, 'public', 'brand', 'icon.png'));
console.log('panel copied to public/demo/panel');
