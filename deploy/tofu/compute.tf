# Compute (ARCHITECTURE.md §12). One resource per role instance, sized by var.stage:
#
#   stage1 (launch):  app x1 (api, workers, collector, event-sink, decision, NATS, Valkey, cloudflared)
#                     data x1 (Postgres 17 + ClickHouse co-located), ops x1 (WireGuard hub, backups)
#   stage2 (growth):  app x2, nats x3 (cluster), postgres x2 (primary + streaming replica),
#                     clickhouse x1 (large disk), ops x1
#
# Public IPv4 stays enabled only for outbound egress (apt, container pulls, Cloudflare Tunnel).
# Every node has zero public listeners; see network.tf.

resource "hcloud_ssh_key" "operator" {
  name       = "${local.name_prefix}-operator"
  public_key = var.operator_ssh_public_key
  labels     = local.labels
}

resource "hcloud_server" "node" {
  for_each = local.nodes

  name        = "${local.name_prefix}-${each.key}"
  server_type = each.value.server_type
  image       = "ubuntu-24.04"
  location    = each.value.location
  ssh_keys    = [hcloud_ssh_key.operator.id]
  labels      = merge(local.labels, { role = each.value.role })

  public_net {
    ipv4_enabled = true
    ipv6_enabled = true
  }

  network {
    network_id = hcloud_network.sc.id
    ip         = each.value.private_ip
  }

  depends_on = [hcloud_network_subnet.sc]
}

resource "hcloud_volume" "data" {
  for_each = { for k, n in local.nodes : k => n if n.volume_gb > 0 }

  name      = "${local.name_prefix}-${each.key}-data"
  size      = each.value.volume_gb
  location  = each.value.location
  format    = "ext4"
  automount = false
  labels    = merge(local.labels, { role = each.value.role })
}

resource "hcloud_volume_attachment" "data" {
  for_each = hcloud_volume.data

  volume_id = each.value.id
  server_id = hcloud_server.node[each.key].id
  automount = false
}
