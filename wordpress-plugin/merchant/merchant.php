<?php
/**
 * Plugin Name:       Merchant On-Site Merchandising
 * Description:       Drop-in banner and product carousel placements powered by your static Cloudflare R2 CDN, with optional WooCommerce order attribution.
 * Version:           0.1.0
 * Requires at least: 6.2
 * Requires PHP:      8.0
 * License:           MIT
 */

declare(strict_types=1);

if (!defined('ABSPATH')) {
    exit;
}

const MERCHANT_OPTION_KEY = 'merchant_settings';

/**
 * Returns normalized plugin settings with safe defaults.
 *
 * @return array{shop_id:int,cdn_base_url:string,collector_url:string,api_base_url:string,order_hmac_secret:string}
 */
function merchant_get_settings(): array {
    $raw = get_option(MERCHANT_OPTION_KEY, array());
    if (!is_array($raw)) {
        $raw = array();
    }

    return array(
        'shop_id'           => isset($raw['shop_id']) ? max(0, (int) $raw['shop_id']) : 0,
        'cdn_base_url'      => isset($raw['cdn_base_url']) ? merchant_clean_https_url((string) $raw['cdn_base_url']) : '',
        'collector_url'     => isset($raw['collector_url']) ? merchant_clean_https_url((string) $raw['collector_url']) : '',
        'api_base_url'      => isset($raw['api_base_url']) ? merchant_clean_https_url((string) $raw['api_base_url']) : '',
        'order_hmac_secret' => isset($raw['order_hmac_secret']) ? trim((string) $raw['order_hmac_secret']) : '',
    );
}

/**
 * Accepts only https:// origins/URLs and strips trailing slashes.
 */
function merchant_clean_https_url(string $url): string {
    $trimmed = rtrim(trim($url), '/');
    if ($trimmed === '' || stripos($trimmed, 'https://') !== 0) {
        return '';
    }
    $clean = esc_url_raw($trimmed, array('https'));
    return is_string($clean) ? rtrim($clean, '/') : '';
}

/**
 * PCI DSS v4.0: never render placements on checkout or payment pages.
 */
function merchant_is_payment_page(): bool {
    if (function_exists('is_checkout') && is_checkout()) {
        return true;
    }
    if (function_exists('is_wc_endpoint_url') && is_wc_endpoint_url('order-pay')) {
        return true;
    }
    $uri = isset($_SERVER['REQUEST_URI']) ? strtolower((string) $_SERVER['REQUEST_URI']) : '';
    foreach (array('/checkout', '/payment', '/platba', '/pokladna', '/objednavka') as $segment) {
        if ($uri !== '' && strpos($uri, $segment) !== false) {
            return true;
        }
    }
    return false;
}

/**
 * Renders one placement container (`[sc_banner]` shortcode and Gutenberg block).
 */
function merchant_render_banner(array $attrs): string {
    if (merchant_is_payment_page()) {
        return '';
    }

    $slot   = isset($attrs['slot']) ? trim((string) $attrs['slot']) : '';
    $aspect = isset($attrs['aspect']) ? trim((string) $attrs['aspect']) : '';

    if ($slot === '' || !preg_match('/^[a-zA-Z0-9._-]{1,64}$/', $slot)) {
        return '';
    }

    $style = 'width:100%';
    if ($aspect !== '' && preg_match('/^([1-9][0-9]{0,2}):([1-9][0-9]{0,2})$/', $aspect, $matches)) {
        $style = sprintf('aspect-ratio:%d / %d;width:100%%', (int) $matches[1], (int) $matches[2]);
    }

    $attr_name = ctype_digit($slot) ? 'data-sc-placement' : 'data-sc-preset';

    return sprintf(
        '<div %s="%s" style="%s"></div>',
        $attr_name,
        esc_attr($slot),
        esc_attr($style)
    );
}

/**
 * Shortcode: [sc_banner slot="banner-long" aspect="21:9"]
 */
function merchant_shortcode(array $atts = array()): string {
    $parsed = shortcode_atts(
        array(
            'slot'   => '',
            'aspect' => '21:9',
        ),
        $atts,
        'sc_banner'
    );
    return merchant_render_banner($parsed);
}
add_shortcode('sc_banner', 'merchant_shortcode');

/**
 * Registers the vanilla Gutenberg block (`merchant/banner`) with server-side rendering.
 */
function merchant_register_block(): void {
    if (!function_exists('register_block_type')) {
        return;
    }

    wp_register_script(
        'merchant-banner-block',
        plugins_url('block.js', __FILE__),
        array('wp-blocks', 'wp-element', 'wp-block-editor', 'wp-components'),
        '0.1.0',
        true
    );

    register_block_type(
        'merchant/banner',
        array(
            'api_version'     => 2,
            'editor_script'   => 'merchant-banner-block',
            'render_callback' => 'merchant_render_banner',
            'attributes'      => array(
                'slot'   => array(
                    'type'    => 'string',
                    'default' => 'banner-long',
                ),
                'aspect' => array(
                    'type'    => 'string',
                    'default' => '21:9',
                ),
            ),
        )
    );
}
add_action('init', 'merchant_register_block');

/**
 * Injects the compact `#sc-boot` JSON and async `sc.js` loader into `wp_footer`.
 */
function merchant_inject_footer(): void {
    if (is_admin() || is_feed() || wp_doing_ajax() || (defined('REST_REQUEST') && REST_REQUEST)) {
        return;
    }
    if (merchant_is_payment_page()) {
        return;
    }

    $settings = merchant_get_settings();
    if ($settings['shop_id'] <= 0 || $settings['cdn_base_url'] === '') {
        return;
    }

    $shop_id = $settings['shop_id'];
    $cdn     = $settings['cdn_base_url'];
    $boot    = array(
        'schema'      => 3,
        'shop_id'     => $shop_id,
        'cdn'         => $cdn,
        'setup_url'   => sprintf('%s/s/%d.json', $cdn, $shop_id),
        'version_url' => sprintf('%s/v/%d.json', $cdn, $shop_id),
    );
    if ($settings['collector_url'] !== '') {
        $boot['collector'] = $settings['collector_url'];
    }

    $json = wp_json_encode($boot, JSON_HEX_TAG | JSON_HEX_AMP | JSON_HEX_APOS | JSON_HEX_QUOT);
    if (!is_string($json) || $json === '') {
        return;
    }

    printf(
        "\n<script type=\"application/json\" id=\"sc-boot\">%s</script>\n<script async src=\"%s/sc.js\"></script>\n",
        $json,
        esc_url($cdn)
    );
}
add_action('wp_footer', 'merchant_inject_footer', 20);

/**
 * Minor-unit decimal places for ISO-4217 currencies (no floats for money).
 */
function merchant_currency_decimals(string $currency): int {
    $code = strtoupper(trim($currency));
    if (in_array($code, array('JPY', 'KRW', 'VND', 'HUF', 'ISK', 'CLP'), true)) {
        return 0;
    }
    if (in_array($code, array('BHD', 'IQD', 'JOD', 'KWD', 'LYD', 'OMR', 'TND'), true)) {
        return 3;
    }
    return 2;
}

/**
 * Converts a decimal price string (e.g. "2499.00") to integer minor units without float math.
 */
function merchant_decimal_to_minor(string $amount, int $decimals): int {
    $trimmed = trim($amount);
    if (!preg_match('/^-?([0-9]+)(?:\.([0-9]+))?$/', $trimmed, $m)) {
        return 0;
    }
    $whole = (int) $m[1];
    $frac  = isset($m[2]) ? substr(str_pad($m[2], $decimals, '0'), 0, $decimals) : str_repeat('0', $decimals);
    $scale = (int) pow(10, $decimals);
    $minor = ($whole * $scale) + ($decimals > 0 ? (int) $frac : 0);
    return str_starts_with($trimmed, '-') ? -$minor : $minor;
}

/**
 * Optional WooCommerce server-to-server order attribution (`POST /v1/orders`).
 * Sends only order code, integer minor-unit revenue, currency and product SKUs — zero customer PII.
 */
function merchant_report_wc_order(int $order_id): void {
    if (!function_exists('wc_get_order')) {
        return;
    }
    $settings = merchant_get_settings();
    if ($settings['shop_id'] <= 0 || $settings['api_base_url'] === '' || $settings['order_hmac_secret'] === '') {
        return;
    }

    $order = wc_get_order($order_id);
    if (!$order || $order->get_meta('_merchant_reported') === '1') {
        return;
    }

    $currency = strtoupper(trim((string) $order->get_currency()));
    $decimals = merchant_currency_decimals($currency);
    $items    = array();
    foreach ($order->get_items() as $item) {
        if (count($items) >= 100) {
            break;
        }
        $product    = method_exists($item, 'get_product') ? $item->get_product() : null;
        $product_id = ($product && method_exists($product, 'get_sku') && $product->get_sku() !== '')
            ? (string) $product->get_sku()
            : (string) $item->get_product_id();
        $items[] = array('product_id' => substr(trim($product_id), 0, 64));
    }

    $payload = array(
        'shop_id'       => $settings['shop_id'],
        'external_id'   => substr((string) $order->get_order_number(), 0, 128),
        'revenue_minor' => merchant_decimal_to_minor((string) $order->get_total(), $decimals),
        'currency'      => $currency,
        'items'         => $items,
    );

    $body = wp_json_encode($payload);
    if (!is_string($body) || $body === '') {
        return;
    }

    $signature = hash_hmac('sha256', $body, $settings['order_hmac_secret']);

    wp_remote_post(
        $settings['api_base_url'] . '/v1/orders',
        array(
            'timeout'  => 3,
            'blocking' => false,
            'headers'  => array(
                'Content-Type'   => 'application/json',
                'X-SC-Signature' => $signature,
            ),
            'body'     => $body,
        )
    );

    $order->update_meta_data('_merchant_reported', '1');
    $order->save_meta_data();
}
add_action('woocommerce_order_status_processing', 'merchant_report_wc_order', 20, 1);
add_action('woocommerce_order_status_completed', 'merchant_report_wc_order', 20, 1);

/**
 * Admin settings page (`Settings -> Merchant`).
 */
function merchant_register_settings(): void {
    register_setting(
        'merchant_settings_group',
        MERCHANT_OPTION_KEY,
        array(
            'type'              => 'array',
            'sanitize_callback' => 'merchant_sanitize_settings',
        )
    );
}
add_action('admin_init', 'merchant_register_settings');

function merchant_sanitize_settings($input): array {
    $current = merchant_get_settings();
    if (!is_array($input)) {
        return $current;
    }
    $new_secret = isset($input['order_hmac_secret']) ? trim((string) $input['order_hmac_secret']) : '';

    return array(
        'shop_id'           => isset($input['shop_id']) ? max(0, (int) $input['shop_id']) : 0,
        'cdn_base_url'      => isset($input['cdn_base_url']) ? merchant_clean_https_url((string) $input['cdn_base_url']) : '',
        'collector_url'     => isset($input['collector_url']) ? merchant_clean_https_url((string) $input['collector_url']) : '',
        'api_base_url'      => isset($input['api_base_url']) ? merchant_clean_https_url((string) $input['api_base_url']) : '',
        'order_hmac_secret' => $new_secret !== '' ? $new_secret : $current['order_hmac_secret'],
    );
}

function merchant_add_admin_menu(): void {
    add_options_page(
        'Merchant',
        'Merchant',
        'manage_options',
        'merchant',
        'merchant_render_settings_page'
    );
}
add_action('admin_menu', 'merchant_add_admin_menu');

function merchant_render_settings_page(): void {
    if (!current_user_can('manage_options')) {
        return;
    }
    $s          = merchant_get_settings();
    $has_secret = $s['order_hmac_secret'] !== '';
    ?>
    <div class="wrap">
        <h1>Merchant Settings</h1>
        <p>Connect your WordPress or WooCommerce site to your Merchant CDN. Add placements with the <strong>Merchant Banner</strong> block or <code>[sc_banner slot="banner-long" aspect="21:9"]</code>.</p>
        <form method="post" action="options.php">
            <?php settings_fields('merchant_settings_group'); ?>
            <table class="form-table" role="presentation">
                <tr>
                    <th scope="row"><label for="sc_shop_id">Shop ID</label></th>
                    <td><input id="sc_shop_id" name="<?php echo esc_attr(MERCHANT_OPTION_KEY); ?>[shop_id]" type="number" min="1" value="<?php echo $s['shop_id'] > 0 ? esc_attr((string) $s['shop_id']) : ''; ?>" class="regular-text" required></td>
                </tr>
                <tr>
                    <th scope="row"><label for="sc_cdn_base_url">CDN Base URL (https://)</label></th>
                    <td><input id="sc_cdn_base_url" name="<?php echo esc_attr(MERCHANT_OPTION_KEY); ?>[cdn_base_url]" type="url" value="<?php echo esc_attr($s['cdn_base_url']); ?>" placeholder="https://cdn.merchant.example.eu" class="regular-text" required></td>
                </tr>
                <tr>
                    <th scope="row"><label for="sc_collector_url">Collector URL (https://)</label></th>
                    <td><input id="sc_collector_url" name="<?php echo esc_attr(MERCHANT_OPTION_KEY); ?>[collector_url]" type="url" value="<?php echo esc_attr($s['collector_url']); ?>" placeholder="https://collector.merchant.example.eu/v1/e" class="regular-text"></td>
                </tr>
                <tr>
                    <th scope="row"><label for="sc_api_base_url">API Base URL (WooCommerce orders, optional)</label></th>
                    <td><input id="sc_api_base_url" name="<?php echo esc_attr(MERCHANT_OPTION_KEY); ?>[api_base_url]" type="url" value="<?php echo esc_attr($s['api_base_url']); ?>" placeholder="https://app.merchant.example.eu" class="regular-text"></td>
                </tr>
                <tr>
                    <th scope="row"><label for="sc_order_hmac_secret">Order Webhook HMAC Secret (optional)</label></th>
                    <td>
                        <input id="sc_order_hmac_secret" name="<?php echo esc_attr(MERCHANT_OPTION_KEY); ?>[order_hmac_secret]" type="password" value="" autocomplete="new-password" placeholder="<?php echo $has_secret ? 'Saved (leave blank to keep)' : 'Paste HMAC key from dashboard'; ?>" class="regular-text">
                    </td>
                </tr>
            </table>
            <?php submit_button(); ?>
        </form>
    </div>
    <?php
}
