/** Home-screen card: the stated trust boundary (SPEC §10.7) and this build's identity. */
export function GuestAbout() {
  const version = import.meta.env.VITE_GUEST_VERSION ?? "dev";
  return (
    <section class="card guest-about" data-testid="guest-about">
      <h2 class="card-title">About this page</h2>
      <p class="small">
        This is tandem's browser client for guests. Your session with the owner's daemon is end-to-end encrypted; the relay in between sees only ciphertext.
        A browser, though, runs whatever code this site serves: you trust whoever serves this page. Members who want the full guarantee use the tandem
        desktop or phone app.
      </p>
      <p class="small muted">
        Build {version}. Every file's hash is published in{" "}
        <a href={`${import.meta.env.BASE_URL}hashes.json`} target="_blank" rel="noopener noreferrer">
          hashes.json
        </a>
        .
      </p>
    </section>
  );
}
