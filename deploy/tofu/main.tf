terraform {
  required_version = ">= 1.9.0"

  required_providers {
    hcloud = {
      source  = "hetznercloud/hcloud"
      version = "~> 1.50"
    }
    cloudflare = {
      source  = "cloudflare/cloudflare"
      version = "~> 5.0"
    }
    random = {
      source  = "hashicorp/random"
      version = "~> 3.6"
    }
  }

  # Cloudflare R2 speaks the S3 API. The endpoint and bucket come from an uncommitted
  # backend file at init time: tofu init -backend-config=backend.hcl (see backend.hcl.example).
  # R2 access keys are read from AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY, never from this file.
  backend "s3" {
    key                         = "merchant/terraform.tfstate"
    region                      = "auto"
    use_path_style              = true
    skip_credentials_validation = true
    skip_region_validation      = true
    skip_requesting_account_id  = true
    skip_metadata_api_check     = true
    skip_s3_checksum            = true
  }
}

# Credentials come from HCLOUD_TOKEN and CLOUDFLARE_API_TOKEN in the environment.
# Nothing secret is written into this module or its tfvars files.
provider "hcloud" {}

provider "cloudflare" {}

provider "random" {}

locals {
  name_prefix = "sc-${var.environment}"

  labels = {
    project     = "merchant"
    environment = var.environment
    stage       = var.stage
  }

  # Stage 1 co-locates Postgres and ClickHouse on one data box and runs NATS on the app box.
  # Stage 2 splits every data store onto its own nodes (ARCHITECTURE.md §12).
  stage_profiles = {
    stage1 = {
      app        = { count = 1, server_type = "cx32", volume_gb = 0, ip_base = 10 }
      nats       = { count = 0, server_type = "cx22", volume_gb = 0, ip_base = 20 }
      postgres   = { count = 0, server_type = "cx42", volume_gb = 0, ip_base = 30 }
      clickhouse = { count = 0, server_type = "cx52", volume_gb = 0, ip_base = 40 }
      data       = { count = 1, server_type = "cx52", volume_gb = 400, ip_base = 30 }
      ops        = { count = 1, server_type = "cx22", volume_gb = 0, ip_base = 50 }
    }
    stage2 = {
      app        = { count = 2, server_type = "cx42", volume_gb = 0, ip_base = 10 }
      nats       = { count = 3, server_type = "cx22", volume_gb = 0, ip_base = 20 }
      postgres   = { count = 2, server_type = "cx42", volume_gb = 200, ip_base = 30 }
      clickhouse = { count = 1, server_type = "cx52", volume_gb = 1000, ip_base = 40 }
      data       = { count = 0, server_type = "cx52", volume_gb = 0, ip_base = 60 }
      ops        = { count = 1, server_type = "cx22", volume_gb = 0, ip_base = 50 }
    }
  }

  profile = local.stage_profiles[var.stage]

  node_specs = flatten([
    for role, spec in local.profile : [
      for i in range(spec.count) : {
        key         = "${role}-${i + 1}"
        role        = role
        server_type = spec.server_type
        volume_gb   = spec.volume_gb
        location    = var.locations[i % length(var.locations)]
        private_ip  = cidrhost(var.private_subnet_cidr, spec.ip_base + i)
      }
    ]
  ])

  nodes = { for n in local.node_specs : n.key => n }

  r2_buckets = toset(["cdn-artifacts", "parquet-archive", "pgbackrest", "clickhouse-backups"])
}
