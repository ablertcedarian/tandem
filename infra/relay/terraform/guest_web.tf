# Guest web (docs/M5-INTERFACES.md §10, apps/guest-web/deploy): a versioned GCS bucket behind
# Cloud CDN in the same existing project. Builds go to immutable paths `v/<version>/`
# (`apps/guest-web/deploy/publish.sh`, which also points the no-cache objects `j` and
# `index.html` at the new version: invite links are https://<guest origin>/j#<fragment>). Two
# backend buckets on the one bucket so the isolated frame host gets its own CSP
# (`apps/guest-web/deploy/headers.template.json`).

locals {
  guest_common_headers = [
    "X-Content-Type-Options: nosniff",
    "Referrer-Policy: no-referrer",
    "Strict-Transport-Security: max-age=63072000; includeSubDomains; preload",
    "Cross-Origin-Resource-Policy: same-origin",
    "Permissions-Policy: camera=(self), microphone=(), geolocation=(), payment=(), usb=(), serial=(), bluetooth=(), interest-cohort=()",
  ]
  guest_frame_host_csp = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'"
}

resource "google_storage_bucket" "guest" {
  project = local.project
  # Bucket names are global: the project id keeps this one unique.
  name                        = "tandem-guest-web-${var.project_id}"
  location                    = var.region
  storage_class               = "STANDARD"
  uniform_bucket_level_access = true
  public_access_prevention    = "inherited"
  force_destroy               = false
  labels                      = var.labels

  versioning {
    enabled = true
  }
  # `/` serves the `index.html` pointer object.
  website {
    main_page_suffix = "index.html"
  }
  # Overwritten or deleted objects stay as noncurrent versions; keep the last 5 of each.
  lifecycle_rule {
    condition {
      num_newer_versions = 5
      with_state         = "ARCHIVED"
    }
    action {
      type = "Delete"
    }
  }
  depends_on = [google_project_service.apis]
}

# The guest app is public static content (no secrets: invite secrets live in URL fragments).
resource "google_storage_bucket_iam_member" "guest_public" {
  bucket = google_storage_bucket.guest.name
  role   = "roles/storage.objectViewer"
  member = "allUsers"
}

resource "google_compute_backend_bucket" "guest" {
  project     = local.project
  name        = "tandem-guest-web-app"
  bucket_name = google_storage_bucket.guest.name
  enable_cdn  = true
  # Cache-Control comes from the objects (publish.sh): immutable for v/**, no-cache pointers.
  cdn_policy {
    cache_mode       = "USE_ORIGIN_HEADERS"
    negative_caching = true
  }
  custom_response_headers = concat(local.guest_common_headers, [
    "Content-Security-Policy: ${replace(var.guest_csp, "{relay}", local.relay_host)}",
    "Cross-Origin-Opener-Policy: same-origin",
    "X-Frame-Options: DENY",
  ])
}

resource "google_compute_backend_bucket" "guest_frame_host" {
  project     = local.project
  name        = "tandem-guest-web-frame-host"
  bucket_name = google_storage_bucket.guest.name
  enable_cdn  = true
  cdn_policy {
    cache_mode       = "USE_ORIGIN_HEADERS"
    negative_caching = true
  }
  custom_response_headers = concat(local.guest_common_headers, [
    "Content-Security-Policy: ${local.guest_frame_host_csp}",
  ])
}

resource "google_compute_global_address" "guest" {
  project    = local.project
  name       = "tandem-guest-web"
  depends_on = [google_project_service.apis]
}

resource "google_compute_url_map" "guest" {
  project         = local.project
  name            = "tandem-guest-web"
  default_service = google_compute_backend_bucket.guest.id

  host_rule {
    hosts        = ["*"]
    path_matcher = "tandem-guest"
  }
  path_matcher {
    name            = "tandem-guest"
    default_service = google_compute_backend_bucket.guest.id
    route_rules {
      priority = 1
      match_rules {
        path_template_match = "/v/{version}/frame-host.html"
      }
      service = google_compute_backend_bucket.guest_frame_host.id
    }
  }
}

resource "google_compute_managed_ssl_certificate" "guest" {
  count   = var.guest_domain != null ? 1 : 0
  project = local.project
  name    = "tandem-guest-web"
  managed {
    domains = [var.guest_domain]
  }
}

resource "google_compute_target_https_proxy" "guest" {
  count            = var.guest_domain != null ? 1 : 0
  project          = local.project
  name             = "tandem-guest-web"
  url_map          = google_compute_url_map.guest.id
  ssl_certificates = [google_compute_managed_ssl_certificate.guest[0].id]
}

resource "google_compute_global_forwarding_rule" "guest_https" {
  count                 = var.guest_domain != null ? 1 : 0
  project               = local.project
  name                  = "tandem-guest-web-https"
  ip_address            = google_compute_global_address.guest.address
  port_range            = "443"
  target                = google_compute_target_https_proxy.guest[0].id
  load_balancing_scheme = "EXTERNAL_MANAGED"
}

# Port 80: redirect to HTTPS when a domain is set, else serve (testing on the bare IP).
resource "google_compute_url_map" "guest_redirect" {
  count   = var.guest_domain != null ? 1 : 0
  project = local.project
  name    = "tandem-guest-web-redirect"
  default_url_redirect {
    https_redirect         = true
    strip_query            = false
    redirect_response_code = "MOVED_PERMANENTLY_DEFAULT"
  }
}

resource "google_compute_target_http_proxy" "guest" {
  project = local.project
  name    = "tandem-guest-web"
  url_map = var.guest_domain != null ? google_compute_url_map.guest_redirect[0].id : google_compute_url_map.guest.id
}

resource "google_compute_global_forwarding_rule" "guest_http" {
  project               = local.project
  name                  = "tandem-guest-web-http"
  ip_address            = google_compute_global_address.guest.address
  port_range            = "80"
  target                = google_compute_target_http_proxy.guest.id
  load_balancing_scheme = "EXTERNAL_MANAGED"
}
