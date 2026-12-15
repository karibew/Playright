import { api, initShell, toast } from '/assets/app.js';

const STATUS_LABELS = { planned: 'Planned', active: 'Active', 'on-hold': 'On hold', done: 'Done' };
const id = Number(location.pathname.split('/').pop());
const form = document.getElementById('project-form');
const els = form.elements;
const saveButton = form.querySelector('button[type="submit"]');
const discardButton = document.getElementById('discard');
const title = document.getElementById('project-title');
const descCount = document.getElementById('description-count');
let project;

function formValues() {
  return {
    name: els.name.value,
    status: els.status.value,
    priority: form.querySelector('input[name="priority"]:checked')?.value,
    due: els.due.value,
    tags: [...els.tags.selectedOptions].map((o) => o.value),
    description: els.description.value,
  };
}

function snapshot(p) {
  return JSON.stringify({ name: p.name, status: p.status, priority: p.priority, due: p.due, tags: [...p.tags], description: p.description });
}

function updateDirty() {
  const dirty = snapshot(formValues()) !== snapshot(project);
  saveButton.disabled = !dirty;
  discardButton.disabled = !dirty;
}

function updateCount() {
  descCount.textContent = `${els.description.value.length} / 500 characters`;
}

function fillForm() {
  els.name.value = project.name;
  els.status.value = project.status;
  form.querySelectorAll('input[name="priority"]').forEach((r) => (r.checked = r.value === project.priority));
  els.due.value = project.due;
  [...els.tags.options].forEach((o) => (o.selected = project.tags.includes(o.value)));
  els.description.value = project.description;
  setNameError('');
  updateCount();
  updateDirty();
}

function renderHeader() {
  document.title = `${project.name} · Acme Tasks`;
  title.textContent = project.name;
  document.getElementById('crumb-current').textContent = project.name;
  const status = document.getElementById('project-status');
  status.textContent = STATUS_LABELS[project.status];
  status.className = `badge badge-${project.status}`;
  document.getElementById('owner-avatar').alt = `Avatar of ${project.owner}`;
}

function setNameError(message) {
  document.getElementById('name-error').textContent = message;
  if (message) els.name.setAttribute('aria-invalid', 'true');
  else els.name.removeAttribute('aria-invalid');
}

function renderTasks() {
  const list = document.getElementById('task-list');
  list.replaceChildren(
    ...project.tasks.map((t) => {
      const li = document.createElement('li');
      li.dataset.testid = 'task';
      li.className = t.done ? 'done' : '';
      li.innerHTML = `
        <input type="checkbox" id="task-${t.id}">
        <label for="task-${t.id}"></label>
        <button type="button" class="icon-button" title="Delete task">✕</button>`;
      li.querySelector('input').checked = t.done;
      li.querySelector('label').textContent = t.title;
      li.querySelector('button').setAttribute('aria-label', `Delete ${t.title}`);
      li.querySelector('input').addEventListener('change', async (e) => {
        const updated = await api(`/api/projects/${id}/tasks/${t.id}`, { method: 'PUT', body: { done: e.target.checked } });
        Object.assign(t, updated);
        renderTasks();
      });
      li.querySelector('button').addEventListener('click', async () => {
        await api(`/api/projects/${id}/tasks/${t.id}`, { method: 'DELETE' });
        project.tasks = project.tasks.filter((x) => x !== t);
        renderTasks();
        toast(`Deleted “${t.title}”`);
      });
      return li;
    }),
  );
  const done = project.tasks.filter((t) => t.done).length;
  const progress = document.getElementById('task-progress');
  progress.max = Math.max(project.tasks.length, 1);
  progress.value = done;
  document.getElementById('task-summary').textContent = `${done} of ${project.tasks.length} done`;
  document.getElementById('tasks-empty').hidden = project.tasks.length > 0;
}

form.addEventListener('input', () => {
  updateCount();
  updateDirty();
});
form.addEventListener('change', updateDirty);
discardButton.addEventListener('click', fillForm);

form.addEventListener('submit', async (e) => {
  e.preventDefault();
  const values = formValues();
  if (!values.name.trim()) {
    setNameError('Project name is required');
    els.name.focus();
    return;
  }
  setNameError('');
  saveButton.disabled = true;
  try {
    project = await api(`/api/projects/${id}`, { method: 'PUT', body: values });
    renderHeader();
    fillForm();
    toast('Project saved');
  } catch (err) {
    if (err.data?.errors?.name) setNameError(err.data.errors.name);
    toast('Could not save project');
    updateDirty();
  }
});

// Inline rename by double-clicking the title.
title.addEventListener('dblclick', () => {
  const input = document.createElement('input');
  input.value = project.name;
  input.setAttribute('aria-label', 'Rename project');
  title.replaceChildren(input);
  input.focus();
  input.select();
  input.addEventListener('keydown', async (e) => {
    if (e.key === 'Escape') {
      renderHeader();
    } else if (e.key === 'Enter' && input.value.trim()) {
      project = await api(`/api/projects/${id}`, { method: 'PUT', body: { name: input.value } });
      renderHeader();
      fillForm();
      toast('Project renamed');
    }
  });
});

document.getElementById('new-task-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const input = document.getElementById('new-task');
  if (!input.value.trim()) return;
  const task = await api(`/api/projects/${id}/tasks`, { method: 'POST', body: { title: input.value } });
  project.tasks.push(task);
  input.value = '';
  renderTasks();
});

await initShell();
try {
  project = await api(`/api/projects/${id}`);
  document.getElementById('project-view').hidden = false;
  renderHeader();
  fillForm();
  renderTasks();
} catch (err) {
  const box = document.getElementById('load-error');
  box.textContent = err.status === 404 ? 'Project not found.' : 'Could not load project.';
  box.hidden = false;
  document.getElementById('crumb-current').textContent = 'Not found';
}
