import { expect, type Locator, type Page } from '@playwright/test';

export class DashboardPage {
  readonly heading: Locator;
  readonly searchBox: Locator;
  readonly table: Locator;
  readonly rows: Locator;
  readonly resultCount: Locator;
  readonly emptyState: Locator;
  readonly statsError: Locator;

  constructor(readonly page: Page) {
    this.heading = page.getByRole('heading', { name: 'Dashboard', level: 1 });
    this.searchBox = page.getByRole('searchbox', { name: 'Search projects' });
    this.table = page.getByRole('table', { name: 'Projects' });
    this.rows = this.table.getByRole('row').filter({ has: page.getByRole('cell') });
    this.resultCount = page.locator('#result-count');
    this.emptyState = page.getByText('No projects match your search.');
    this.statsError = page.getByRole('alert').filter({ hasText: 'Could not load statistics' });
  }

  async goto() {
    await this.page.goto('/dashboard');
    await expect(this.heading).toBeVisible();
  }

  stat(testId: 'stat-open' | 'stat-completed' | 'stat-active'): Locator {
    return this.page.getByTestId(testId).locator('.stat-value');
  }

  row(projectName: string): Locator {
    return this.rows.filter({ has: this.page.getByRole('link', { name: projectName, exact: true }) });
  }

  columnHeader(name: string): Locator {
    return this.table.getByRole('columnheader', { name });
  }

  async sortBy(column: string) {
    await this.columnHeader(column).getByRole('button').click();
  }

  async projectNames(): Promise<string[]> {
    const names: string[] = [];
    for (const row of await this.rows.all()) {
      names.push(await row.getByRole('link').innerText());
    }
    return names;
  }
}
