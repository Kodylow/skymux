// Renders every icon and store picture that is a PNG from the one wing. See docs/design-system.md.
// Usage: node render.cjs   (needs Playwright with Chromium)
const { chromium } = require('playwright');
const fs = require('fs');
const path = require('path');

const NAVY = '#102742', CREAM = '#FAF6EB', MUTED = '#C9D8E6', ORANGE = '#EF5429';
const ROOT = '../../../../';
// The visible 72 of an Android launcher icon's 108 units, so that every icon has the same proportions.
const wing = (size, color, scale = 1.5) => {
  const start = 36 - 16 * scale;
  return `<svg width="${size}" height="${size}" viewBox="0 0 72 72" style="display:block"><path fill="${color}" transform="translate(${start} ${start}) scale(${scale})" d="M1 5L31 3L17 30L15 17L5 19L11 14Z"/></svg>`;
};
const full = (background, inside) => `<body style="margin:0;background:${background}">${inside}`;
/** A tile with its own rounded corners, on nothing. */
const tile = (size, margin, scale) => `<body style="margin:0"><div style="position:absolute;inset:${margin}px;border-radius:22.5%;overflow:hidden;background:${NAVY}">${wing(size - 2 * margin, ORANGE, scale)}</div>`;

const pages = [
  // The App Store rejects icons with transparency, and rounds the corners itself.
  { file: ROOT + 'mobile/ios/Resources/Assets.xcassets/AppIcon.appiconset/icon-1024.png', width: 1024, html: full(NAVY, wing(1024, ORANGE)) },
  // The share sheet uses only the shape, and colors it itself.
  { file: ROOT + 'mobile/ios/ExpressAction/Assets.xcassets/AppIcon.appiconset/icon-1024.png', width: 1024, transparent: true, html: full('none', wing(1024, '#000')) },
  // Mac icons bring their own rounded shape and margin.
  { file: ROOT + 'macos/AppIcon.png', width: 1024, transparent: true, html: tile(1024, 100, 1.5) },
  // Small icons need a larger wing to stay readable.
  ...[[16, 2], [32, 1.75], [48, 1.75], [128, 1.5]].map(([size, scale]) => (
    { file: `${ROOT}extension/icons/${size}.png`, width: size, transparent: true, html: tile(size, 0, scale) })),
  { file: 'icon-512.png', width: 512, html: full(NAVY, wing(512, ORANGE)) },
  { file: 'feature-1024x500.png', width: 1024, height: 500, html:
    full(NAVY, `<div style="position:absolute;left:80px;top:0;height:500px;display:flex;flex-direction:column;justify-content:center;color:${CREAM};font-family:Archivo,sans-serif">
        <div style="font-size:88px;font-weight:800;letter-spacing:-.035em;line-height:96px">SkyMux</div>
        <div style="font-size:36px;line-height:48px;color:${MUTED};margin-top:16px">Steadier Wi\u2011Fi on planes</div>
      </div>
      <div style="position:absolute;right:32px;top:40px">${wing(420, ORANGE, 1.75)}</div>`) },
];

const font = fs.readFileSync(path.join(__dirname, ROOT, 'crates/skymux-service/src/archivo.woff2'), 'base64');

(async () => {
  const browser = await chromium.launch();
  for (const { file, width, height, html, transparent } of pages) {
    const page = await browser.newPage({ viewport: { width, height: height || width } });
    await page.setContent(`<style>@font-face{font-family:Archivo;font-weight:100 900;src:url(data:font/woff2;base64,${font})}</style>${html}`);
    await page.evaluate(() => document.fonts.ready);
    await page.screenshot({ path: path.join(__dirname, file), omitBackground: Boolean(transparent) });
  }
  await browser.close();
})();
