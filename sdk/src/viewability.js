// MRC viewability: 50% of a standard ad or 30% of a large ad (>= 242,500 px²) for 1,000 ms.

import {
  LARGE_AD_AREA_PX,
  LARGE_AD_MIN_RATIO,
  MRC_DISPLAY_DURATION_MS,
  STANDARD_MIN_RATIO
} from "./constants.js";

// Exact MRC display thresholds:
// area >= 242,500 px² (e.g. 970×250 = 242,500) -> 0.30 for 1,000 ms
// area <  242,500 px² (e.g. 300×600 = 180,000) -> 0.50 for 1,000 ms
export function minVisibleRatioForArea(widthPx, heightPx) {
  const area = Math.max(0, Number(widthPx) || 0) * Math.max(0, Number(heightPx) || 0);
  return area >= LARGE_AD_AREA_PX ? LARGE_AD_MIN_RATIO : STANDARD_MIN_RATIO;
}

/// The threshold for a rendered box; kept as the name the tracker uses internally.
export function viewabilityThreshold(width, height) {
  return minVisibleRatioForArea(width, height);
}

export function observeViewability(element, options) {
  const opts = options || {};
  const win = opts.win || globalThis;
  const doc = opts.doc || (win && win.document) || globalThis.document;
  const Observer = opts.IntersectionObserverCtor || (win && win.IntersectionObserver);
  const later = opts.setTimeoutFn || ((fn, ms) => setTimeout(fn, ms));
  const cancel = opts.clearTimeoutFn || ((handle) => clearTimeout(handle));
  const id = opts.impressionId;

  let rect = { width: 0, height: 0 };
  try {
    rect = element && element.getBoundingClientRect ? element.getBoundingClientRect() : rect;
  } catch (error) {
    rect = { width: 0, height: 0 };
  }
  const threshold = viewabilityThreshold(rect.width || 0, rect.height || 0);

  let timer = null;
  let inView = false;
  let done = false;
  let observer = null;

  const visible = () => !doc || doc.visibilityState === undefined || doc.visibilityState === "visible";

  const stopTimer = () => {
    if (timer !== null) {
      cancel(timer);
      timer = null;
    }
  };

  const leave = () => {
    if (inView && typeof opts.onLeaveView === "function") {
      opts.onLeaveView(id);
    }
    inView = false;
    stopTimer();
  };

  const arm = () => {
    if (timer === null && !done) {
      timer = later(() => {
        timer = null;
        if (!done) {
          done = true;
          if (typeof opts.onViewable === "function") {
            opts.onViewable(id);
          }
          stop();
        }
      }, MRC_DISPLAY_DURATION_MS);
    }
  };

  const onIntersection = (entries) => {
    const entry = Array.isArray(entries) ? entries[entries.length - 1] : entries;
    if (!entry) {
      return;
    }
    const meets = (Number.isFinite(entry.intersectionRatio) ? entry.intersectionRatio : 0) >= threshold && visible();
    if (meets && !inView) {
      inView = true;
      if (typeof opts.onEnterView === "function") {
        opts.onEnterView(id);
      }
      arm();
    } else if (!meets && inView) {
      leave();
    }
  };

  const onVisibility = () => {
    if (!visible()) {
      leave();
    }
  };

  const onHide = () => leave();

  if (doc && doc.addEventListener) {
    doc.addEventListener("visibilitychange", onVisibility);
    doc.addEventListener("pagehide", onHide);
  }
  if (win && win.addEventListener) {
    win.addEventListener("pagehide", onHide);
  }
  if (typeof Observer === "function") {
    observer = new Observer(onIntersection, { threshold: [threshold] });
    if (element && observer.observe) {
      observer.observe(element);
    }
  }

  function stop() {
    done = true;
    stopTimer();
    if (observer && observer.disconnect) {
      observer.disconnect();
    }
    if (doc && doc.removeEventListener) {
      doc.removeEventListener("visibilitychange", onVisibility);
      doc.removeEventListener("pagehide", onHide);
    }
    if (win && win.removeEventListener) {
      win.removeEventListener("pagehide", onHide);
    }
  }

  return stop;
}
