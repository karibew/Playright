import fs from 'node:fs';
import path from 'node:path';
import { test as base } from '@playwright/test';
import { AcmeApi } from './acme-api';
import { DashboardPage } from '../pages/dashboard-page';
import { ProjectPage } from '../pages/project-page';

export type Seed = {
  users: { email: string; name: string }[];
  sprint: { name: string; endsOn: string };
  projects: { id: number; name: string; owner: string; status: string; due: string; tasks: { done: boolean }[] }[];
};

type WorkerFixtures = {
  /** Data partition shared by every test of one worker (tests in a worker run one at a time). */
  namespace: string;
  /** The seed the server restores on reset, read once per worker. */
  seed: Seed;
};

type TestFixtures = {
  api: AcmeApi;
  dashboardPage: DashboardPage;
  projectPage: ProjectPage;
  resetData: void;
};

export const test = base.extend<TestFixtures, WorkerFixtures>({
  namespace: [
    async ({}, use, workerInfo) => {
      await use(`${workerInfo.project.name}-w${workerInfo.workerIndex}`);
    },
    { scope: 'worker' },
  ],

  seed: [
    async ({}, use) => {
      const file = path.join(__dirname, '..', '..', 'server', 'seed.json');
      await use(JSON.parse(fs.readFileSync(file, 'utf8')));
    },
    { scope: 'worker' },
  ],

  // Every page, frame and API call of the test talks to this worker's namespace.
  extraHTTPHeaders: async ({ extraHTTPHeaders, namespace }, use) => {
    await use({ ...extraHTTPHeaders, 'x-acme-namespace': namespace });
  },

  api: async ({ request }, use) => {
    await use(new AcmeApi(request));
  },

  resetData: [
    async ({ api }, use) => {
      await api.reset();
      await use();
    },
    { auto: true },
  ],

  dashboardPage: async ({ page }, use) => {
    await use(new DashboardPage(page));
  },

  projectPage: async ({ page }, use) => {
    await use(new ProjectPage(page));
  },
});

export { expect } from '@playwright/test';
