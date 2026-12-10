import type { AriaRole, ByRoleOptions, Frame, FrameLocator, Locator, LocatorFilterOptions, Page } from './types.ts';
import { instrumentApi } from './apiCall.ts';

/** What a frame tree needs from its page. */
export interface FrameHost {
  page(): Page;
  evaluate(script: string): Promise<unknown>;
  /** The page's URL matching (globs as in `page.route`). */
  matchesUrl(url: string, matcher: string | RegExp | ((url: URL) => boolean)): boolean;
}

interface FrameSnapshot {
  parent: number;
  path: number[];
  name: string;
  url: string;
  title: string;
}

/**
 * Lists the frames reachable from the page's script: same-origin frames with their URL and
 * title; a cross-origin frame is listed with its `src` and has no children.
 */
const FRAME_TREE_JS = `(() => {
  const frames = [];
  const walk = (win, parent, path) => {
    let doc;
    try { doc = win.document; } catch (_) { return; }
    if (!doc) return;
    const owners = Array.from(doc.querySelectorAll('iframe, frame'));
    owners.forEach((el, i) => {
      let child = null, url = el.getAttribute('src') || '', title = '';
      try {
        if (el.contentWindow && el.contentWindow.document) {
          child = el.contentWindow;
          url = child.location.href;
          title = child.document.title;
        }
      } catch (_) { child = null; }
      const index = frames.length;
      frames.push({ parent, path: path.concat([i]), name: el.getAttribute('name') || el.id || '', url, title });
      if (child) walk(child, index, path.concat([i]));
    });
  };
  walk(window, -1, []);
  return { url: location.href, title: document.title, frames };
})()`;

const FRAME_OWNERS = 'iframe, frame';

/** What `route`, `unroute` and `frame({ url })` match a URL against, as in Playwright. */
export type UrlMatcher = string | RegExp | ((url: URL) => boolean);

export class FrameImpl implements Frame {
  private snapshot: { url: string; name: string; title: string };
  detached = false;
  childList: FrameImpl[] = [];

  private readonly tree: FrameTree;
  private readonly parent: FrameImpl | null;
  /** `null` for the main frame. */
  private readonly frameLocatorRef: FrameLocator | null;

  constructor(
    tree: FrameTree,
    parent: FrameImpl | null,
    frameLocatorRef: FrameLocator | null,
    snapshot: { url: string; name: string; title: string }
  ) {
    this.tree = tree;
    this.parent = parent;
    this.frameLocatorRef = frameLocatorRef;
    this.snapshot = snapshot;
  }

  update(snapshot: { url: string; name: string; title: string }): void {
    this.snapshot = snapshot;
  }

  page(): Page {
    return this.tree.host.page();
  }

  url(): string {
    return this.snapshot.url;
  }

  name(): string {
    return this.snapshot.name;
  }

  parentFrame(): Frame | null {
    return this.parent;
  }

  childFrames(): Frame[] {
    return [...this.childList];
  }

  isDetached(): boolean {
    return this.detached;
  }

  async title(): Promise<string> {
    if (!this.frameLocatorRef) return this.page().title();
    await this.tree.refresh();
    return this.snapshot.title;
  }

  private scope(): Page | FrameLocator {
    return this.frameLocatorRef ?? this.page();
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    return this.scope().locator(selector, options);
  }

  frameLocator(selector: string): FrameLocator {
    return this.scope().frameLocator(selector);
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    return this.scope().getByRole(role, options);
  }

  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByText(text, options);
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByLabel(text, options);
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByPlaceholder(text, options);
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByAltText(text, options);
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByTitle(text, options);
  }

  getByTestId(testId: string | RegExp): Locator {
    return this.scope().getByTestId(testId);
  }
}

/**
 * The page's frame tree, as Playwright exposes it synchronously (`page.frames()`): a snapshot
 * that every call refreshes in the background, with stable `Frame` objects per position.
 */
export class FrameTree {
  readonly main: FrameImpl;
  private byPath = new Map<string, FrameImpl>();
  private pending: Promise<void> | null = null;

  readonly host: FrameHost;

  constructor(host: FrameHost) {
    this.host = host;
    this.main = new FrameImpl(this, null, null, { url: '', name: '', title: '' });
  }

  /** Frames from the last snapshot, main frame first; starts a new snapshot. */
  frames(): Frame[] {
    void this.refresh().catch(() => {});
    const all: FrameImpl[] = [];
    const visit = (f: FrameImpl) => {
      all.push(f);
      f.childList.forEach(visit);
    };
    visit(this.main);
    return all;
  }

  frame(selector: string | { name?: string; url?: UrlMatcher }): Frame | null {
    const wanted = typeof selector === 'string' ? { name: selector } : selector;
    for (const f of this.frames()) {
      if (wanted.name !== undefined && f.name() !== wanted.name) continue;
      if (wanted.url !== undefined && !this.host.matchesUrl(f.url(), wanted.url)) continue;
      return f;
    }
    return null;
  }

  refresh(): Promise<void> {
    this.pending ??= (async () => {
      try {
        const snap = (await this.host.evaluate(FRAME_TREE_JS)) as {
          url: string;
          title: string;
          frames: FrameSnapshot[];
        };
        this.apply(snap);
      } finally {
        this.pending = null;
      }
    })();
    return this.pending;
  }

  private apply(snap: { url: string; title: string; frames: FrameSnapshot[] }): void {
    this.main.update({ url: snap.url, name: '', title: snap.title });
    const seen = new Set<string>();
    const made: FrameImpl[] = [];
    for (const f of snap.frames) {
      const key = f.path.join('/');
      seen.add(key);
      const parent = f.parent < 0 ? this.main : made[f.parent];
      let frame = this.byPath.get(key);
      if (!frame || frame.parentFrame() !== parent) {
        const owner = parent.frameLocator(FRAME_OWNERS).nth(f.path[f.path.length - 1]);
        frame = new FrameImpl(this, parent, owner, f);
        this.byPath.set(key, frame);
      } else {
        frame.update(f);
      }
      made.push(frame);
    }
    for (const [key, frame] of this.byPath) {
      if (!seen.has(key)) {
        frame.detached = true;
        this.byPath.delete(key);
      }
    }
    for (const f of [this.main, ...made]) f.childList = [];
    snap.frames.forEach((f, i) => {
      const parent = f.parent < 0 ? this.main : made[f.parent];
      parent.childList.push(made[i]);
    });
  }
}

// A test timeout names the call it interrupted (`frame.waitForSelector`…).
instrumentApi(FrameImpl.prototype, 'frame');
