# tandem relay, a service shared by a team's daemons, in the EXISTING GCP project
# var.project_id (required; SPEC §10.1, §15; docs/M5-INTERFACES.md §3, §10). This configuration
# never creates a project or sets billing; every resource it adds is named `tandem-*`.
# Nothing here is applied by the build: an admin runs `terraform apply` (README).

locals {
  services = [
    "artifactregistry.googleapis.com",
    "compute.googleapis.com",
    "iam.googleapis.com",
    "run.googleapis.com",
    "secretmanager.googleapis.com",
    "storage.googleapis.com",
  ]
  service_name = "tandem-relay"
  project      = data.google_project.relay.project_id
  # Cloud Run's deterministic URL (https://SERVICE-PROJECT_NUMBER.REGION.run.app) unless a
  # custom domain is mapped. The relay signs registrations and Noise prologues over this host,
  # so daemons must use the same URL for `relay.url`.
  relay_host = var.relay_domain != null ? var.relay_domain : "${local.service_name}-${data.google_project.relay.number}.${var.region}.run.app"
  relay_url  = "https://${local.relay_host}"
  apns       = var.apns_key_id != null && var.apns_team_id != null
  fcm        = var.fcm_project_id != null
}

# The existing project (read only: its number gives Cloud Run's deterministic URL).
data "google_project" "relay" {
  project_id = var.project_id
}

# Enabled if not already (shared project: never disabled on destroy).
resource "google_project_service" "apis" {
  for_each           = toset(local.services)
  project            = local.project
  service            = each.value
  disable_on_destroy = false
}

# ---- images

resource "google_artifact_registry_repository" "tandem" {
  project       = local.project
  location      = var.region
  repository_id = "tandem-relay"
  format        = "DOCKER"
  description   = "tandem relay images"
  labels        = var.labels

  cleanup_policy_dry_run = false
  cleanup_policies {
    id     = "keep-recent"
    action = "KEEP"
    most_recent_versions {
      keep_count = 10
    }
  }
  cleanup_policies {
    id     = "delete-old"
    action = "DELETE"
    condition {
      older_than = "2592000s" # 30 days, beyond the 10 most recent
    }
  }
  depends_on = [google_project_service.apis]
}

# ---- identity and secrets

resource "google_service_account" "relay" {
  project      = local.project
  account_id   = "tandem-relay"
  display_name = "tandem relay (Cloud Run runtime)"
  depends_on   = [google_project_service.apis]
}

# SHA-256 hashes of valid registration tokens, one per line (`tandem-relay token new`). The
# relay re-reads the mounted file every minute, so adding a version needs no restart.
resource "google_secret_manager_secret" "token_hashes" {
  project   = local.project
  secret_id = "tandem-relay-token-hashes"
  labels    = var.labels
  replication {
    auto {}
  }
  depends_on = [google_project_service.apis]
}

# A comment-only first version so the service can start before any token exists. Real hashes
# are added as new versions with gcloud (README); Terraform never sees them.
resource "google_secret_manager_secret_version" "token_hashes_placeholder" {
  secret      = google_secret_manager_secret.token_hashes.id
  secret_data = "# tandem relay registration token hashes (sha256 hex, one per line)\n"
  lifecycle {
    ignore_changes = [secret_data]
  }
}

# The APNs auth key (.p8). Created empty; the user adds the key as a version (README) before
# setting apns_key_id.
resource "google_secret_manager_secret" "apns_key" {
  project   = local.project
  secret_id = "tandem-relay-apns-key"
  labels    = var.labels
  replication {
    auto {}
  }
  depends_on = [google_project_service.apis]
}

resource "google_secret_manager_secret_iam_member" "relay_reads_token_hashes" {
  project   = local.project
  secret_id = google_secret_manager_secret.token_hashes.secret_id
  role      = "roles/secretmanager.secretAccessor"
  member    = "serviceAccount:${google_service_account.relay.email}"
}

resource "google_secret_manager_secret_iam_member" "relay_reads_apns_key" {
  project   = local.project
  secret_id = google_secret_manager_secret.apns_key.secret_id
  role      = "roles/secretmanager.secretAccessor"
  member    = "serviceAccount:${google_service_account.relay.email}"
}

# FCM HTTP v1 with the runtime service account's token (metadata server): it needs FCM rights
# on the Firebase project, which may be a different project.
resource "google_project_iam_member" "relay_sends_fcm" {
  count   = local.fcm && var.fcm_grant_role ? 1 : 0
  project = var.fcm_project_id
  role    = "roles/firebasecloudmessaging.admin"
  member  = "serviceAccount:${google_service_account.relay.email}"
}

# ---- the relay

resource "google_cloud_run_v2_service" "relay" {
  project             = local.project
  name                = local.service_name
  location            = var.region
  ingress             = "INGRESS_TRAFFIC_ALL"
  deletion_protection = false
  labels              = var.labels

  template {
    service_account = google_service_account.relay.email
    # WebSockets live up to the request timeout; the relay sends goaway at 55 min and both
    # ends reconnect before Cloud Run cuts at 60.
    timeout                          = "3600s"
    max_instance_request_concurrency = 1000
    execution_environment            = "EXECUTION_ENVIRONMENT_GEN2"
    labels                           = var.labels

    # Splices need both sockets on the same instance: exactly one.
    scaling {
      min_instance_count = 1
      max_instance_count = 1
    }

    containers {
      image = var.relay_image
      ports {
        container_port = 8080
      }
      resources {
        limits = {
          cpu    = "1"
          memory = "512Mi"
        }
        # CPU always allocated: sockets do work between requests (pings, splices, push).
        cpu_idle          = false
        startup_cpu_boost = true
      }

      env {
        name  = "TANDEM_RELAY_PUBLIC_URL"
        value = local.relay_url
      }
      env {
        name  = "TANDEM_RELAY_TRUST_FORWARDED_FOR"
        value = "1"
      }
      env {
        name  = "TANDEM_RELAY_TOKEN_HASHES_FILE"
        value = "/secrets/tokens/hashes"
      }
      env {
        name  = "TANDEM_RELAY_MAX_CONNS"
        value = tostring(var.max_conns_per_daemon)
      }
      env {
        name  = "TANDEM_RELAY_DAEMON_BITS_PER_SEC"
        value = tostring(var.daemon_bits_per_sec)
      }
      env {
        name  = "TANDEM_RELAY_PUSH_PER_DAEMON_PER_MIN"
        value = tostring(var.push_per_daemon_per_min)
      }
      env {
        name  = "TANDEM_RELAY_PUSH_PER_TOKEN_PER_MIN"
        value = tostring(var.push_per_token_per_min)
      }
      dynamic "env" {
        for_each = local.apns ? {
          TANDEM_RELAY_APNS_KEY_FILE = "/secrets/apns/key.p8"
          TANDEM_RELAY_APNS_KEY_ID   = var.apns_key_id
          TANDEM_RELAY_APNS_TEAM_ID  = var.apns_team_id
          TANDEM_RELAY_APNS_TOPICS   = join(",", var.apns_topics)
        } : {}
        content {
          name  = env.key
          value = env.value
        }
      }
      dynamic "env" {
        for_each = local.fcm ? {
          TANDEM_RELAY_FCM_PROJECT = var.fcm_project_id
          TANDEM_RELAY_FCM_APP_IDS = join(",", var.fcm_app_ids)
        } : {}
        content {
          name  = env.key
          value = env.value
        }
      }

      volume_mounts {
        name       = "tokens"
        mount_path = "/secrets/tokens"
      }
      dynamic "volume_mounts" {
        for_each = local.apns ? [1] : []
        content {
          name       = "apns"
          mount_path = "/secrets/apns"
        }
      }

      startup_probe {
        http_get {
          path = "/healthz"
          port = 8080
        }
        period_seconds    = 2
        timeout_seconds   = 1
        failure_threshold = 15
      }
      liveness_probe {
        http_get {
          path = "/healthz"
          port = 8080
        }
        period_seconds    = 30
        timeout_seconds   = 3
        failure_threshold = 3
      }
    }

    volumes {
      name = "tokens"
      secret {
        secret = google_secret_manager_secret.token_hashes.secret_id
        items {
          version = "latest"
          path    = "hashes"
        }
      }
    }
    dynamic "volumes" {
      for_each = local.apns ? [1] : []
      content {
        name = "apns"
        secret {
          secret = google_secret_manager_secret.apns_key.secret_id
          items {
            version = "latest"
            path    = "key.p8"
          }
        }
      }
    }
  }

  depends_on = [
    google_project_service.apis,
    google_secret_manager_secret_version.token_hashes_placeholder,
    google_secret_manager_secret_iam_member.relay_reads_token_hashes,
    google_secret_manager_secret_iam_member.relay_reads_apns_key,
  ]
}

# Public: authentication is in the protocol (registration tokens, signed grants, Noise).
resource "google_cloud_run_v2_service_iam_member" "public" {
  project  = local.project
  location = var.region
  name     = google_cloud_run_v2_service.relay.name
  role     = "roles/run.invoker"
  member   = "allUsers"
}

# Optional custom domain (verify the domain first: README).
resource "google_cloud_run_domain_mapping" "relay" {
  count    = var.relay_domain != null ? 1 : 0
  project  = local.project
  location = var.region
  name     = var.relay_domain
  metadata {
    namespace = local.project
  }
  spec {
    route_name = google_cloud_run_v2_service.relay.name
  }
}
