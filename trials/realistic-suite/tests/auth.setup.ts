import { test as setup, expect } from '@playwright/test';
import { STORAGE_STATE } from '../playwright.config';
import { ALICE } from './data/users';

setup('sign in as Alice through the login form', async ({ page }) => {
  await page.goto('/login');
  await page.getByLabel('Email').fill(ALICE.email);
  await page.getByLabel('Password').fill(ALICE.password);
  await page.getByRole('button', { name: 'Sign in' }).click();

  await page.waitForURL('/dashboard');
  await expect(page.getByTestId('current-user')).toHaveText(ALICE.name);

  await page.context().storageState({ path: STORAGE_STATE });
});
