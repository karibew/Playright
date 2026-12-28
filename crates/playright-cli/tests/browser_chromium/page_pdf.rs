//! `page.pdf(options)` (issue #50): renders the current page to PDF bytes via CDP
//! `Page.printToPDF` on Chromium, and rejects with `UnsupportedByEngine` on WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_all_passed, respond, start_http_server, RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/doc" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>PDF Doc</title>\
                 <style>\
                 body { margin: 0; font-family: sans-serif; background: #224488; color: #fff; }\
                 .page { height: 1200px; padding: 24px; }\
                 </style></head>\
                 <body><div class='page'><h1>Hello PDF</h1><p>Page one content</p></div>\
                 <div class='page'><h2>Page two</h2></div></body></html>",
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-pdf", name, Some(base))
}

const PDF_SPEC: &str = r#"import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

function extractMediaBox(buf: Uint8Array): [number, number] {
  const latin = Buffer.from(buf).toString('latin1');
  const m = latin.match(/\/MediaBox\s*\[\s*0\s+0\s+([0-9.]+)\s+([0-9.]+)\s*\]/);
  if (!m) throw new Error('MediaBox not found in PDF');
  return [Number(m[1]), Number(m[2])];
}

test('page.pdf returns PDF bytes on Chromium and rejects on WebKit', async ({ page, browserName }) => {
  await page.goto('/doc');
  if (browserName !== 'chromium') {
    let message = '';
    try {
      await page.pdf();
    } catch (e) {
      message = String((e as Error).message);
    }
    expect(message).toContain('only supported on Chromium');
    return;
  }

  const pdf = await page.pdf();
  expect(Buffer.isBuffer(pdf)).toBe(true);
  expect(pdf.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  expect(pdf.toString('latin1')).toContain('%%EOF');
  const [w, h] = extractMediaBox(pdf);
  // Default Letter: 8.5in x 11in = 612pt x 792pt
  expect(Math.round(w)).toBe(612);
  expect(Math.round(h)).toBe(792);
});

test('page.pdf writes to path and respects format, landscape, margin, printBackground and scale', async ({
  page,
  browserName,
}, testInfo) => {
  if (browserName !== 'chromium') return;
  await page.goto('/doc');

  const outPath = path.join(testInfo.outputDir, 'nested', 'output.pdf');
  const a4Landscape = await page.pdf({
    path: outPath,
    format: 'A4',
    landscape: true,
    printBackground: true,
    scale: 0.75,
    margin: { top: '1in', right: '2cm', bottom: '20mm', left: 48 },
    pageRanges: '1',
    displayHeaderFooter: true,
    headerTemplate: '<span style="font-size:10px">Header</span>',
    footerTemplate: '<span style="font-size:10px">Footer</span>',
  });

  expect(a4Landscape.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  const disk = fs.readFileSync(outPath);
  expect(disk.equals(a4Landscape)).toBe(true);

  const [lw, lh] = extractMediaBox(a4Landscape);
  // A4 landscape: 11.7in x 8.27in (~842pt x 595pt)
  expect(lw).toBeGreaterThan(lh);
  expect(Math.abs(lw - 842.4)).toBeLessThan(2);
  expect(Math.abs(lh - 595.44)).toBeLessThan(2);

  // printBackground: false vs true on a styled page produces distinct PDFs
  const noBg = await page.pdf({ format: 'A4', landscape: true, printBackground: false, pageRanges: '1' });
  expect(noBg.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  expect(noBg.equals(a4Landscape)).toBe(false);
});

test('page.pdf validates invalid format and scale', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/doc');

  let formatErr = '';
  try {
    await page.pdf({ format: 'B5' });
  } catch (e) {
    formatErr = String((e as Error).message);
  }
  expect(formatErr).toContain('Unknown paper format');

  let scaleErr = '';
  try {
    await page.pdf({ scale: 3 });
  } catch (e) {
    scaleErr = String((e as Error).message);
  }
  expect(scaleErr).toContain('scale');
});
"#;

#[test]
fn page_pdf_end_to_end() {
    let base = start_server();
    let env = new_env("e2e", &base);
    env.write("tests/pdf.spec.ts", PDF_SPEC);

    let report = env.test_json(&["tests/pdf.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "page.pdf returns PDF bytes on Chromium and rejects on WebKit",
            "page.pdf writes to path and respects format, landscape, margin, printBackground and scale",
            "page.pdf validates invalid format and scale",
        ],
    );
}
