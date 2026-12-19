output "stage" {
  description = "Sizing profile in effect for this environment."
  value       = var.stage
}

output "nodes" {
  description = "Node inventory: name, role, private IP and public IPv4 (egress only). Feed this into the Ansible inventory."
  value = {
    for k, s in hcloud_server.node : k => {
      name       = s.name
      role       = s.labels["role"]
      private_ip = local.nodes[k].private_ip
      public_ip  = s.ipv4_address
      location   = s.location
    }
  }
}

output "private_network_cidr" {
  description = "Hetzner private network. All data stores bind inside this range."
  value       = hcloud_network.sc.ip_range
}

output "public_hostnames" {
  description = "Hostnames served through Cloudflare Tunnel."
  value       = var.public_hostnames
}

output "tunnel_id" {
  description = "Cloudflare Tunnel ID. The connector token is retrieved from Cloudflare and stored SOPS-encrypted, never printed here."
  value       = cloudflare_zero_trust_tunnel_cloudflared.edge.id
}

output "r2_endpoint" {
  description = "S3-compatible endpoint for pgBackRest, ClickHouse BACKUP and the Parquet archive."
  value       = "https://${var.cloudflare_account_id}.r2.cloudflarestorage.com"
}

output "r2_buckets" {
  description = "R2 bucket names by purpose."
  value       = { for k, b in cloudflare_r2_bucket.sc : k => b.name }
}
