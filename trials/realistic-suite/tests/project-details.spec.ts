import { test, expect } from './fixtures/test';

test.describe('Project details', () => {
  test('shows the project header and breadcrumb', async ({ projectPage, page }) => {
    await projectPage.goto(1);
    await expect(page).toHaveTitle('Website redesign · Acme Tasks');
    await expect(projectPage.title).toHaveText('Website redesign');
    await expect(page.getByTitle('Double-click to rename')).toBeVisible();
    await expect(page.getByAltText('Avatar of Alice Martin')).toBeVisible();
    await expect(page.locator('#project-status')).toHaveClass(/badge-active/);
    await expect(page.getByRole('navigation', { name: 'Breadcrumb' })).toMatchAriaSnapshot(`
      - navigation "Breadcrumb":
        - list:
          - listitem:
            - link "Dashboard"
          - listitem: Website redesign
    `);
  });

  test('loads the saved values into the edit form', async ({ projectPage }) => {
    await projectPage.goto(3);
    await expect(projectPage.nameInput).toHaveValue('Billing migration');
    await expect(projectPage.nameInput).toBeEditable();
    await expect(projectPage.status).toHaveValue('on-hold');
    await expect(projectPage.priority('High')).toBeChecked();
    await expect(projectPage.priority('Low')).not.toBeChecked();
    await expect(projectPage.dueDate).toHaveValue('2026-01-20');
    await expect(projectPage.tags).toHaveValues(['backend', 'payments']);
    await expect(projectPage.saveButton.or(projectPage.discardButton)).toHaveCount(2);
    for (const button of await projectPage.saveButton.or(projectPage.discardButton).all()) {
      await expect(button, 'nothing to save on a pristine form').toBeDisabled();
    }
  });

  test('edits every field and saves with a confirmation toast', async ({ projectPage, page, api }) => {
    await projectPage.goto(2);

    await test.step('change the fields', async () => {
      await projectPage.nameInput.fill('Mobile app GA');
      await projectPage.status.selectOption({ label: 'Active' });
      await projectPage.priority('High').check();
      await projectPage.dueDate.fill('2026-05-04');
      await projectPage.tags.selectOption(['mobile', 'web']);
      await projectPage.description.fill('General availability on both stores.');
      await expect(page.getByText('36 / 500 characters')).toBeVisible();
      await expect(projectPage.saveButton).toBeEnabled();
    });

    await test.step('save', async () => {
      const requestPromise = page.waitForRequest((req) => req.method() === 'PUT' && req.url().endsWith('/api/projects/2'));
      await projectPage.saveButton.click();
      const request = await requestPromise;
      expect(request.postDataJSON()).toEqual({
        name: 'Mobile app GA',
        status: 'active',
        priority: 'high',
        due: '2026-05-04',
        tags: ['web', 'mobile'],
        description: 'General availability on both stores.',
      });
      await expect(projectPage.toast).toHaveText('Project saved');
      await expect(projectPage.title).toHaveText('Mobile app GA');
      await expect(projectPage.saveButton).toBeDisabled();
    });

    await test.step('the change survives a reload', async () => {
      await page.reload();
      await expect(projectPage.status).toHaveValue('active');
      await expect(projectPage.tags).toHaveValues(['web', 'mobile']);
      expect(await api.getProject(2)).toMatchObject({ name: 'Mobile app GA', priority: 'high' });
    });
  });

  test('requires a project name and can discard edits', async ({ projectPage }) => {
    await projectPage.goto(1);
    await projectPage.nameInput.clear();
    await projectPage.saveButton.click();

    await expect(projectPage.nameInput).toHaveAttribute('aria-invalid', 'true');
    await expect(projectPage.nameInput).toHaveAccessibleDescription('Project name is required');
    await expect(projectPage.nameInput).toBeFocused();

    await projectPage.discardButton.click();
    await expect(projectPage.nameInput).toHaveValue('Website redesign');
    await expect(projectPage.nameInput).not.toHaveAttribute('aria-invalid');
  });

  test('adds, completes and deletes tasks', async ({ projectPage, page }) => {
    await projectPage.goto(1);
    await expect(projectPage.tasks).toHaveCount(3);
    await expect(page.getByText('1 of 3 done')).toBeVisible();

    await projectPage.newTask.pressSequentially('Write release notes');
    await projectPage.newTask.press('Enter');
    await expect(projectPage.tasks).toHaveCount(4);
    await expect(projectPage.newTask).toBeEmpty();
    await expect(projectPage.taskTitles.last()).toHaveText('Write release notes');

    await projectPage.task('Draft new navigation').getByRole('checkbox').check();
    await expect(projectPage.task('Draft new navigation').getByRole('checkbox')).toBeChecked();
    await expect(projectPage.task('Draft new navigation')).toHaveClass('done');
    await projectPage.task('Audit current pages').getByRole('checkbox').uncheck();
    await expect(page.getByText('1 of 4 done')).toBeVisible();
    await expect(page.getByRole('progressbar', { name: 'Task completion' })).toHaveAttribute('value', '1');

    const deleteButton = page.getByRole('button', { name: 'Delete Build component library' }).and(page.getByTitle('Delete task'));
    await deleteButton.click();
    await expect(projectPage.taskTitles).toHaveText(['Audit current pages', 'Draft new navigation', 'Write release notes']);
    await expect(projectPage.toast).toContainText('Deleted “Build component library”');
  });

  test('renames the project by double-clicking its title', async ({ projectPage, page }) => {
    await projectPage.goto(6);
    await projectPage.title.dblclick();

    const rename = page.getByRole('textbox', { name: 'Rename project' });
    await expect(rename).toBeFocused();
    await rename.fill('A11y audit 2026');
    await rename.press('Enter');

    await expect(projectPage.title).toHaveText('A11y audit 2026');
    await expect(projectPage.nameInput).toHaveValue('A11y audit 2026');
    await expect(projectPage.toast).toHaveText('Project renamed');
  });

  test('renders a project seeded through the API', async ({ projectPage, api, page }) => {
    const project = await api.createProject({
      name: 'Seeded launch checklist',
      priority: 'low',
      tasks: [{ title: 'Book the venue' }, { title: 'Send invites', done: true }],
    });

    await projectPage.goto(project.id);
    await expect(projectPage.title).toHaveText('Seeded launch checklist');
    await expect(projectPage.priority('Low')).toBeChecked();
    await expect(projectPage.taskTitles).toHaveText(['Book the venue', 'Send invites']);
    await expect(page.getByAltText(`Avatar of ${project.owner}`)).toBeVisible();
  });

  test('reports an unknown project', async ({ page }) => {
    await page.goto('/projects/9999');
    await expect(page.getByRole('alert')).toHaveText('Project not found.');
    await expect(page.locator('#project-view')).toBeHidden();
    await expect(page.locator('#project-view')).toBeAttached();
  });

  test('reorders tasks by drag and drop', async ({ projectPage, page }) => {
    test.fixme(true, 'Drag handles are not implemented yet (ACME-212)');
    await projectPage.goto(1);
    await projectPage.task('Build component library').dragTo(projectPage.task('Audit current pages'));
    await expect(projectPage.tasks.first()).toHaveText('Build component library');
    await expect(page.getByRole('status')).toHaveText('Order saved');
  });
});
