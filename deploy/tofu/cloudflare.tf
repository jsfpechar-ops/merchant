# Cloudflare edge (ARCHITECTURE.md §11-§12): Tunnel ingress, DNS, WAF/rate limits and R2 buckets.
#
# The collector, API and decision service are reached only through Cloudflare Tunnel. cloudflared
# on each app node opens outbound connections to Cloudflare, so the origin never accepts public
# HTTP. Hostnames are proxied CNAMEs to the tunnel.

resource "random_id" "tunnel_secret" {
  byte_length = 32
}

resource "cloudflare_zero_trust_tunnel_cloudflared" "edge" {
  account_id    = var.cloudflare_account_id
  name          = "${local.name_prefix}-edge"
  config_src    = "cloudflare"
  tunnel_secret = random_id.tunnel_secret.b64_std
}

# Origins are reached on localhost by cloudflared: containers run with host networking on the
# same app node. Stage 2 runs cloudflared on both app nodes against this one tunnel.
resource "cloudflare_zero_trust_tunnel_cloudflared_config" "edge" {
  account_id = var.cloudflare_account_id
  tunnel_id  = cloudflare_zero_trust_tunnel_cloudflared.edge.id

  config = {
    ingress = [
      {
        hostname = var.public_hostnames.collector
        service  = "http://localhost:8081"
      },
      {
        hostname = var.public_hostnames.api
        service  = "http://localhost:8080"
      },
      {
        hostname = var.public_hostnames.decision
        service  = "http://localhost:8082"
      },
      {
        service = "http_status:404"
      },
    ]
  }
}

resource "cloudflare_dns_record" "public" {
  for_each = {
    collector = var.public_hostnames.collector
    api       = var.public_hostnames.api
    decision  = var.public_hostnames.decision
  }

  zone_id = var.cloudflare_zone_id
  name    = each.value
  type    = "CNAME"
  content = "${cloudflare_zero_trust_tunnel_cloudflared.edge.id}.cfargotunnel.com"
  proxied = true
  ttl     = 1
  comment = "merchant ${var.environment} ${each.key} via Cloudflare Tunnel"
}

# Edge rate limit on the public intake. Counting happens at Cloudflare and never stores client IPs
# in our systems; the in-process salted-IP limiter in sc-collector remains the second layer.
resource "cloudflare_ruleset" "collector_rate_limit" {
  zone_id     = var.cloudflare_zone_id
  name        = "${local.name_prefix} collector rate limit"
  description = "Burst limit on POST /v1/e per client IP"
  kind        = "zone"
  phase       = "http_ratelimit"

  rules = [
    {
      description = "Limit /v1/e bursts per IP"
      enabled     = true
      action      = "block"
      expression  = "(http.host eq \"${var.public_hostnames.collector}\" and http.request.uri.path eq \"/v1/e\")"
      ratelimit = {
        characteristics     = ["cf.colo.id", "ip.src"]
        period              = 10
        requests_per_period = 300
        mitigation_timeout  = 60
      }
    },
  ]
}

# Scanner noise never reaches the origin. Only the three tunnel hostnames are served.
resource "cloudflare_ruleset" "edge_waf" {
  zone_id     = var.cloudflare_zone_id
  name        = "${local.name_prefix} edge WAF"
  description = "Block common secret-probing paths on merchant hostnames"
  kind        = "zone"
  phase       = "http_request_firewall_custom"

  rules = [
    {
      description = "Block secret and VCS probes"
      enabled     = true
      action      = "block"
      expression  = "(http.host in {\"${var.public_hostnames.collector}\" \"${var.public_hostnames.api}\" \"${var.public_hostnames.decision}\"} and (starts_with(http.request.uri.path, \"/.env\") or starts_with(http.request.uri.path, \"/.git\")))"
    },
  ]
}

resource "cloudflare_r2_bucket" "sc" {
  for_each = local.r2_buckets

  account_id    = var.cloudflare_account_id
  name          = "${var.r2_bucket_prefix}-${var.environment}-${each.value}"
  location      = var.r2_location
  storage_class = "Standard"
}

# --- Banner and setup artifact CDN (brief 09p) ---
#
# `sc-api` uploads banners to `m/{hash}.{ext}` and `sc-workers` publishes `/s/{shop}.json` and
# `/v/{shop}.json` straight into this bucket. Storefronts then load both from the custom domain
# below, so no shopper request ever reaches our servers.

locals {
  # `app.example` -> `cdn.example`, `app-staging.example` -> `cdn-staging.example`: the CDN host
  # mirrors the API host, so staging and production never collide on one zone.
  cdn_hostname = "cdn${trimprefix(var.public_hostnames.api, "app")}"
}

# `jurisdiction` is fixed when a bucket is created and cannot be added to the shared `r2_buckets`
# later, so the CDN gets a bucket of its own: banner images and compiled setups stay inside the EU.
resource "cloudflare_r2_bucket" "cdn" {
  account_id    = var.cloudflare_account_id
  name          = "${var.r2_bucket_prefix}-${var.environment}-cdn"
  location      = "EEUR"
  jurisdiction  = "eu"
  storage_class = "Standard"
}

# The public `https://` origin `CDN_PUBLIC_BASE_URL` points at. A hit is answered by the CF edge and
# never travels to R2, which is what keeps the storefront off our critical path.
resource "cloudflare_r2_custom_domain" "cdn" {
  account_id   = var.cloudflare_account_id
  bucket_name  = cloudflare_r2_bucket.cdn.name
  domain       = local.cdn_hostname
  zone_id      = var.cloudflare_zone_id
  jurisdiction = "eu"
  enabled      = true
  min_tls      = "1.2"
}

# Banners and setups are fetched cross-origin by Shoptet, Shopify and embedded pages, and they are
# only ever read, so no method other than GET/HEAD is advertised.
resource "cloudflare_r2_bucket_cors" "cdn" {
  account_id   = var.cloudflare_account_id
  bucket_name  = cloudflare_r2_bucket.cdn.name
  jurisdiction = "eu"

  rules = [
    {
      id = "storefront-read"
      allowed = {
        origins = ["*"]
        methods = ["GET", "HEAD"]
        headers = ["*"]
      }
      expose_headers  = ["ETag", "Content-Type", "Cache-Control"]
      max_age_seconds = 86400
    },
  ]
}

# The object headers are the source of truth: `/m/` is immutable for a year, `/s/` carries a short
# s-maxage with stale-while-revalidate and `/v/` is measured in seconds. Respecting the origin TTL
# is what keeps the purge-after-publish invariant in `sc-workers` meaningful.
resource "cloudflare_ruleset" "cdn_cache" {
  zone_id     = var.cloudflare_zone_id
  name        = "${local.name_prefix} cdn cache"
  description = "Respect the R2 Cache-Control for /m, /s and /v on the CDN host"
  kind        = "zone"
  phase       = "http_request_cache_settings"

  rules = [
    {
      description = "Cache banner and setup artifacts with the origin TTL"
      enabled     = true
      action      = "set_cache_settings"
      expression  = "(http.host eq \"${local.cdn_hostname}\" and (starts_with(http.request.uri.path, \"/m/\") or starts_with(http.request.uri.path, \"/s/\") or starts_with(http.request.uri.path, \"/v/\")))"
      action_parameters = {
        cache = true
        edge_ttl = {
          mode = "respect_origin"
        }
        browser_ttl = {
          mode = "respect_origin"
        }
      }
    },
  ]
}
