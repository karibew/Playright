import { api, DEFAULT_PREFS, initShell, loadPrefs, savePrefs, toast } from '/assets/app.js';

let prefs = loadPrefs();
const switches = [...document.querySelectorAll('[role="switch"][data-pref]')];
const compact = document.getElementById('compact-toggle');
const dialog = document.getElementById('reset-dialog');

function render() {
  for (const sw of switches) sw.setAttribute('aria-checked', String(Boolean(prefs[sw.dataset.pref])));
  document.querySelectorAll('input[name="theme"]').forEach((r) => (r.checked = r.value === prefs.theme));
  compact.setAttribute('aria-pressed', String(Boolean(prefs.compact)));
}

function update(patch) {
  prefs = { ...prefs, ...patch };
  savePrefs(prefs);
  render();
}

for (const sw of switches) {
  sw.addEventListener('click', () => {
    update({ [sw.dataset.pref]: sw.getAttribute('aria-checked') !== 'true' });
    toast('Preferences saved');
  });
}
document.querySelectorAll('input[name="theme"]').forEach((r) =>
  r.addEventListener('change', () => update({ theme: r.value })),
);
compact.addEventListener('click', () => update({ compact: !prefs.compact }));

document.getElementById('reset-prefs').addEventListener('click', () => dialog.showModal());
dialog.addEventListener('close', () => {
  if (dialog.returnValue === 'confirm') {
    update({ ...DEFAULT_PREFS });
    toast('Preferences reset');
  }
});

document.getElementById('delete-account').addEventListener('click', async () => {
  const status = document.getElementById('account-status');
  if (!window.confirm('Delete your account? This cannot be undone.')) {
    status.textContent = 'Account deletion cancelled.';
    return;
  }
  await api('/api/account', { method: 'DELETE' });
  status.textContent = 'Your account is scheduled for deletion.';
});

render();
await initShell();
