const assert = require("node:assert/strict");
const { chromium } = require("playwright");
const { serveBuild } = require("./serve-build.cjs");

const faces = [
  { family: "IBM Plex Sans", kind: "sans", weight: 400 },
  { family: "IBM Plex Sans", kind: "sans", weight: 500 },
  { family: "IBM Plex Sans", kind: "sans", weight: 600 },
  { family: "IBM Plex Mono", kind: "mono", weight: 400 },
  { family: "IBM Plex Mono", kind: "mono", weight: 500 },
];

async function main() {
  const { server, url } = await serveBuild();
  let browser;
  try {
    browser = await chromium.launch({ args: ["--no-sandbox"] });
    const page = await browser.newPage();
    const assets = [];
    page.on("response", (response) => {
      const asset = new URL(response.url());
      if (response.ok() && asset.origin === url && asset.pathname.endsWith(".woff2")) {
        assets.push(asset.pathname);
      }
    });
    await page.route(`${url}/`, async (route) => {
      const response = await route.fetch();
      await route.fulfill({ response, headers: { ...response.headers(), "content-security-policy": "font-src 'self'" } });
    });
    await page.goto(url);
    const samples = await page.evaluate(async (faces) => {
      const results = [];
      for (const { family, kind, weight } of faces) {
        const sample = document.createElement("span");
        sample.id = `font-${kind}-${weight}`;
        sample.className = `font-${kind}`;
        sample.style.display = "inline-block";
        sample.style.fontWeight = weight;
        sample.textContent = "Xolotl admin 0123456789 café";
        document.body.append(sample);
        const loaded = await document.fonts.load(`${weight} 16px "${family}"`, sample.textContent);
        results.push({
          hasWeight: loaded.some((face) => face.weight === String(weight) && face.status === "loaded"),
          width: sample.getBoundingClientRect().width,
        });
      }
      return results;
    }, faces);

    const session = await page.context().newCDPSession(page);
    await session.send("DOM.enable");
    await session.send("CSS.enable");
    const { root } = await session.send("DOM.getDocument");
    for (const [index, { family, kind, weight }] of faces.entries()) {
      const { hasWeight, width } = samples[index];
      assert.ok(hasWeight, `${family} ${weight} should load the requested weight`);
      const selector = `#font-${kind}-${weight}`;
      const { nodeId } = await session.send("DOM.querySelector", { nodeId: root.nodeId, selector });
      const { fonts } = await session.send("CSS.getPlatformFontsForNode", { nodeId });
      assert.ok(
        fonts.length === 1 && fonts[0].isCustomFont && fonts[0].familyName.startsWith(family),
        `${family} ${weight} should render without fallback: ${JSON.stringify(fonts)}`,
      );
      assert.ok(
        assets.some((asset) => asset.startsWith(`/assets/ibm-plex-${kind}-latin-${weight}-normal-`)),
        `${family} ${weight} should load its bundled WOFF2 asset`,
      );
      console.log(`${family} ${weight}: ${fonts[0].postScriptName} (${width}px)`);
    }
  } finally {
    await browser?.close();
    server.close();
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
