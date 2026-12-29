import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: './specs',
  timeout: 20_000,
  expect: {
    timeout: 5_000,
  },
  workers: 2,
  fullyParallel: true,
  snapshotDir: process.env.PAGE_CONFORMANCE_SNAPSHOT_DIR || './test-results/snapshots',
  snapshotPathTemplate: '{snapshotDir}/{testFileName}/{arg}{ext}',
  use: {
    baseURL: process.env.PAGE_CONFORMANCE_BASE_URL || 'http://127.0.0.1:0',
    deviceScaleFactor: 1,
    actionTimeout: 5_000,
    navigationTimeout: 10_000,
  },
});
