// `hero_carousel`: reserved aspect ratio (CLS 0.00), visible pause control, keyboard and
// swipe navigation, prefers-reduced-motion respected.

import { el, isSafeHref, isSafeImageUrl, pickResponsiveImage } from "./safe-dom.js";
import { decorateClickHref } from "../traffic.js";

const ratio = (v, f) => String(v || f).replace(":", " / ");

const copyNodes = (doc, creative) =>
  ["headline", "cta"]
    .filter((k) => typeof creative[k] === "string" && creative[k].length > 0)
    .map((k) => el(doc, "span", { class: "sc-" + k, text: creative[k] }));

export function renderHeroCarousel(options) {
  const opts = options || {};
  const doc = opts.doc;
  const win = opts.win || {};
  const creatives = Array.isArray(opts.creatives) ? opts.creatives : [];
  const aspect = opts.aspect || {};
  const motion = typeof win.matchMedia === "function" ? win.matchMedia("(prefers-reduced-motion: reduce)") : null;
  const reduced = !!(motion && motion.matches);

  const root = el(doc, "div", {
    class: "sc-hero",
    tabindex: "0",
    role: "region",
    "aria-label": "Promoted carousel",
    style: {
      "aspect-ratio": ratio(aspect.d, "21:9"),
      "--sc-aspect-t": ratio(aspect.t, "16:9")
    }
  });

  const track = el(doc, "div", { class: "sc-track" });

  creatives.forEach((creative, index) => {
    const src = pickResponsiveImage(creative.img, opts.slotWidth || win.innerWidth || 1024);
    const href = isSafeHref(creative.href) ? decorateClickHref(creative.href, opts.impressionId, opts.origin) : null;
    const slide = el(doc, href ? "a" : "div", href ? { class: "sc-slide", href, rel: creative.rel } : { class: "sc-slide" }, [
      el(doc, "img", {
        class: "sc-slide-img",
        src: isSafeImageUrl(src) ? src : "",
        alt: typeof creative.alt === "string" && creative.alt.length > 0 ? creative.alt : "Advertisement",
        loading: index === 0 ? "eager" : "lazy",
        fetchpriority: index === 0 ? "high" : undefined,
        decoding: index === 0 ? "sync" : "async"
      })
    ].concat(copyNodes(doc, creative)));
    if (index > 0) {
      slide.setAttribute("hidden", "");
    }
    track.appendChild(slide);
  });
  root.appendChild(track);

  let index = 0;
  let playing = !reduced;
  const pauseButton = el(doc, "button", {
    type: "button",
    class: "sc-pause",
    "aria-pressed": playing ? "false" : "true",
    "aria-label": playing ? "Pause carousel" : "Play carousel",
    text: playing ? "Pause" : "Play"
  });
  root.appendChild(pauseButton);

  const show = (next) => {
    const slides = track.childNodes || [];
    if (slides.length === 0) {
      return;
    }
    const wrapped = ((next % slides.length) + slides.length) % slides.length;
    for (let i = 0; i < slides.length; i += 1) {
      if (i === wrapped) {
        slides[i].removeAttribute("hidden");
      } else {
        slides[i].setAttribute("hidden", "");
      }
    }
    index = wrapped;
    if (typeof opts.onSlideChange === "function") {
      opts.onSlideChange(index);
    }
  };

  const toggle = () => {
    playing = !playing;
    pauseButton.setAttribute("aria-pressed", playing ? "false" : "true");
    pauseButton.setAttribute("aria-label", playing ? "Pause carousel" : "Play carousel");
    pauseButton.textContent = playing ? "Pause" : "Play";
    if (typeof opts.onPause === "function") {
      opts.onPause(!playing);
    }
  };

  pauseButton.addEventListener("click", toggle);
  root.addEventListener("keydown", (event) => {
    const key = event && event.key;
    if (key === "ArrowLeft") {
      show(index - 1);
    } else if (key === "ArrowRight") {
      show(index + 1);
    } else if (key === " " || key === "Spacebar") {
      if (event.preventDefault) {
        event.preventDefault();
      }
      toggle();
    }
  });

  let startX = null;
  root.addEventListener("touchstart", (event) => {
    const touch = event && event.touches && event.touches[0];
    startX = touch ? touch.clientX : null;
  });
  root.addEventListener("touchend", (event) => {
    const touch = event && event.changedTouches && event.changedTouches[0];
    if (startX === null || !touch) {
      return;
    }
    const delta = touch.clientX - startX;
    startX = null;
    if (Math.abs(delta) > 40) {
      show(delta > 0 ? index - 1 : index + 1);
    }
  });

  return { element: root, isPlaying: () => playing, pauseButton, show };
}
