# Sourced (POSIX sh) by build-tandemd-musl.sh and build-sidecars.sh: picks the minisign key that
# signs the daemons the desktop app uploads, generating this developer's own dev key on first use.
#
#   . "$scripts/dev-key.sh"
#   tandem_key_dir_prepare           # before the first cargo build (see crates/tandem-client/build.rs)
#   tandem_signing_key <tandem-sign> [cargo build flags]
#                                    # sets $key; call after building tandem-sign (with those
#                                    # flags: it rebuilds tandem-sign when it wrote a new .pub)
#
# Key choice (docs/DESKTOP-RELEASE.md, "Which daemon key a build trusts"):
# - TANDEM_SIGNING_KEY set: that file, which must exist (a release key is never generated here).
# - otherwise ~/.config/tandem/tandemd-dev.key; when missing it is generated with
#   `tandem-sign keygen` and its public half written to ~/.config/tandem/tandemd-dev.pub, which
#   tandem-client's build script then pins (unless TANDEM_MINISIGN_PUBKEY is set).
# Either way the key is checked against the public key the build pins (`tandem-sign pinned`), so
# a mismatch fails here instead of as "signature does not verify" when the app connects.

tandem_dev_dir=$HOME/.config/tandem

tandem_key_dir_prepare() {
  if [ -z "${TANDEM_SIGNING_KEY:-}" ] && [ ! -d "$tandem_dev_dir" ]; then
    mkdir -p "$tandem_dev_dir"
    chmod 700 "$tandem_dev_dir"
  fi
}

# $1: path to a tandem-sign binary built from this checkout; the rest: its cargo build flags.
# Needs $tandem_root (the repository root).
tandem_signing_key() {
  sign_bin=$1
  shift
  wrote_pub=0
  if [ -n "${TANDEM_SIGNING_KEY:-}" ]; then
    key=$TANDEM_SIGNING_KEY
    [ -f "$key" ] || { echo "error: TANDEM_SIGNING_KEY=$key does not exist" >&2; return 1; }
  else
    key=$tandem_dev_dir/tandemd-dev.key
    pub=$tandem_dev_dir/tandemd-dev.pub
    if [ ! -f "$key" ]; then
      tandem_key_dir_prepare
      echo "dev-key: no daemon signing key at $key; generating your own dev key" >&2
      "$sign_bin" keygen "$key" "$pub" >&2
      wrote_pub=1
      echo "dev-key: builds from now on pin $pub (back up $key if you care about it)" >&2
    elif [ ! -f "$pub" ]; then
      # An existing key without a .pub: fine when it is the committed dev key (the original
      # setup); otherwise write its .pub so the next build pins it.
      have=$("$sign_bin" pubkey "$key")
      committed=$(tail -n 1 "$tandem_root/crates/tandem-client/keys/tandemd-dev.pub")
      if [ "$have" != "$committed" ]; then
        echo "dev-key: writing $pub for your existing key $key" >&2
        printf '%s\n' "$have" >"$pub"
        wrote_pub=1
      fi
    fi
  fi
  if [ "$wrote_pub" = 1 ]; then
    # tandem-client's build script now picks the new .pub up; rebuild so `pinned` sees it.
    (cd "$tandem_root" && cargo build "$@" -p tandem-client --bin tandem-sign)
  fi
  have=$("$sign_bin" pubkey "$key")
  pinned=$("$sign_bin" pinned)
  if [ "$have" != "${pinned%% *}" ]; then
    cat >&2 <<EOF
error: $key (public key $have) is not the key this build pins:
  ${pinned%% *} (source: ${pinned#* })
The app would reject every daemon signed with it. Rebuild after fixing one of:
  - TANDEM_MINISIGN_PUBKEY (release builds) must match TANDEM_SIGNING_KEY
  - ~/.config/tandem/tandemd-dev.pub must be the public half of ~/.config/tandem/tandemd-dev.key
EOF
    return 1
  fi
  echo "dev-key: signing with $key (pinned key source: ${pinned#* })" >&2
}
