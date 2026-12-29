//! 关卡 A:单文件释放并加载引擎。
#![cfg(windows)]

use std::{
    env,
    ffi::OsString,
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, MutexGuard},
    thread::sleep,
    time::Duration,
};

use fbrepair::{
    fb::{loaded_modules, Fb},
    runtime::{cleanup_stale, Runtime},
};

/// 能识别 `--worker` 的 exe。在真实 Windows 上运行时没有编译目录,用环境变量指定。
fn worker_exe() -> PathBuf {
    env::var_os("FBREPAIR_CLI")
        .unwrap_or_else(|| OsString::from(env!("CARGO_BIN_EXE_fbrepair-cli")))
        .into()
}

fn extract() -> Runtime {
    Runtime::extract_with_worker(&worker_exe()).unwrap()
}

/// 各测试共用同一个 run 目录,逐个运行才能断言其中的内容。
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    v.sort();
    v
}

fn engine_is_loaded() -> bool {
    let modules = loaded_modules();
    assert!(!modules.is_empty(), "枚举模块失败");
    modules
        .iter()
        .any(|p| p.file_name().unwrap().eq_ignore_ascii_case("fbembed.dll"))
}

#[test]
fn extract_writes_verified_files() {
    let _guard = serial();
    let rt = extract();
    for f in ["fbembed.dll", "intl/fbintl.dll", "firebird.msg", "firebird.conf"] {
        assert!(rt.dir.join(f).is_file(), "缺少 {f}");
    }
    let conf = fs::read_to_string(rt.dir.join("firebird.conf")).unwrap();
    let dir = rt.dir.to_str().unwrap();
    assert_eq!(
        conf.lines().collect::<Vec<_>>(),
        [
            format!("RootDirectory = {dir}"),
            format!("TempDirectories = {dir}\\tmp"),
            "UdfAccess = Restrict udf".into(),
            "BugcheckAbort = 0".into(),
        ]
    );

    let dir = rt.dir.clone();
    drop(rt);
    assert!(!dir.exists(), "Drop 后目录仍在");

    // 中途失败不能留下半套目录。
    let run = dir.parent().unwrap();
    let before = entries(run);
    assert!(Runtime::extract_with_worker(Path::new("no-such.exe")).is_err());
    assert_eq!(entries(run), before);
}

#[test]
fn tampered_file_is_rejected() {
    let _guard = serial();
    let rt = extract();
    for f in ["fbembed.dll", "msvcr80.dll", "icuuc30.dll", "intl/fbintl.dll", "firebird.conf"] {
        let path = rt.dir.join(f);
        let good = fs::read(&path).unwrap();

        let mut bad = good.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        fs::write(&path, bad).unwrap();
        let err = Fb::load(&rt.dir).err().unwrap_or_else(|| panic!("改动 {f} 后仍能加载"));
        assert!(err.text.contains(f), "错误信息没有指出 {f}: {}", err.text);
        assert!(!engine_is_loaded(), "改动 {f} 后 DLL 仍被加载");

        fs::remove_file(&path).unwrap();
        assert!(Fb::load(&rt.dir).is_err(), "删除 {f} 后仍能加载");
        assert!(!engine_is_loaded(), "删除 {f} 后 DLL 仍被加载");

        fs::write(&path, good).unwrap();
    }
}

#[test]
fn cleanup_keeps_live_runtime() {
    let _guard = serial();
    let live = extract();
    let live_files = entries(&live.dir);
    let run = live.dir.parent().unwrap();
    let worker_name = live.worker_exe().file_name().unwrap().to_owned();

    // 无主目录:一个有锁文件但无人持有,一个在写锁文件之前就中断了。
    let stale = run.join("0".repeat(32));
    fs::create_dir_all(stale.join("intl")).unwrap();
    fs::write(stale.join("fbembed.dll"), b"x").unwrap();
    fs::write(stale.join("in-use.lock"), b"").unwrap();
    let no_lock = run.join("1".repeat(32));
    fs::create_dir_all(&no_lock).unwrap();

    // 界面进程已被强制结束,但它的 worker 还在运行(以挂起方式启动来模拟)。
    let orphan = run.join("2".repeat(32));
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("fbembed.dll"), b"x").unwrap();
    fs::copy(worker_exe(), orphan.join(&worker_name)).unwrap();
    const CREATE_SUSPENDED: u32 = 4;
    let mut child = Command::new(orphan.join(&worker_name))
        .creation_flags(CREATE_SUSPENDED)
        .spawn()
        .unwrap();

    // 不是本工具命名的目录,不碰。
    let foreign = run.join("keep-me");
    fs::create_dir_all(&foreign).unwrap();

    let removed = cleanup_stale();
    let orphan_intact = orphan.join("fbembed.dll").is_file();
    child.kill().unwrap();
    child.wait().unwrap();
    fs::remove_dir(&foreign).expect("清理了不属于本工具的目录");

    assert!(removed.unwrap() >= 2);
    assert!(!stale.exists());
    assert!(!no_lock.exists());
    assert_eq!(entries(&live.dir), live_files);
    assert!(orphan_intact, "worker 仍在运行,目录却被清理");

    // worker 结束后可以清理。系统释放 exe 可能稍有延迟。
    for _ in 0..50 {
        cleanup_stale().unwrap();
        if !orphan.exists() {
            return;
        }
        sleep(Duration::from_millis(100));
    }
    panic!("worker 结束后目录仍未清理");
}

#[test]
fn engine_version_is_2_5_8() {
    let _guard = serial();
    let rt = extract();
    let out = Command::new(rt.worker_exe()).args(["--worker", "selftest"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("V2.5.8.27089"), "{stdout}");
    // 加载的必须是释放出来的那一份,而不是机器上已装的 Firebird。
    let ours = rt.dir.join("fbembed.dll");
    assert!(stdout.contains(ours.to_str().unwrap()), "{stdout}");
}
