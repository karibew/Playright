import { defineConfig } from "@playwright/test";
export default defineConfig({ testDir: ".", workers: 1, timeout: 15000, expect: { timeout: 2000 }, reporter: [["list"], ["json", { outputFile: process.env.JSON_OUT ?? "result.json" }]], use: { baseURL: "http://127.0.0.1:39978", channel: "chrome", actionTimeout: 2000 } });
