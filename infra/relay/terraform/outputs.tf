output "project_number" {
  value = data.google_project.relay.number
}

output "relay_url" {
  description = "Set the daemon's relay.url to the wss:// form of this."
  value       = local.relay_url
}

output "relay_wss" {
  value = "wss://${local.relay_host}"
}

output "image_repository" {
  description = "Push relay images here (README)."
  value       = "${var.region}-docker.pkg.dev/${local.project}/${google_artifact_registry_repository.tandem.repository_id}"
}

output "token_hashes_secret" {
  value = google_secret_manager_secret.token_hashes.secret_id
}

output "apns_key_secret" {
  value = google_secret_manager_secret.apns_key.secret_id
}

output "relay_service_account" {
  value = google_service_account.relay.email
}

output "guest_bucket" {
  value = google_storage_bucket.guest.name
}

output "guest_ip" {
  description = "Point the guest_domain A record here."
  value       = google_compute_global_address.guest.address
}

output "guest_origin" {
  value = var.guest_domain != null ? "https://${var.guest_domain}" : "http://${google_compute_global_address.guest.address}"
}
