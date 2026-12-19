# Merchant WordPress & WooCommerce Plugin

Zero-code integration for WordPress and WooCommerce sites. The plugin never runs an ad server in PHP: it injects `#sc-boot` + `sc.js` pointing at your static Cloudflare R2 CDN and renders CLS-safe placeholder blocks.

## Features

- **Automatic loader injection (`wp_footer`):** Outputs `#sc-boot` JSON (strictly escaped) and `<script async src="{CDN}/sc.js">`, automatically skipped on admin, REST/AJAX, and checkout/payment pages (PCI DSS v4.0).
- **Gutenberg Block (`Merchant Banner`):** Drag and drop in the WordPress Block Editor; configure a human-readable slot name (e.g. `banner-long`, `banner-short`) and aspect ratio (`21:9`, `8:1`, `1:1`, `1:2`, `16:9`) for `0.00` CLS.
- **Shortcode:** `[sc_banner slot="banner-long" aspect="21:9"]` for classic themes, Elementor, Divi, or WooCommerce hooks.
- **Optional WooCommerce verified order attribution:** When `API Base URL` and `Order Webhook HMAC Secret` are configured, completed/processing WooCommerce orders send a non-blocking, HMAC-SHA256 signed `POST /v1/orders` (`X-SC-Signature`) carrying only order number, integer minor-unit total, ISO-4217 currency, and SKU IDs (zero customer PII).

## Package & Install

```sh
cd wordpress-plugin
zip -r merchant.zip merchant/
```

Upload `merchant.zip` in **WordPress Admin → Plugins → Add New → Upload Plugin**, activate it, and configure your **Shop ID** and **CDN Base URL** under **Settings → Merchant**.
