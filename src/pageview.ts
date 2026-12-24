import { renderPage, type DocumentInfo } from "./api";
import { clamp, GAP, pageBox, renderSize } from "./zoom";

/**
 * How far outside the viewport a page is still worth having ready. This is the
 * read-ahead: pages just past the edge decode while the reader is still looking
 * at the current one. Sized to reach into the neighbouring page at the zoom
 * levels people actually read at, without holding half the book in memory when
 * zoomed far out.
 */
const OVERSCAN = "1200px 0px";

/** Concurrent renders. The backend serialises decoding anyway; this just keeps
 * the queue from running far ahead of where the reader actually is. */
const MAX_IN_FLIGHT = 3;

/** Coalesce backend re-renders during continuous pinch / wheel zoom gestures. */
const ZOOM_RENDER_DEBOUNCE_MS = 90;

export interface PageViewHooks {
  onCurrentChange(index: number): void;
  onBusyChange(busy: boolean): void;
  onError(error: unknown): void;
}

/** Zoom origin in viewport (client) coordinates. */
export interface ZoomAnchor {
  x: number;
  y: number;
}

interface Sheet {
  el: HTMLElement;
  img: HTMLImageElement;
}

interface AnchorSnapshot {
  el: HTMLElement;
  fracX: number;
  fracY: number;
  clientX: number;
  clientY: number;
}

/**
 * The scrolling page list.
 *
 * Every page gets a correctly-sized box up front, so the scrollbar is honest
 * from the moment a document opens, but only the pages near the viewport hold
 * an image. A thousand-page book therefore costs a thousand empty divs rather
 * than a thousand decoded scans.
 */
export class PageView {
  private info: DocumentInfo | null = null;
  private sheets: Sheet[] = [];
  private scale = Number.NaN;
  private current = 0;
  // Scroll offsets may be rounded to whole CSS pixels. Carry the remainder
  // forward so hundreds of tiny gesture updates do not accumulate anchor drift.
  private zoomScroll = { left: 0, top: 0, remainderX: 0, remainderY: 0 };

  private readonly visible = new Set<number>();
  private readonly rendered = new Map<number, { url: string; width: number; height: number }>();
  /** Maps page index to its active render request ID so stale completions cannot clear newer work. */
  private readonly inFlight = new Map<number, number>();
  private queue: number[] = [];

  private nextRequestId = 0;
  private renderTimer: number | undefined;
  private observer: IntersectionObserver;
  private scrollFrame = 0;
  /** Pages are only watched once they have a real size — see `setScale`. */
  private watching = false;

  constructor(
    private readonly stage: HTMLElement,
    private readonly docEl: HTMLElement,
    private readonly hooks: PageViewHooks,
  ) {
    this.observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          const index = Number((entry.target as HTMLElement).dataset.page);
          if (entry.isIntersecting) this.visible.add(index);
          else this.visible.delete(index);
        }
        this.reconcile();
        this.updateCurrent();
      },
      { root: this.stage, rootMargin: OVERSCAN },
    );

    this.stage.addEventListener(
      "scroll",
      () => {
        if (this.scrollFrame) return;
        this.scrollFrame = requestAnimationFrame(() => {
          this.scrollFrame = 0;
          this.updateCurrent();
        });
      },
      { passive: true },
    );
  }

  get pageCount() {
    return this.info?.pages.length ?? 0;
  }

  get currentPage() {
    return this.current;
  }

  /** Replace the document. Caller follows with `setScale`. */
  setDocument(info: DocumentInfo) {
    window.clearTimeout(this.renderTimer);
    this.renderTimer = undefined;
    for (const index of [...this.rendered.keys()]) this.release(index);
    this.observer.disconnect();
    // disconnect() stops observation but leaves queued entries for the old sheets.
    this.observer.takeRecords();
    this.visible.clear();
    this.inFlight.clear();
    this.hooks.onBusyChange(false);
    this.queue = [];
    this.current = 0;
    this.info = info;
    // Forces the next setScale to count as a change and lay everything out.
    this.scale = Number.NaN;
    this.zoomScroll = { left: 0, top: 0, remainderX: 0, remainderY: 0 };

    this.sheets = info.pages.map((_, index) => {
      const el = document.createElement("figure");
      el.className = "sheet";
      el.dataset.page = String(index);
      const img = document.createElement("img");
      img.alt = "";
      img.draggable = false;
      el.append(img);
      return { el, img };
    });

    this.docEl.replaceChildren(...this.sheets.map((sheet) => sheet.el));
    this.watching = false;
    this.stage.scrollLeft = 0;
    this.stage.scrollTop = 0;
  }

  /** Resize pages around a client point, defaulting to the viewing area's centre. */
  setScale(scale: number, point?: ZoomAnchor, debounce = false) {
    const changed = scale !== this.scale;
    this.scale = scale;
    if (!this.info) return;

    const anchor = this.captureAnchor(point);
    this.layoutSheets(scale);
    if (anchor) this.restoreAnchor(anchor);

    if (!this.watching) {
      // First layout: start watching now that every page has a real box, so the
      // observer reports the handful of pages actually on screen rather than
      // the whole document stacked at zero height.
      this.watching = true;
      for (const { el } of this.sheets) this.observer.observe(el);
      return;
    }

    if (changed) this.scheduleRerender(debounce);
  }

  scrollToPage(index: number) {
    const target = clamp(index, 0, this.pageCount - 1);
    if (!this.sheets[target]) return;
    this.stage.scrollTo({ top: this.topOf(target) - GAP });
    // Reflect the jump immediately rather than waiting for the scroll handler.
    this.setCurrent(target);
  }

  // ── Layout & zoom anchoring ───────────────────────────────────────────────

  private findSheetAt(clientY: number): Sheet {
    // Find the page under the anchor, independently of the current-page indicator.
    // In a gap, use the following page's edge; gap/padding pixels do not scale.
    let lo = 0;
    let hi = this.sheets.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (this.sheets[mid]!.el.getBoundingClientRect().bottom < clientY) lo = mid + 1;
      else hi = mid;
    }
    return this.sheets[lo]!;
  }

  private captureAnchor(point?: ZoomAnchor): AnchorSnapshot | null {
    if (this.sheets.length === 0) return null;

    const stage = this.stage.getBoundingClientRect();
    const origin = point ?? {
      x: stage.left + this.stage.clientLeft + this.stage.clientWidth / 2,
      y: stage.top + this.stage.clientTop + this.stage.clientHeight / 2,
    };

    const sheet = this.findSheetAt(origin.y);
    const before = sheet.el.getBoundingClientRect();
    if (before.width <= 0 || before.height <= 0) return null;

    const remainderX =
      this.stage.scrollLeft === this.zoomScroll.left ? this.zoomScroll.remainderX : 0;
    const remainderY =
      this.stage.scrollTop === this.zoomScroll.top ? this.zoomScroll.remainderY : 0;
    const left = before.left - remainderX;
    const top = before.top - remainderY;
    const fracX = clamp((origin.x - left) / before.width, 0, 1);
    const fracY = clamp((origin.y - top) / before.height, 0, 1);

    return {
      el: sheet.el,
      fracX,
      fracY,
      clientX: left + fracX * before.width,
      clientY: top + fracY * before.height,
    };
  }

  private layoutSheets(scale: number) {
    if (!this.info) return;
    this.info.pages.forEach((page, index) => {
      const sheet = this.sheets[index];
      if (!sheet) return;
      const box = pageBox(page, scale);
      sheet.el.style.width = `${box.width}px`;
      sheet.el.style.height = `${box.height}px`;
    });
  }

  private restoreAnchor(anchor: AnchorSnapshot) {
    const after = anchor.el.getBoundingClientRect();
    // The browser clamps these offsets at the document edges. Measure after
    // layout so centring and fixed page gaps are included in the correction.
    const targetLeft =
      this.stage.scrollLeft + after.left + anchor.fracX * after.width - anchor.clientX;
    const targetTop =
      this.stage.scrollTop + after.top + anchor.fracY * after.height - anchor.clientY;
    this.stage.scrollLeft = targetLeft;
    this.stage.scrollTop = targetTop;
    this.zoomScroll.left = this.stage.scrollLeft;
    this.zoomScroll.top = this.stage.scrollTop;
    // A clamped anchor must not create "zoom debt" when direction reverses.
    this.zoomScroll.remainderX =
      targetLeft >= 0 && targetLeft <= this.stage.scrollWidth - this.stage.clientWidth
        ? targetLeft - this.stage.scrollLeft
        : 0;
    this.zoomScroll.remainderY =
      targetTop >= 0 && targetTop <= this.stage.scrollHeight - this.stage.clientHeight
        ? targetTop - this.stage.scrollTop
        : 0;
  }

  private scheduleRerender(debounce: boolean) {
    // Existing images stay on screen, stretched, until their replacement
    // arrives — re-rendering should never flash the page white.
    window.clearTimeout(this.renderTimer);
    this.renderTimer = undefined;
    if (debounce) {
      this.renderTimer = window.setTimeout(() => {
        this.renderTimer = undefined;
        this.reconcile();
      }, ZOOM_RENDER_DEBOUNCE_MS);
    } else {
      this.reconcile();
    }
  }

  // ── Rendering ─────────────────────────────────────────────────────────────

  private reconcile() {
    for (const index of [...this.rendered.keys()]) {
      if (!this.visible.has(index)) this.release(index);
    }

    this.queue = [...this.visible]
      .filter((index) => this.needsRender(index) && !this.inFlight.has(index))
      .sort((a, b) => Math.abs(a - this.current) - Math.abs(b - this.current));

    this.pump();
  }

  private pump() {
    // Observer callbacks and completed requests can also drain the queue.
    if (this.renderTimer !== undefined) return;
    while (this.inFlight.size < MAX_IN_FLIGHT && this.queue.length > 0) {
      const index = this.queue.shift()!;
      if (!this.visible.has(index) || !this.needsRender(index) || this.inFlight.has(index)) {
        continue;
      }
      void this.render(index);
    }
  }

  private targetRenderSize(index: number) {
    const page = this.info?.pages[index];
    if (!page) return null;
    const box = pageBox(page, this.scale);
    return renderSize(page, box.width, window.devicePixelRatio || 1);
  }

  private needsRender(
    index: number,
    entry: { width: number; height: number } | undefined = this.rendered.get(index),
  ) {
    const wanted = this.targetRenderSize(index);
    if (!wanted) return false;
    return !entry || entry.width !== wanted.width || entry.height !== wanted.height;
  }

  private async render(index: number) {
    const info = this.info;
    const size = this.targetRenderSize(index);
    if (!info || !size) return;

    const docId = info.id;
    const requestId = ++this.nextRequestId;
    this.inFlight.set(index, requestId);
    this.hooks.onBusyChange(true);

    try {
      const blob = await renderPage(docId, index, size.width, size.height);
      if (!blob || docId !== this.info?.id || !this.visible.has(index)) return;
      // The reader may have zoomed back to the image already on screen.
      if (!this.needsRender(index)) return;

      const url = URL.createObjectURL(blob);
      const previous = this.rendered.get(index);
      this.rendered.set(index, { url, width: size.width, height: size.height });

      const sheet = this.sheets[index];
      if (sheet) sheet.img.src = url;
      if (previous) URL.revokeObjectURL(previous.url);
    } catch (error) {
      if (docId === this.info?.id && !this.needsRender(index, size)) {
        this.hooks.onError(error);
      }
    } finally {
      if (this.inFlight.get(index) === requestId) {
        this.inFlight.delete(index);
      }
      if (docId === this.info?.id) {
        this.hooks.onBusyChange(this.inFlight.size > 0);
        // Requeue if scale changed while this render was in flight, without
        // automatically retrying failures at the same size.
        if (this.renderTimer === undefined && this.visible.has(index) && this.needsRender(index, size)) {
          this.reconcile();
        } else {
          this.pump();
        }
      }
    }
  }

  /** Drop a page's image once it is well clear of the viewport. */
  private release(index: number) {
    const entry = this.rendered.get(index);
    if (!entry) return;
    this.rendered.delete(index);
    URL.revokeObjectURL(entry.url);
    this.sheets[index]?.img.removeAttribute("src");
  }

  // ── Position ──────────────────────────────────────────────────────────────

  /** A sheet's offset within the scrollable content. */
  private topOf(index: number) {
    const sheet = this.sheets[index];
    if (!sheet) return 0;
    return (
      sheet.el.getBoundingClientRect().top -
      this.stage.getBoundingClientRect().top +
      this.stage.scrollTop
    );
  }

  /** The current page is whichever fills most of the viewport. */
  private updateCurrent() {
    const stage = this.stage.getBoundingClientRect();
    let best = this.current;
    let bestOverlap = -Infinity;

    for (const index of this.visible) {
      const rect = this.sheets[index]?.el.getBoundingClientRect();
      if (!rect) continue;
      const overlap = Math.min(rect.bottom, stage.bottom) - Math.max(rect.top, stage.top);
      if (overlap > bestOverlap) {
        bestOverlap = overlap;
        best = index;
      }
    }

    this.setCurrent(best);
  }

  private setCurrent(index: number) {
    if (index === this.current) return;
    this.current = index;
    this.hooks.onCurrentChange(index);
  }
}
