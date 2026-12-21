//! Live thread-title generation through a real harness (ignored by default: spends one turn).
//!
//! `TANDEM_LIVE_TITLE=1 cargo test -p tandemd --test title_live -- --ignored --nocapture`
//! runs one title turn on the dev Codex install (`~/.local/share/tandem-dev/codex`, override with
//! `TANDEM_CODEX_BIN` / `TANDEM_CODEX_HOME`) with its cheap model.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tandem_proto::{AccountId, Effort};
use tandemd::harness::codex::{CodexConfig, CodexHarness};
use tandemd::harness::title::{self, TitleOptions};
use tandemd::harness::{AccountEnv, AccountHome};

fn dev_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap();
    Path::new(&home).join(".local/share/tandem-dev/codex")
}

#[tokio::test]
#[ignore = "live: spends one Codex turn; set TANDEM_LIVE_TITLE=1"]
async fn codex_titles_a_thread() {
    if std::env::var_os("TANDEM_LIVE_TITLE").is_none() {
        eprintln!("set TANDEM_LIVE_TITLE=1 to run");
        return;
    }
    let binary = std::env::var_os("TANDEM_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| dev_dir().join("codex"));
    let codex_home = std::env::var_os("TANDEM_CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dev_dir().join("home"));
    let work = tempfile::tempdir().unwrap();
    let titles = work.path().join("titles");
    std::fs::create_dir_all(&titles).unwrap();
    let mut config = CodexConfig::new(work.path().join("run"));
    config.binary = binary;
    let harness = CodexHarness::new(config);
    let opts = TitleOptions {
        model: Some("gpt-5.6-luna".into()),
        effort: Some(Effort::Low),
        project: Some("tandem".into()),
        timeout: Duration::from_secs(120),
    };
    let account = AccountEnv {
        account_id: AccountId::new(),
        home: AccountHome::Shadow(codex_home),
        env: vec![],
    };
    let got = title::generate(
        &harness,
        account,
        titles.canonicalize().unwrap(),
        "The sidebar flickers when I switch threads quickly on macOS; can you find out why and fix it? Run the UI tests after.",
        &opts,
    )
    .await;
    harness.shutdown().await;
    let t = got.expect("a title");
    eprintln!("title: {t}");
    assert!(!t.is_empty() && t.chars().count() <= title::MAX_TITLE_CHARS);
    assert!(!t.contains('\n'));
}
