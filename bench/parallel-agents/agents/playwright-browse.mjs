// A browsing agent on Playwright, as an agent driving its own browser would (one Node process
// and one browser per agent, like Playwright MCP): open the site, then visit a page, read it,
// and "think" between steps.
//
// Env: BASE_URL (default http://127.0.0.1:$PORT), BROWSE_PATHS (comma list, default "/"),
// STEPS (default 10), THINK_MS (default 20000).
// '@playwright/test' is resolved from the current directory (the workload), not from this file.
import { createRequire } from 'node:module';
import path from 'node:path';

const require = createRequire(path.join(process.cwd(), 'package.json'));
const { chromium } = require('@playwright/test');

const base = process.env.BASE_URL ?? `http://127.0.0.1:${process.env.PORT}`;
const paths = (process.env.BROWSE_PATHS ?? '/').split(',');
const steps = Number(process.env.STEPS ?? 10);
const thinkMs = Number(process.env.THINK_MS ?? 20000);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const browser = await chromium.launch();
const page = await browser.newPage();
for (let i = 0; i < steps; i += 1) {
  await page.goto(new URL(paths[i % paths.length], base).href);
  await page.locator('body').ariaSnapshot();
  await page.screenshot();
  await sleep(thinkMs);
}
await browser.close();
