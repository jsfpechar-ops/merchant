variable "environment" {
  description = "Deployment environment. Staging and production use this same module and differ only in tfvars."
  type        = string

  validation {
    condition     = contains(["staging", "production"], var.environment)
    error_message = "environment must be \"staging\" or \"production\"."
  }
}

variable "stage" {
  description = "Sizing profile: stage1 = single data box (launch), stage2 = dedicated NATS/Postgres/ClickHouse/app nodes (growth). See compute.tf."
  type        = string
  default     = "stage1"

  validation {
    condition     = contains(["stage1", "stage2"], var.stage)
    error_message = "stage must be \"stage1\" or \"stage2\"."
  }
}

variable "locations" {
  description = "EU Hetzner locations, spread round-robin across node instances. All sit in the eu-central network zone, so one private network covers them."
  type        = list(string)
  default     = ["fsn1", "nbg1", "hel1"]

  validation {
    condition     = length(var.locations) > 0 && alltrue([for l in var.locations : contains(["fsn1", "nbg1", "hel1"], l)])
    error_message = "locations must be a non-empty subset of fsn1, nbg1, hel1 (EU only)."
  }
}

variable "private_network_cidr" {
  description = "Hetzner private network. Databases, NATS, Valkey and ClickHouse bind only inside this range."
  type        = string
  default     = "10.20.0.0/16"
}

variable "private_subnet_cidr" {
  description = "Cloud subnet carved from the private network; node private IPs are derived from it."
  type        = string
  default     = "10.20.0.0/24"

  validation {
    condition     = can(cidrhost(var.private_subnet_cidr, 1))
    error_message = "private_subnet_cidr must be a valid CIDR."
  }
}

variable "admin_source_cidrs" {
  description = "Operator public egress CIDRs allowed to reach the WireGuard hub (UDP 51820) and bootstrap SSH (TCP 22). Empty means no inbound at all. Remove the SSH rule once WireGuard works."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for c in var.admin_source_cidrs : can(cidrnetmask(c))])
    error_message = "Every admin_source_cidrs entry must be a valid CIDR such as 203.0.113.7/32."
  }
}

variable "operator_ssh_public_key" {
  description = "Operator SSH public key (public half only) installed on every node for the first Ansible run."
  type        = string

  validation {
    condition     = can(regex("^ssh-", var.operator_ssh_public_key)) || var.operator_ssh_public_key == "REPLACE_ME"
    error_message = "operator_ssh_public_key must be an OpenSSH public key line."
  }
}

variable "base_domain" {
  description = "Zone name in Cloudflare that hosts the public service hostnames."
  type        = string
}

variable "public_hostnames" {
  description = "Public hostnames served through Cloudflare Tunnel. Only these services are reachable from the internet."
  type = object({
    collector = string
    api       = string
    decision  = string
  })
}

variable "cloudflare_account_id" {
  description = "Cloudflare account ID that owns the tunnel and R2 buckets (an identifier, not a credential)."
  type        = string
}

variable "cloudflare_zone_id" {
  description = "Cloudflare zone ID for base_domain."
  type        = string
}

variable "r2_location" {
  description = "R2 bucket location hint. weur keeps data in Western Europe."
  type        = string
  default     = "weur"

  validation {
    condition     = contains(["weur", "eeur"], var.r2_location)
    error_message = "r2_location must be an EU hint: weur or eeur."
  }
}

variable "r2_bucket_prefix" {
  description = "Prefix for R2 bucket names; the environment and purpose are appended."
  type        = string
  default     = "merchant"
}
