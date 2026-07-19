//! Integration wrapper so `cargo test` runs the hermetic install-flow shell
//! test. The shell test sources install.sh in library mode and exercises the
//! LLM-backend / model-download flow entirely against mocks — it never performs
//! a real download or install, and cleans up its sandbox on exit. See
//! `tests/install_flow_test.sh` for details.

use std::process::Command;

#[test]
fn install_flow_no_download() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/install_flow_test.sh");
    let status = Command::new("sh")
        .arg(script)
        .status()
        .expect("failed to launch tests/install_flow_test.sh");
    assert!(status.success(), "install-flow shell test reported failures");
}
