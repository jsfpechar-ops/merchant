// Safe DOM construction. Merchant/sponsor strings become text nodes, never HTML, and links
// must be https or site-relative (no javascript:/data:/protocol-relative).

const PAYMENT = [/\/checkout/i, /\/payment/i, /\/platba/i, /pokladna\/krok-3/i];

export function isSafeHref(href) {
  return typeof href === "string" && (/^https:\/\//i.test(href) || /^\/(?!\/)/.test(href));
}

export function isSafeImageUrl(url) {
  return typeof url === "string" && url.length > 0 && !/^\s*data:/i.test(url) && isSafeHref(url);
}

export function isPaymentStep(pathname, pageType) {
  if (pageType === "payment") {
    return true;
  }
  const path = typeof pathname === "string" ? pathname : "";
  return PAYMENT.some((pattern) => pattern.test(path));
}

export function setStyle(node, styles) {
  if (!node || !styles || typeof styles !== "object") {
    return node;
  }
  const parts = [];
  Object.keys(styles).forEach((name) => {
    const value = styles[name];
    if (value !== undefined && value !== null && value !== "") {
      parts.push(name + ":" + String(value));
    }
  });
  if (parts.length > 0) {
    node.setAttribute("style", parts.join(";"));
  }
  return node;
}

export function el(doc, tag, attrs, children) {
  const node = doc.createElement(tag);
  const spec = attrs || {};
  Object.keys(spec).forEach((name) => {
    const value = spec[name];
    if (value === undefined || value === null || value === false) {
      return;
    }
    if (name === "text") {
      node.appendChild(doc.createTextNode(String(value)));
    } else if (name === "style") {
      setStyle(node, value);
    } else {
      node.setAttribute(name, value === true ? "" : String(value));
    }
  });
  const kids = children || [];
  for (let i = 0; i < kids.length; i += 1) {
    if (kids[i]) {
      node.appendChild(kids[i]);
    }
  }
  return node;
}

/// Selects the best creative image URL for the slot's rendered width (not just window.innerWidth,
/// so tablets, split-screen, foldables and narrow sidebars pick the right crop).
export function pickResponsiveImage(img, slotWidth) {
  const w = Number(slotWidth) || 1024, s = img || {};
  return (w < 480 ? s.m || s.t || s.d : w < 900 ? s.t || s.d || s.m : s.d || s.t || s.m) || "";
}
