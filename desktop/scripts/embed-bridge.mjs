// Inject the Hermex desktop compatibility bridge into the upstream renderer dist.
import fs from 'node:fs';
import path from 'node:path';

const [distDir, bridgeFile] = process.argv.slice(2);
if (!distDir || !bridgeFile) {
  console.error('usage: node embed-bridge.mjs <renderer-dist> <desktop-bridge.js>');
  process.exit(2);
}
const index = path.join(distDir, 'index.html');
if (!fs.existsSync(index)) {
  console.error(`renderer index missing: ${index}`);
  process.exit(1);
}
fs.copyFileSync(bridgeFile, path.join(distDir, 'desktop-bridge.js'));
let html = fs.readFileSync(index, 'utf8');
const tag = '<script src="./desktop-bridge.js"></script>';
if (!html.includes(tag)) {
  if (!html.includes('<head>')) {
    console.error('renderer index has no <head>');
    process.exit(1);
  }
  html = html.replace('<head>', `<head>\n    ${tag}`);
  fs.writeFileSync(index, html);
}
console.log('embedded desktop-bridge.js into', index);
