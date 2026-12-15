import { api, initShell, toast } from '/assets/app.js';

const form = document.getElementById('upload-form');
const input = document.getElementById('file-input');
const summary = document.getElementById('selection-summary');
const uploadButton = form.querySelector('button[type="submit"]');
const list = document.getElementById('file-list');
const empty = document.getElementById('files-empty');
const deleteButton = document.getElementById('delete-selected');
let files = [];
const selected = new Set();

function formatSize(bytes) {
  return bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(1)} KB`;
}

function renderSelection() {
  const names = [...input.files].map((f) => f.name);
  summary.textContent = names.length ? `Selected: ${names.join(', ')}` : 'No files selected';
  uploadButton.disabled = names.length === 0;
}

function renderList() {
  list.replaceChildren(
    ...files.map((f) => {
      const li = document.createElement('li');
      li.setAttribute('role', 'option');
      li.setAttribute('aria-selected', String(selected.has(f.id)));
      li.dataset.fileId = f.id;
      const name = document.createElement('span');
      name.className = 'file-name';
      name.textContent = f.name;
      const size = document.createElement('span');
      size.className = 'file-size';
      size.textContent = formatSize(f.size);
      li.append(name, size);
      return li;
    }),
  );
  list.hidden = files.length === 0;
  empty.hidden = files.length > 0;
  deleteButton.disabled = selected.size === 0;
  deleteButton.textContent = selected.size ? `Delete selected (${selected.size})` : 'Delete selected';
}

list.addEventListener('click', (e) => {
  const li = e.target.closest('[role="option"]');
  if (!li) return;
  const id = Number(li.dataset.fileId);
  if (e.ctrlKey || e.metaKey) {
    if (selected.has(id)) selected.delete(id);
    else selected.add(id);
  } else {
    selected.clear();
    selected.add(id);
  }
  renderList();
});

input.addEventListener('change', renderSelection);

form.addEventListener('submit', async (e) => {
  e.preventDefault();
  const body = new FormData();
  for (const file of input.files) body.append('files', file, file.name);
  const added = await api('/api/files', { method: 'POST', body });
  files = [...files, ...added];
  form.reset();
  renderSelection();
  renderList();
  toast(added.length === 1 ? '1 file uploaded' : `${added.length} files uploaded`);
});

deleteButton.addEventListener('click', async () => {
  for (const id of selected) await api(`/api/files/${id}`, { method: 'DELETE' });
  files = files.filter((f) => !selected.has(f.id));
  selected.clear();
  renderList();
});

await initShell();
files = await api('/api/files');
renderList();
