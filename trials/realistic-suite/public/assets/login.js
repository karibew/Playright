const form = document.getElementById('login-form');
const email = document.getElementById('email');
const password = document.getElementById('password');
const remember = document.getElementById('remember');
const formError = document.getElementById('login-error');
const submit = form.querySelector('button[type="submit"]');
const params = new URLSearchParams(location.search);

if (params.get('signedOut')) document.getElementById('signed-out-notice').hidden = false;

function setFieldError(input, message) {
  const el = document.getElementById(`${input.id}-error`);
  el.textContent = message || '';
  if (message) input.setAttribute('aria-invalid', 'true');
  else input.removeAttribute('aria-invalid');
}

function validate() {
  let firstInvalid = null;
  const value = email.value.trim();
  if (!value) setFieldError(email, 'Email is required');
  else if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(value)) setFieldError(email, 'Enter a valid email address');
  else setFieldError(email, '');
  if (email.hasAttribute('aria-invalid')) firstInvalid = email;

  if (!password.value) setFieldError(password, 'Password is required');
  else setFieldError(password, '');
  if (!firstInvalid && password.hasAttribute('aria-invalid')) firstInvalid = password;
  return firstInvalid;
}

function safeNext() {
  const next = params.get('next') || '/dashboard';
  return next.startsWith('/') && !next.startsWith('//') ? next : '/dashboard';
}

form.addEventListener('submit', async (e) => {
  e.preventDefault();
  formError.hidden = true;
  formError.textContent = '';
  const invalid = validate();
  if (invalid) {
    invalid.focus();
    return;
  }
  submit.disabled = true;
  submit.textContent = 'Signing in…';
  try {
    const res = await fetch('/api/login', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ email: email.value.trim(), password: password.value, remember: remember.checked }),
    });
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      formError.textContent = data.error || 'Sign in failed';
      formError.hidden = false;
      password.value = '';
      password.focus();
      return;
    }
    location.assign(safeNext());
  } finally {
    submit.disabled = false;
    submit.textContent = 'Sign in';
  }
});
