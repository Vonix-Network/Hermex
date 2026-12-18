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
const bridge = fs.readFileSync(bridgeFile, 'utf8');
fs.copyFileSync(bridgeFile, path.join(distDir, 'desktop-bridge.js'));
let html = fs.readFileSync(index, 'utf8');
const marker = 'HERMEX_BRIDGE_INLINE';
if (!html.includes(marker)) {
  if (!html.includes('<head>')) {
    console.error('renderer index has no <head>');
    process.exit(1);
  }
  // Inline as well as external so the bridge runs even if the asset request is blocked.
  const tag = `<script data-hermex-bridge="inline">\n/* ${marker} */\n${bridge}\n</script>`;
  html = html.replace('<head>', `<head>\n    <script src="./desktop-bridge.js"></script>\n    ${tag}`);
  fs.writeFileSync(index, html);
}
console.log('embedded desktop-bridge.js (external + inline) into', index);
