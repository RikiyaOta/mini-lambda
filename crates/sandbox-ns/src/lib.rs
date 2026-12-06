//! Phase 2 のバックエンド: 関数を namespace + cgroup + seccomp の箱の中で実行する。
//!
//! サーバー(tokio、マルチスレッド)は自分では `unshare` できないので、
//! 箱を作る処理はヘルパー `ns-helper` に任せる。ここではヘルパーを起動して、
//! stdin / stdout をパイプでつなぐ(`sandbox-process` と同じ形)。

use nix::{
    errno::Errno,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use anyhow::{Context, Error, Result};
use faas_core::{Function, Instance, InstanceMetrics, Sandbox};

/// 関数を namespace + cgroup + seccomp の箱の中で実行する
pub struct SandboxNs {
    /// ヘルパー `ns-helper` の実行ファイルのパス
    pub helper: PathBuf,
    /// 箱の `/` にする rootfs(`guest/build-rootfs.sh` で作ったもの)
    pub rootfs: PathBuf,
}

impl Sandbox for SandboxNs {
    type Instance = InstanceNs;

    fn spawn(&self, f: &Function) -> impl Future<Output = Result<Self::Instance>> + Send {
        async move {
            Ok(InstanceNs {
                helper: self.helper.clone(),
                rootfs: self.rootfs.clone(),
                function: f.clone(),
            })
        }
    }
}

/// `SandboxNs` のインスタンス
pub struct InstanceNs {
    pub helper: PathBuf,
    pub rootfs: PathBuf,
    pub function: Function,
}

impl Instance for InstanceNs {
    fn invoke(&mut self, payload: &[u8]) -> impl Future<Output = Result<Vec<u8>>> + Send {
        async move {
            let mut child = Command::new(&self.helper)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .arg(&self.rootfs)
                .arg(&self.function.base_dir)
                .arg(&self.function.manifest.handler)
                .process_group(0)
                .spawn()?;
            let child_pid = Pid::from_raw(child.id().unwrap() as i32);

            let future = async {
                let mut child_stdin = child.stdin.take().unwrap();
                let mut child_stdout = child.stdout.take().unwrap();

                let mut result: Vec<u8> = vec![];
                let write_future = async move {
                    // child_stdin を move してるので、スコープ抜けたら drop される。
                    // これで読み取り側で EOF が返るようになる。
                    child_stdin.write_all(payload).await?;
                    Ok::<(), Error>(())
                };
                let read_future = child_stdout.read_to_end(&mut result);
                // 子プロセス（つまり `ns-helper` の実行プロセス）の終了を待ってから残りの子孫を殺す。
                // 孫プロセスがバックグラウンドで動き続けるなどして、stdout
                // を握ったまま関数全体が終了しないパターンを考慮する (read_future が終わらない)
                let reap_future = async {
                    child.wait().await?;
                    match killpg(child_pid, Signal::SIGKILL) {
                        Err(Errno::ESRCH) => Ok(()),
                        other => other.map_err(anyhow::Error::new),
                    }
                };

                let _ = tokio::join!(write_future, read_future, reap_future);

                Ok(result)
            };

            match timeout(
                Duration::from_millis(self.function.manifest.timeout_ms as u64),
                future,
            )
            .await
            {
                Ok(result) => result,
                Err(e) => {
                    // タイムアウトしたときにここに分岐する
                    // 子プロセスをルートとするプロセスグループ全体に SIGKILL を送る。
                    // (`myrun.rs` のときは最初にSIGTERMを送ったけど、今回は簡略化)
                    killpg(child_pid, Signal::SIGKILL)?;
                    Err(e)?
                }
            }
        }
    }

    fn destroy(self) -> impl Future<Output = Result<()>> + Send {
        async move {
            let parent_cgroup = Path::new(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/mini-lambda",
            );
            let cgroup_root = parent_cgroup.join("ns-helper");
            fs::remove_dir(&cgroup_root).await.with_context(|| {
                format!(
                    "destroy にて cgroup_root ({}) の削除に失敗しました。",
                    cgroup_root.to_string_lossy()
                )
            })?; // ここは階層が下の方から順番に消さないといけない。
            fs::remove_dir(parent_cgroup).await.with_context(|| {
                format!(
                    "destroy にて parent_cgroup ({}) の削除に失敗しました。",
                    parent_cgroup.to_string_lossy()
                )
            })?;
            Ok(())
        }
    }

    fn metrics(&self) -> InstanceMetrics {
        InstanceMetrics {}
    }
}
