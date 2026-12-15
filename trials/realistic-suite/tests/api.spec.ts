import { test, expect } from './fixtures/test';
import type { APIRequestContext } from '@playwright/test';
import { ALICE } from './data/users';

test.describe('REST API', () => {
  test('lists projects as JSON', async ({ request, seed }) => {
    const response = await request.get('/api/projects');
    expect(response.ok()).toBeTruthy();
    expect(response.status()).toBe(200);
    expect(response.headers()['content-type']).toBe('application/json; charset=utf-8');
    expect(response.headers()['cache-control']).toBe('no-store');

    const projects = await response.json();
    expect(projects).toHaveLength(seed.projects.length);
    expect(projects[0]).toEqual({
      id: 1,
      name: 'Website redesign',
      owner: 'Alice Martin',
      status: 'active',
      priority: 'high',
      due: '2026-02-14',
      taskCount: 3,
      openTaskCount: 2,
    });
    expect(projects.map((p: { name: string }) => p.name)).toContain('Data warehouse');
  });

  test('filters projects with a query parameter', async ({ request }) => {
    const response = await request.get('/api/projects', { params: { q: 'migration' } });
    await expect(response).toBeOK();
    expect(await response.json()).toMatchObject([{ id: 3, name: 'Billing migration' }]);
  });

  test('validates new projects', async ({ request }) => {
    const response = await request.post('/api/projects', { data: { name: '   ', status: 'archived' } });
    expect(response.status()).toBe(422);
    expect(await response.json()).toEqual({ errors: { name: 'Name is required', status: 'Unknown status' } });
  });

  test('returns 404 for unknown resources', async ({ request }) => {
    const response = await request.get('/api/projects/424242');
    expect(response.status()).toBe(404);
    expect((await response.json()).error).toBe('Project not found');
  });

  test('echoes the caller request id', async ({ request }) => {
    const response = await request.get('/api/stats', { headers: { 'x-request-id': 'api-test-42' } });
    expect(response.headersArray()).toContainEqual({ name: 'x-request-id', value: 'api-test-42' });
  });

  test('rejects requests without a session', async ({ playwright, baseURL }) => {
    const anonymous = await playwright.request.newContext({ baseURL, storageState: { cookies: [], origins: [] } });
    const response = await anonymous.get('/api/projects');
    expect(response.status()).toBe(401);
    expect(await response.json()).toEqual({ error: 'Authentication required' });
    await anonymous.dispose();
  });

  test('signs in through the API and receives an HttpOnly cookie', async ({ playwright, baseURL }) => {
    const client = await playwright.request.newContext({ baseURL, storageState: { cookies: [], origins: [] } });
    const response = await client.post('/api/login', { data: { email: ALICE.email, password: ALICE.password, remember: true } });
    expect(response.status()).toBe(200);
    expect(await response.json()).toEqual({ user: { id: 'u1', email: ALICE.email, name: ALICE.name } });

    const setCookie = response.headersArray().find((h) => h.name.toLowerCase() === 'set-cookie')?.value ?? '';
    expect(setCookie).toMatch(/^acme_session=/);
    expect(setCookie).toContain('HttpOnly');
    expect(setCookie).toContain('Max-Age=2592000');

    const me = await client.get('/api/me');
    expect(await me.json()).toMatchObject({ email: ALICE.email });
    await client.dispose();
  });

  test('uses the API to seed data before checking the UI', async ({ api, page }) => {
    const created = await api.createProject({ name: 'API-first onboarding', status: 'active', owner: 'Carla Diaz' });
    expect(created).toMatchObject({ name: 'API-first onboarding', status: 'active', tasks: [] });

    await page.goto('/dashboard');
    await expect(page.getByRole('link', { name: 'API-first onboarding' })).toBeVisible();
    await expect(page.getByTestId('stat-active').locator('.stat-value')).toHaveText('4');
  });
});

test.describe('Project lifecycle', () => {
  test.describe.configure({ mode: 'serial' });

  let client: APIRequestContext;
  let projectId: number;

  test.beforeAll(async ({ playwright, baseURL, storageState }, workerInfo) => {
    client = await playwright.request.newContext({
      baseURL,
      storageState,
      extraHTTPHeaders: { 'x-acme-namespace': `lifecycle-${workerInfo.project.name}` },
    });
    expect((await client.post('/api/reset')).status()).toBe(204);
  });

  test.afterAll(async () => {
    await client.dispose();
  });

  test('creates a project', async () => {
    const response = await client.post('/api/projects', {
      data: { name: 'Lifecycle project', priority: 'high', tags: ['web'] },
    });
    expect(response.status()).toBe(201);
    const project = await response.json();
    expect(response.headers().location).toBe(`/api/projects/${project.id}`);
    expect(project).toMatchObject({ name: 'Lifecycle project', status: 'planned', owner: 'Alice Martin' });
    projectId = project.id;
  });

  test('updates it', async () => {
    const response = await client.put(`/api/projects/${projectId}`, { data: { status: 'active', due: '2026-09-01' } });
    await expect(response).toBeOK();
    expect(await response.json()).toMatchObject({ id: projectId, status: 'active', due: '2026-09-01', priority: 'high' });
  });

  test('adds and completes a task', async () => {
    const created = await client.post(`/api/projects/${projectId}/tasks`, { data: { title: 'Kick-off' } });
    expect(created.status()).toBe(201);
    const task = await created.json();

    const updated = await client.put(`/api/projects/${projectId}/tasks/${task.id}`, { data: { done: true } });
    expect(await updated.json()).toEqual({ id: task.id, title: 'Kick-off', done: true });

    const stats = await (await client.get('/api/stats')).json();
    expect(stats.completedTasks).toBe(6);
  });

  test('deletes it', async () => {
    const response = await client.delete(`/api/projects/${projectId}`);
    expect(response.status()).toBe(204);
    expect(await response.body()).toHaveLength(0);
    expect((await client.get(`/api/projects/${projectId}`)).status()).toBe(404);
  });
});
