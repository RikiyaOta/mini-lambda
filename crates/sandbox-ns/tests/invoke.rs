//! `SandboxNs` の結合テスト。エージェントが書いた雛形(テストのボイラープレート)。
//!
//! 結合テスト(`tests/` の下)にしているのは、`ns-helper` のバイナリを Cargo が先にビルドして、
//! そのパスを `CARGO_BIN_EXE_ns-helper` で教えてくれるのが結合テストだけだから。
//!
//! 前提: `./guest/build-rootfs.sh` で `guest/out/rootfs` ができていること。
//!
//!   cargo test -p sandbox-ns                    # 実行
//!   cargo test -p sandbox-ns -- --nocapture     # ns-helper の stderr も見たいとき

use std::path::{Path, PathBuf};

use anyhow::Result;
use faas_core::{Function, Instance, Sandbox};
use sandbox_ns::SandboxNs;

/// リポジトリのルート。`cargo test` のカレントディレクトリは `crates/sandbox-ns/` なので、そこから2つ上がる
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("リポジトリのルートが見つからない")
}

fn sandbox() -> SandboxNs {
    SandboxNs {
        helper: PathBuf::from(env!("CARGO_BIN_EXE_ns-helper")),
        rootfs: repo_root().join("guest/out/rootfs"),
    }
}

#[tokio::test]
async fn echo_returns_payload() -> Result<()> {
    let f = Function::build("echo", &repo_root())?;
    let sandbox = sandbox();

    let mut instance = sandbox.spawn(&f).await?;
    let result = instance.invoke(b"hi").await?;
    instance.destroy().await?;

    assert_eq!(String::from_utf8_lossy(&result), "hi");
    Ok(())
}
