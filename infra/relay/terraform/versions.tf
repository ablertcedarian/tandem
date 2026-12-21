terraform {
  required_version = ">= 1.6"
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = ">= 6.20, < 8.0"
    }
  }
  # State lives in the project's versioned `tandem-relay-tfstate-<project_id>` bucket. Backend
  # blocks cannot read variables, so the bucket is passed at init:
  #   terraform init -backend-config="bucket=tandem-relay-tfstate-<your-gcp-project>"
  backend "gcs" {
    prefix = "relay"
  }
}

provider "google" {
  region  = var.region
  project = var.project_id
  # API quota is charged to the relay's own project (no billing account is set or changed).
  user_project_override = true
  billing_project       = var.project_id
}
