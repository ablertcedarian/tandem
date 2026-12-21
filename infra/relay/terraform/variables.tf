variable "project_id" {
  description = "EXISTING GCP project the relay deploys into (required, no default). This configuration never creates a project or touches billing; it only adds `tandem-`-prefixed resources (and enables the APIs they need) in this project."
  type        = string
}

variable "region" {
  description = "Region for Cloud Run, Artifact Registry and the bucket."
  type        = string
  default     = "us-central1"
}

variable "relay_image" {
  description = "Relay container image. The first apply can use the placeholder; after pushing the real image (README) set it to <region>-docker.pkg.dev/<project>/tandem-relay/relay:<tag> and apply again."
  type        = string
  default     = "us-docker.pkg.dev/cloudrun/container/hello"
}

variable "relay_domain" {
  description = "Optional custom domain for the relay (e.g. \"relay.example.com\"). Null = the service's run.app URL. A custom domain needs a Cloud Run domain mapping and a DNS record (README)."
  type        = string
  default     = null
}

variable "guest_domain" {
  description = "Optional custom domain for the guest web app on Cloud CDN (e.g. \"join.example.com\"). Null = serve over plain HTTP on the load balancer IP only (testing); a domain gets a Google-managed certificate."
  type        = string
  default     = null
}

variable "max_conns_per_daemon" {
  description = "Concurrent client splices per daemon (TANDEM_RELAY_MAX_CONNS)."
  type        = number
  default     = 64
}

variable "daemon_bits_per_sec" {
  description = "Per-daemon byte budget, bits per second (TANDEM_RELAY_DAEMON_BITS_PER_SEC)."
  type        = number
  default     = 50000000
}

variable "push_per_daemon_per_min" {
  description = "Pushes per daemon per minute."
  type        = number
  default     = 60
}

variable "push_per_token_per_min" {
  description = "Pushes per device token per minute."
  type        = number
  default     = 12
}

variable "apns_key_id" {
  description = "APNs auth key id (10 chars, Apple Developer > Keys). Null disables APNs. The .p8 itself goes into the tandem-relay-apns-key secret (README), never into Terraform."
  type        = string
  default     = null
}

variable "apns_team_id" {
  description = "Apple Developer team id (10 chars)."
  type        = string
  default     = null
}

variable "apns_topics" {
  description = "Bundle ids the relay may push to (apns-topic allowlist), e.g. [\"dev.tandem.app\"]."
  type        = list(string)
  default     = []
}

variable "fcm_project_id" {
  description = "Firebase project id for FCM HTTP v1. Null disables FCM. The relay's service account must be granted roles/firebasecloudmessaging.admin there (Terraform does it when fcm_grant_role is true)."
  type        = string
  default     = null
}

variable "fcm_grant_role" {
  description = "Grant the relay service account FCM rights on fcm_project_id from here (needs IAM admin on that project)."
  type        = bool
  default     = false
}

variable "fcm_app_ids" {
  description = "Android package names the relay may push to."
  type        = list(string)
  default     = []
}

variable "guest_csp" {
  description = "Content-Security-Policy the CDN adds to every guest web app response; {relay} is replaced by the relay host. It must be the guest build's own policy (apps/guest-web guestCsp(), published as hashes.json csp) plus frame-ancestors 'none': a browser enforces the header and the page's meta CSP both, so a narrower header breaks the isolated frame host (frame-src), media and workers. apps/ui src/lib/isolation/guest-csp.test.ts checks this default against guestCsp() directive for directive; tandemd's browser_relay_session_in_chromium test loads its page under it."
  type        = string
  default     = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self'; connect-src 'self' wss://{relay}; worker-src 'self'; frame-src 'self'; child-src 'self'; manifest-src 'self'; media-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
}

variable "labels" {
  description = "Labels on every resource (the project's own labels are not touched)."
  type        = map(string)
  default     = { app = "tandem", component = "tandem-relay" }
}
