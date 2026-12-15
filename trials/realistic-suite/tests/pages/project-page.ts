import { expect, type Locator, type Page } from '@playwright/test';

export class ProjectPage {
  readonly title: Locator;
  readonly nameInput: Locator;
  readonly status: Locator;
  readonly dueDate: Locator;
  readonly tags: Locator;
  readonly description: Locator;
  readonly saveButton: Locator;
  readonly discardButton: Locator;
  readonly tasks: Locator;
  readonly taskTitles: Locator;
  readonly newTask: Locator;
  readonly toast: Locator;

  constructor(readonly page: Page) {
    this.title = page.getByRole('heading', { level: 1 });
    this.nameInput = page.getByLabel('Project name');
    this.status = page.getByLabel('Status');
    this.dueDate = page.getByLabel('Due date');
    this.tags = page.getByLabel('Tags');
    this.description = page.getByLabel('Description');
    this.saveButton = page.getByRole('button', { name: 'Save changes' });
    this.discardButton = page.getByRole('button', { name: 'Discard changes' });
    this.tasks = page.getByTestId('task');
    this.taskTitles = this.tasks.locator('label');
    this.newTask = page.getByPlaceholder('What needs to be done?');
    this.toast = page.getByRole('status').filter({ has: page.locator('.toast') });
  }

  async goto(id: number) {
    await this.page.goto(`/projects/${id}`);
    await expect(this.nameInput).not.toBeEmpty();
  }

  priority(label: 'Low' | 'Medium' | 'High'): Locator {
    return this.page.getByRole('radio', { name: label });
  }

  task(title: string): Locator {
    return this.tasks.filter({ hasText: title });
  }
}
