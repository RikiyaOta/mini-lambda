//! `sandbox-ns` のヘルパー。サーバーから別プロセスとして起動され、箱を作ってから関数のハンドラーを実行する。
//!
//! シングルスレッドで動くこと(tokio を使わない)。`unshare(CLONE_NEWUSER)` はマルチスレッドだと EINVAL になる
//! (`experiments/oslearn/src/bin/myns_in_multithread.rs` で確認済み)。
//!
//! 中身は `experiments/oslearn/src/bin/myns.rs` でやったことを移していく。作者が書く。

use anyhow::Context;
use std::{
    env,
    ffi::CString,
    fs,
    io::{Error, ErrorKind},
    path::Path,
};

use nix::{
    mount::{self, MntFlags, MsFlags, umount2},
    sched::{self, CloneFlags},
    sys::wait::waitpid,
    unistd::{ForkResult, chdir, execv, fork, getgid, getpid, getuid, pivot_root},
};

/// 引数で渡すパスはすべて絶対パスとする。
fn main() -> anyhow::Result<()> {
    let mut args = env::args().skip(1);
    match (args.next(), args.next(), args.next()) {
        (Some(rootfs), Some(func_dir), Some(handler)) => {
            // 引数検証はいったんOK。まあ存在確認はあとで。
            // PathBuf で存在チェック簡単にできるかも？
            // stdin を読む。
            // 親プロセスのものをそのまま引き継いで使えば十分なので、自分の stdin を素直に読む。
            // ---> あれ？そもそもヘルパーで読む必要がないのか？スクリプトがやればいい？
            // let mut buf: Vec<u8> = vec![];
            // stdin().read_to_end(&mut buf)?;

            // これ以降のやることはまさに `myns.rs` と同じはず。
            // unshare して、cgroup, seccomp とか設定して、fork+execv

            // NOTE: unshare する前に uid, gid を控えておく。
            let uid = getuid();
            let gid = getgid();

            sched::unshare(
                CloneFlags::CLONE_NEWPID | CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS,
            )?;

            // User namespace における uid, gid のマッピング
            fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
            fs::write("/proc/self/setgroups", "deny")?;
            fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;

            // cgroup の定義（これは外に出すことは可能。あとで検討）
            // `myns.rs` のときは実行前にcgroupを毎回削除していたけど、今回は作成済みならそれはそれでいいので、削除自体はやめておく。
            // 不要になったときの削除は `Instance::destroy` の責務だと判断する。
            //
            // リソースの制限値については関数定義に書き込んでおくはず。
            let parent_cgroup = Path::new(
                "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/mini-lambda",
            );
            let cgroup_root = parent_cgroup.join("ns-helper");

            // このスクリプトを度々動かしているので、カウンタをリセットするために、cgroup を削除しておく。
            // ※ 最初にスクリプトを動かすときはまだディレクトリがないので、そのエラーだけは無視しておく。
            match (fs::remove_dir(&cgroup_root), fs::remove_dir(parent_cgroup)) {
                (Err(e1), Err(e2))
                    if e1.kind() != ErrorKind::NotFound || e2.kind() != ErrorKind::NotFound =>
                {
                    panic!("cgroup の削除に失敗しました: {e1} {e2}");
                }
                (Err(e1), _) if e1.kind() != ErrorKind::NotFound => {
                    panic!("cgroup の削除に失敗しました: {e1}")
                }
                (_, Err(e2)) if e2.kind() != ErrorKind::NotFound => {
                    panic!("cgroup の削除に失敗しました: {e2}")
                }
                _ => (),
            }

            fs::create_dir_all(&cgroup_root)?;
            fs::write(
                parent_cgroup.join("cgroup.subtree_control"),
                "+memory +pids",
            )
            .context("cgroup.subtree_control の書き込みに失敗しました。")?; // ネストした cgroup
            // でもリソース制限が有効になるようにする。
            fs::write(cgroup_root.join("memory.max"), "10M")?; // FIXME: ここは manifest.toml から読み取る必要がある。
            fs::write(cgroup_root.join("memory.swap.max"), "0")?;
            fs::write(cgroup_root.join("pids.max"), "2")
                .context("pids.max の書き込みに失敗しました。")?; // NOTE: 特に指定はないけどいったん固定値にしておく。

            match unsafe { fork() }? {
                ForkResult::Parent { child } => {
                    // 単に子プロセスを待って終了するだけにする。
                    // stdout への書き込みは子プロセスにやらせる。
                    waitpid(child, None)?;
                }
                ForkResult::Child => {
                    let rootfs = Path::new(&rootfs);
                    let old_root = rootfs.join("old-root");
                    fs::create_dir_all(&old_root)
                        .context("old_root ディレクトリの作成に失敗しました。")?;
                    fs::write(
                        cgroup_root.join("cgroup.procs"),
                        getpid().as_raw().to_string(),
                    )
                    .context("cgroup.procs の書き込みに失敗しました。")?;
                    mount::mount(
                        Some(rootfs),
                        rootfs,
                        None::<&str>,
                        MsFlags::MS_BIND,
                        None::<&str>,
                    )
                    .context("new_root の mount (MS_BIND) に失敗しました。")?;
                    pivot_root(rootfs, &old_root).context("pivot_root に失敗しました。")?;
                    let new_dev_null = "/dev/null";
                    let host_dev_null = "/old-root/dev/null";
                    mount::mount(
                        Some(host_dev_null),
                        new_dev_null,
                        None::<&str>,
                        MsFlags::MS_BIND,
                        None::<&str>,
                    )
                    .context("/dev/null の mount (MS_BIND) に失敗しました。")?;
                    mount::mount(
                        Some("proc"),
                        "/proc",
                        Some("proc"),
                        MsFlags::empty(),
                        None::<&str>,
                    )
                    .context("/proc の mount に失敗しました。")?;
                    // func_dir も見えるようにする必要がある。
                    // /old-dir/${func_dir} に見えているはず。
                    let new_func_dir = "/function";
                    let host_func_dir =
                        Path::new("/old-root").join(func_dir.strip_prefix("/").unwrap());
                    // FIXME: 関数ディレクトリは読み取り専用にしておいたほうが安全。`man 2 mount` の
                    // Creating a bind mount と Remounting on exisiting mount
                    // を読んで読み取り専用にする方法を調べる。
                    let _ = mount::mount(
                        Some(&host_func_dir),
                        new_func_dir,
                        None::<&str>,
                        MsFlags::MS_BIND,
                        None::<&str>,
                    )
                    .with_context(|| {
                        format!(
                            "/function のマウントに失敗しました。 host_func_dir: {:?}",
                            host_func_dir
                        )
                    });

                    chdir("/")?;
                    umount2("/old-root", MntFlags::MNT_DETACH)
                        .context("/old-root の umount2 に失敗しました。")?;

                    // TODO: seccomp の何かしらのフィルターを追加？

                    // 関数ハンドラーを実行する.
                    // `manifest.toml` の `runtime` に応じた起動をしないといけないはず。
                    // 一旦、`runtime: script` を対象とする。
                    // あとやること：ハンドラーを受け取って、ハンドラーのスクリプトを実行する。
                    let script = format!("/function/{handler}");
                    let script = CString::new(script)?;
                    execv(&script, &[&script]).context("script の実行に失敗しました。")?;
                    // execvp(c"ls", &[c"ls", c"-l", c"/bin"])?;
                }
            }

            Ok(())
        }
        _ => Err(Error::new(ErrorKind::InvalidInput, "引数が足りません。"))?,
    }
}
