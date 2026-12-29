use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let res = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("app_res.o");
    let status = Command::new("i686-w64-mingw32-windres")
        .args(["--include-dir", "assets", "-i", "assets/app.rc", "-O", "coff", "-o"])
        .arg(&res)
        .status()
        .expect("运行 i686-w64-mingw32-windres 失败");
    assert!(status.success(), "编译 assets/app.rc 失败");
    // 只链接进界面 exe:测试和 CLI 不能要求管理员权限。
    println!("cargo:rustc-link-arg-bin=FbRepair={}", res.display());
}
