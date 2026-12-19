# Network boundary (ARCHITECTURE.md §11-§12).
#
# Inbound exposure is deliberately minimal:
# - Public HTTP never reaches a server. cloudflared on the app nodes dials out to Cloudflare, so
#   no port 80/443 is opened anywhere (see cloudflare.tf).
# - Databases, NATS, ClickHouse and Valkey have no firewall rule at all. Hetzner firewalls default
#   to deny-all inbound, and the private network (10.20.0.0/16) is only reachable from our servers.
# - SSH and the WireGuard hub accept only operator CIDRs from var.admin_source_cidrs.

resource "hcloud_network" "sc" {
  name     = "${local.name_prefix}-private"
  ip_range = var.private_network_cidr
  labels   = local.labels
}

resource "hcloud_network_subnet" "sc" {
  network_id   = hcloud_network.sc.id
  type         = "cloud"
  network_zone = "eu-central"
  ip_range     = var.private_subnet_cidr
}

# Bootstrap SSH only. Once WireGuard is up, Ansible restricts sshd to the wg0 address and this
# rule can be dropped by setting admin_source_cidrs back to [].
resource "hcloud_firewall" "bootstrap_ssh" {
  name   = "${local.name_prefix}-bootstrap-ssh"
  labels = local.labels

  dynamic "rule" {
    for_each = length(var.admin_source_cidrs) > 0 ? [1] : []
    content {
      description = "Bootstrap SSH from operator networks"
      direction   = "in"
      protocol    = "tcp"
      port        = "22"
      source_ips  = var.admin_source_cidrs
    }
  }

  dynamic "apply_to" {
    for_each = local.nodes
    content {
      server = hcloud_server.node[apply_to.key].id
    }
  }
}

# The WireGuard hub is the only node that accepts inbound UDP. Every other node dials the hub
# over the private network and needs no public listener.
resource "hcloud_firewall" "wireguard_hub" {
  name   = "${local.name_prefix}-wireguard-hub"
  labels = local.labels

  dynamic "rule" {
    for_each = length(var.admin_source_cidrs) > 0 ? [1] : []
    content {
      description = "WireGuard admin hub from operator networks"
      direction   = "in"
      protocol    = "udp"
      port        = "51820"
      source_ips  = var.admin_source_cidrs
    }
  }

  dynamic "apply_to" {
    for_each = { for k, n in local.nodes : k => n if n.role == "ops" }
    content {
      server = hcloud_server.node[apply_to.key].id
    }
  }
}
