// `page.mouse.wheel(deltaX, deltaY)` on WebKit: a cancelable `wheel` event at the pointer, then,
// unless a listener cancelled it, the scroll a real wheel would make. Per axis, the delta goes to
// the nearest ancestor that can still scroll that way (scroll latching: no chaining of a partial
// remainder), else to the viewport. Called as `(shim)(x, y, deltaX, deltaY, modifiers)`.
(function (x, y, dx, dy, mods) {
  dx = Number(dx) || 0;
  dy = Number(dy) || 0;
  let el = document.elementFromPoint(x, y);
  while (el && el.shadowRoot) {
    const inner = el.shadowRoot.elementFromPoint(x, y);
    if (!inner || inner === el) break;
    el = inner;
  }
  const target = el || document.documentElement;
  const ev = new WheelEvent('wheel', {
    deltaX: dx, deltaY: dy, deltaZ: 0, deltaMode: 0,
    clientX: x, clientY: y, screenX: x, screenY: y,
    altKey: mods.includes('Alt'), ctrlKey: mods.includes('Control'),
    metaKey: mods.includes('Meta'), shiftKey: mods.includes('Shift'),
    bubbles: true, cancelable: true, composed: true, view: window,
  });
  if (!target.dispatchEvent(ev)) return false;

  const viewport = document.scrollingElement || document.documentElement;
  const parentOf = (n) => n.parentElement || (n.getRootNode && n.getRootNode().host) || null;
  const room = (n, axis, d) => {
    const pos = axis === 'y' ? n.scrollTop : n.scrollLeft;
    const max = axis === 'y' ? n.scrollHeight - n.clientHeight : n.scrollWidth - n.clientWidth;
    return d > 0 ? pos < max - 0.5 : pos > 0.5;
  };
  const scrollerFor = (axis, d) => {
    if (!d) return null;
    const prop = axis === 'y' ? 'overflowY' : 'overflowX';
    for (let n = target; n; n = parentOf(n)) {
      if (n === document.body || n === document.documentElement) break;
      if (/(auto|scroll|overlay)/.test(getComputedStyle(n)[prop]) && room(n, axis, d)) return n;
    }
    const blocked = [document.documentElement, document.body].some(
      (n) => n && /(hidden|clip)/.test(getComputedStyle(n)[prop]),
    );
    return !blocked && room(viewport, axis, d) ? viewport : null;
  };
  const sx = scrollerFor('x', dx);
  const sy = scrollerFor('y', dy);
  if (sx) sx.scrollBy({ left: dx, behavior: 'instant' });
  if (sy) sy.scrollBy({ top: dy, behavior: 'instant' });
  return true;
})
