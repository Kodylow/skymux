// Renders the Google Play graphics and the iPhone and Mac icons from the launcher icon's paths.
// Usage: node render.cjs   (needs Playwright with Chromium)
const { chromium } = require('playwright');
const path = require('path');

const mark = `
  <defs><linearGradient id="wing" gradientUnits="userSpaceOnUse" x1="32" y1="24" x2="76" y2="75">
    <stop stop-color="#38BDF8"/><stop offset=".5" stop-color="#14B8A6"/><stop offset="1" stop-color="#10B981"/>
  </linearGradient></defs>
  <g fill="none" stroke-linecap="round">
    <path d="M29,63C35,47 44,37 54,32C64,37 73,47 79,63" stroke="#38BDF8" stroke-width="2.8" opacity=".45"/>
    <path d="M35,68C40,54 47,45 54,41C61,45 68,54 73,68" stroke="#2DD4BF" stroke-width="2.6" opacity=".65"/>
  </g>
  <path d="M54,24L76,72L58,63L54,75L50,63L32,72Z" fill="url(#wing)"/>
  <path d="M54,31L61,60L54,56L47,60Z" fill="#F8FAFC" opacity=".92"/>`;
const sky = 'radial-gradient(circle at 50% 39%, #132544, #0B1426 50%, #060B14)';

const pages = [
  // The App Store rejects icons with transparency, and rounds the corners itself.
  { file: '../../../ios/Resources/Assets.xcassets/AppIcon.appiconset/icon-1024.png', width: 1024, height: 1024, html:
    `<body style="margin:0;background:${sky}"><svg width="1024" height="1024" viewBox="18 18 72 72">${mark}</svg>` },
  // Mac icons bring their own rounded shape and margin.
  { file: '../../../../macos/AppIcon.png', width: 1024, height: 1024, transparent: true, html:
    `<body style="margin:0"><div style="position:absolute;inset:100px;border-radius:185px;overflow:hidden;background:${sky}"><svg width="824" height="824" viewBox="18 18 72 72">${mark}</svg></div>` },
  { file: 'icon-512.png', width: 512, height: 512, html:
    `<body style="margin:0;background:${sky}"><svg width="512" height="512" viewBox="18 18 72 72">${mark}</svg>` },
  { file: 'feature-1024x500.png', width: 1024, height: 500, html:
    `<body style="margin:0;background:radial-gradient(circle at 78% 45%, #132544, #0B1426 45%, #060B14);color:#F8FAFC;font-family:system-ui,Roboto,sans-serif">
      <div style="position:absolute;left:80px;top:0;height:500px;width:520px;display:flex;flex-direction:column;justify-content:center">
        <div style="font-size:84px;font-weight:700;letter-spacing:-2px;line-height:1">SkyMux</div>
        <div style="font-size:36px;line-height:1.3;color:#A3B1C6;margin-top:24px">Steadier Wi\u2011Fi on planes</div>
      </div>
      <svg style="position:absolute;right:70px;top:55px" width="390" height="390" viewBox="18 14 72 72">${mark}</svg>` },
];

(async () => {
  const browser = await chromium.launch();
  for (const { file, width, height, html, transparent } of pages) {
    const page = await browser.newPage({ viewport: { width, height } });
    await page.setContent(html);
    await page.screenshot({ path: path.join(__dirname, file), omitBackground: Boolean(transparent) });
  }
  await browser.close();
})();
