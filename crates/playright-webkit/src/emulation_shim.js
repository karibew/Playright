// Locale and timezone emulation for WebKit, injected as a document-start user script in the
// page world, before every other script (a fake clock added later wraps these globals).
// WKWebView has no native locale or timezone override, so the JavaScript surface that exposes
// them is rebuilt here: navigator.language(s), Intl defaults, Date local-time behaviour.
// The two placeholders below are replaced by JSON values (null = leave the system value alone).
// Idempotent: a second run only updates the configuration.
(() => {
  'use strict';
  const G = globalThis;
  const REG = Symbol.for('playright.emulation');
  const cfgLocale = __PR_LOCALE__;
  const cfgTz = __PR_TZ__;
  const prior = G[REG];
  if (prior) {
    prior.set(cfgLocale, cfgTz);
    return;
  }

  const S = { locale: null, tz: null };
  const NI = G.Intl;
  const NativeDate = G.Date;
  const DP = NativeDate.prototype;
  const NativeDTF = NI.DateTimeFormat;
  const nativeParse = NativeDate.parse;
  const def = (obj, name, value) =>
    Object.defineProperty(obj, name, { value, writable: true, configurable: true, enumerable: false });
  const named = (name, fn) => def(fn, 'name', name);

  // ---- Intl defaults -------------------------------------------------------------------
  const dl = (l) => (l === undefined && S.locale !== null ? S.locale : l);
  const withTz = (o) => {
    if (S.tz === null) return o;
    if (o === undefined || o === null) return { timeZone: S.tz };
    if (typeof o !== 'object' && typeof o !== 'function') return o;
    return o.timeZone === undefined ? Object.assign({}, o, { timeZone: S.tz }) : o;
  };
  const wrapCtor = (Native, adjust) =>
    new Proxy(Native, {
      construct: (t, args, nt) => Reflect.construct(t, adjust(args), nt),
      apply: (t, _this, args) => Reflect.construct(t, adjust(args), t),
    });
  const localeOnly = (args) => {
    const a = Array.prototype.slice.call(args);
    a[0] = dl(a[0]);
    return a;
  };
  const dtfArgs = (args) => {
    const a = Array.prototype.slice.call(args);
    a[0] = dl(a[0]);
    a[1] = withTz(a[1]);
    return a;
  };
  def(NI, 'DateTimeFormat', wrapCtor(NativeDTF, dtfArgs));
  for (const name of ['NumberFormat', 'Collator', 'PluralRules', 'RelativeTimeFormat', 'ListFormat', 'Segmenter']) {
    if (typeof NI[name] === 'function') def(NI, name, wrapCtor(NI[name], localeOnly));
  }
  const localized = (proto, name) => {
    const native = proto[name];
    if (typeof native !== 'function') return;
    def(proto, name, named(name, function (...a) {
      a[0] = dl(a[0]);
      return native.apply(this, a);
    }));
  };
  localized(Number.prototype, 'toLocaleString');
  if (typeof BigInt === 'function') localized(BigInt.prototype, 'toLocaleString');
  localized(String.prototype, 'toLocaleUpperCase');
  localized(String.prototype, 'toLocaleLowerCase');
  {
    const nativeCompare = String.prototype.localeCompare;
    def(String.prototype, 'localeCompare', named('localeCompare', function (that, l, o) {
      return nativeCompare.call(this, that, dl(l), o);
    }));
  }

  // ---- Date ----------------------------------------------------------------------------
  const nat = {};
  for (const n of Object.getOwnPropertyNames(DP)) {
    if (typeof DP[n] === 'function') nat[n] = DP[n];
  }
  const utcOf = (y, mo, d, h, mi, s, ms) => {
    const t = new NativeDate(0);
    nat.setUTCFullYear.call(t, y, mo, d);
    nat.setUTCHours.call(t, h, mi, s, ms);
    return nat.getTime.call(t);
  };
  const fmtCache = new Map();
  const fmt = (tz) => {
    let f = fmtCache.get(tz);
    if (!f) {
      f = new NativeDTF('en-US', {
        timeZone: tz, hourCycle: 'h23', calendar: 'gregory', numberingSystem: 'latn',
        year: 'numeric', month: 'numeric', day: 'numeric',
        hour: 'numeric', minute: 'numeric', second: 'numeric',
      });
      fmtCache.set(tz, f);
    }
    return f;
  };
  // Offset (ms, local minus UTC) of the target zone at the UTC instant `t`.
  const offsetAt = (t) => {
    const p = {};
    for (const part of fmt(S.tz).formatToParts(t)) p[part.type] = part.value;
    const wall = utcOf(+p.year, p.month - 1, +p.day, p.hour % 24, +p.minute, +p.second, 0);
    return wall - Math.floor(t / 1000) * 1000;
  };
  // A wall-clock time (as if it were UTC) to the UTC instant it names in the target zone;
  // like the engines: the earlier instant of a repeated hour, shifted forward over a gap.
  const toUtc = (w) => {
    if (w !== w) return NaN;
    let before;
    let after;
    try {
      before = offsetAt(w - 86400000);
      after = offsetAt(w + 86400000);
    } catch (_) {
      return NaN;
    }
    const found = [];
    for (const o of before === after ? [before] : [before, after]) {
      if (offsetAt(w - o) === o) found.push(w - o);
    }
    return found.length ? Math.min.apply(null, found) : w - before;
  };
  // A Date holding the wall-clock fields, read with the UTC getters.
  const wallDate = (d) => {
    const t = nat.getTime.call(d);
    return t !== t ? null : new NativeDate(t + offsetAt(t));
  };
  const reader = (name, utcName, post) =>
    def(DP, name, named(name, function () {
      if (S.tz === null) return nat[name].call(this);
      const w = wallDate(this);
      if (w === null) return NaN;
      const v = nat[utcName].call(w);
      return post ? post(v) : v;
    }));
  reader('getFullYear', 'getUTCFullYear');
  reader('getYear', 'getUTCFullYear', (y) => y - 1900);
  reader('getMonth', 'getUTCMonth');
  reader('getDate', 'getUTCDate');
  reader('getDay', 'getUTCDay');
  reader('getHours', 'getUTCHours');
  reader('getMinutes', 'getUTCMinutes');
  reader('getSeconds', 'getUTCSeconds');
  reader('getMilliseconds', 'getUTCMilliseconds');
  def(DP, 'getTimezoneOffset', named('getTimezoneOffset', function () {
    if (S.tz === null) return nat.getTimezoneOffset.call(this);
    const t = nat.getTime.call(this);
    return t !== t ? NaN : 0 - offsetAt(t) / 60000;
  }));
  const setter = (name, utcName, max) =>
    def(DP, name, named(name, function (...a) {
      if (S.tz === null) return nat[name].apply(this, a);
      const t = nat.getTime.call(this);
      if (t !== t && name !== 'setFullYear') return NaN;
      const w = new NativeDate(t !== t ? 0 : t + offsetAt(t));
      const args = a.slice(0, max);
      if (!args.length) args.push(NaN);
      nat[utcName].apply(w, args);
      return nat.setTime.call(this, toUtc(nat.getTime.call(w)));
    }));
  setter('setFullYear', 'setUTCFullYear', 3);
  setter('setMonth', 'setUTCMonth', 2);
  setter('setDate', 'setUTCDate', 1);
  setter('setHours', 'setUTCHours', 4);
  setter('setMinutes', 'setUTCMinutes', 3);
  setter('setSeconds', 'setUTCSeconds', 2);
  setter('setMilliseconds', 'setUTCMilliseconds', 1);

  const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const pad = (n, w) => String(n).padStart(w, '0');
  const zoneName = (t) => {
    try {
      const f = new NativeDTF('en-US', { timeZone: S.tz, timeZoneName: 'long' });
      const part = f.formatToParts(t).find((p) => p.type === 'timeZoneName');
      return part ? part.value : S.tz;
    } catch (_) {
      return S.tz;
    }
  };
  const parts = (d) => {
    const t = nat.getTime.call(d);
    if (t !== t) return null;
    const off = offsetAt(t);
    const w = new NativeDate(t + off);
    const g = (n) => nat[n].call(w);
    const abs = Math.abs(off) / 60000;
    const y = g('getUTCFullYear');
    return {
      date: DAYS[g('getUTCDay')] + ' ' + MONTHS[g('getUTCMonth')] + ' ' + pad(g('getUTCDate'), 2) + ' ' +
        (y < 0 ? '-' + pad(-y, 6) : pad(y, 4)),
      time: pad(g('getUTCHours'), 2) + ':' + pad(g('getUTCMinutes'), 2) + ':' + pad(g('getUTCSeconds'), 2) +
        ' GMT' + (off < 0 ? '-' : '+') + pad(Math.floor(abs / 60), 2) + pad(Math.floor(abs % 60), 2) +
        ' (' + zoneName(t) + ')',
    };
  };
  const stringer = (name, build) =>
    def(DP, name, named(name, function () {
      if (S.tz === null) return nat[name].call(this);
      const p = parts(this);
      return p === null ? 'Invalid Date' : build(p);
    }));
  stringer('toString', (p) => p.date + ' ' + p.time);
  stringer('toDateString', (p) => p.date);
  stringer('toTimeString', (p) => p.time);
  for (const name of ['toLocaleString', 'toLocaleDateString', 'toLocaleTimeString']) {
    def(DP, name, named(name, function (l, o) {
      return nat[name].call(this, dl(l), withTz(o));
    }));
  }

  // Strings without a zone designator are local time; the engine read them in the system zone,
  // so read the wall clock back from that and place it in the target zone. ISO date-only forms
  // are UTC by spec and left alone.
  const ISO_DATE_ONLY = /^\s*[+-]?\d{4,6}(?:-\d\d(?:-\d\d)?)?\s*$/;
  const HAS_ZONE = /(?:\d|\s)(?:Z|GMT|UTC?|[ECMP][SD]T)(?![a-z])|\d:\d{2}(?::\d{2}(?:\.\d+)?)?\s*[+-]\d{2}:?\d{2}/i;
  const parseString = (s) => {
    const v = nativeParse.call(NativeDate, s);
    if (v !== v || S.tz === null || ISO_DATE_ONLY.test(s) || HAS_ZONE.test(s)) return v;
    const sys = new NativeDate(v);
    return toUtc(utcOf(
      nat.getFullYear.call(sys), nat.getMonth.call(sys), nat.getDate.call(sys),
      nat.getHours.call(sys), nat.getMinutes.call(sys), nat.getSeconds.call(sys), nat.getMilliseconds.call(sys),
    ));
  };
  def(NativeDate, 'parse', named('parse', function (s) { return parseString(String(s)); }));
  const NumberCtor = Number;
  const DateProxy = new Proxy(NativeDate, {
    construct(t, args, nt) {
      if (S.tz !== null && args.length > 0) {
        if (args.length === 1) {
          if (typeof args[0] === 'string') return Reflect.construct(t, [parseString(args[0])], nt);
        } else {
          const n = Array.prototype.map.call(args, NumberCtor);
          let y = n[0];
          if (y === y) {
            const yi = Math.trunc(y);
            if (yi >= 0 && yi <= 99) y = 1900 + yi;
          }
          const w = utcOf(y, n[1], n.length > 2 ? n[2] : 1, n.length > 3 ? n[3] : 0,
            n.length > 4 ? n[4] : 0, n.length > 5 ? n[5] : 0, n.length > 6 ? n[6] : 0);
          return Reflect.construct(t, [toUtc(w)], nt);
        }
      }
      return Reflect.construct(t, args, nt);
    },
    apply: (t) => DP.toString.call(new t(t.now())),
  });
  def(G, 'Date', DateProxy);

  // ---- navigator.language(s) -----------------------------------------------------------
  try {
    const NavProto = Object.getPrototypeOf(G.navigator);
    const origLang = Object.getOwnPropertyDescriptor(NavProto, 'language');
    const origLangs = Object.getOwnPropertyDescriptor(NavProto, 'languages');
    let langs = null;
    let langsFor = null;
    Object.defineProperty(NavProto, 'language', {
      configurable: true, enumerable: true,
      get: named('get language', function () { return S.locale !== null ? S.locale : origLang.get.call(this); }),
    });
    Object.defineProperty(NavProto, 'languages', {
      configurable: true, enumerable: true,
      get: named('get languages', function () {
        if (S.locale === null) return origLangs.get.call(this);
        if (langsFor !== S.locale) {
          langsFor = S.locale;
          langs = Object.freeze([S.locale]);
        }
        return langs;
      }),
    });
  } catch (_) { /* navigator is not patchable here */ }

  def(G, REG, {
    set(locale, tz) {
      if (locale !== null) {
        try {
          S.locale = NI.getCanonicalLocales(locale)[0] || locale;
        } catch (_) { /* malformed tag: keep the previous value */ }
      }
      if (tz !== null) {
        try {
          new NativeDTF('en-US', { timeZone: tz });
          S.tz = tz;
        } catch (_) { /* unknown zone: keep the previous value */ }
      }
    },
  });
  G[REG].set(cfgLocale, cfgTz);
})();
