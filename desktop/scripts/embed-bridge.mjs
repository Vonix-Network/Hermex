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
const tag = `<script data-hermex-bridge="inline">\n/* ${marker} */\n${bridge}\n</script>`;
const inlinePattern = /<script data-hermex-bridge="inline">[\s\S]*?<\/script>/;
if (inlinePattern.test(html)) {
  // Refresh the inline copy whenever the bridge source changed.
  html = html.replace(inlinePattern, () => tag);
  fs.writeFileSync(index, html);
} else {
  if (!html.includes('<head>')) {
    console.error('renderer index has no <head>');
    process.exit(1);
  }
  // Inline the bridge so it is present even if an external asset request is blocked.
  html = html.replace('<head>', `<head>\n    ${tag}`);
  fs.writeFileSync(index, html);
}
console.log('embedded desktop-bridge.js (external + inline) into', index);
