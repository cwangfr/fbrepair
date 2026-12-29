use std::{env, fmt::Write, fs, path::PathBuf, process::Command};

use sha2::{Digest, Sha256};

fn main() {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=vendor/SHA256SUMS");
    println!("cargo:rerun-if-changed=vendor/fb258");
    // 引擎文件和资源只用于 Windows 目标;原生 Linux 测试不需要它们。
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    embed_engine(&out);

    let res = out.join("app_res.o");
    let status = Command::new("i686-w64-mingw32-windres")
        .args(["--include-dir", "assets", "-i", "assets/app.rc", "-O", "coff", "-o"])
        .arg(&res)
        .status()
        .expect("运行 i686-w64-mingw32-windres 失败");
    assert!(status.success(), "编译 assets/app.rc 失败");
    // 只链接进界面 exe:测试和 CLI 不能要求管理员权限。
    println!("cargo:rustc-link-arg-bin=FbRepair={}", res.display());
}

/// 按 vendor/SHA256SUMS 逐个校验引擎文件,生成 `EMBEDDED` 表供 runtime.rs 使用。
fn embed_engine(out: &std::path::Path) {
    let vendor = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR")).join("vendor");
    let sums = fs::read_to_string(vendor.join("SHA256SUMS")).expect("读取 vendor/SHA256SUMS 失败");
    let mut code = String::from("static EMBEDDED: &[Embedded] = &[\n");
    for line in sums.lines() {
        let (hash, name) = line.split_once("  ").expect("vendor/SHA256SUMS 格式不对");
        let path = vendor.join(name);
        let data = fs::read(&path)
            .unwrap_or_else(|e| panic!("缺少引擎文件 vendor/{name}({e})。请先运行 scripts/fetch-firebird.sh"));
        let actual = Sha256::digest(&data);
        assert!(
            format!("{actual:x}") == hash,
            "vendor/{name} 与 vendor/SHA256SUMS 不符。请重新运行 scripts/fetch-firebird.sh"
        );
        let name = name.strip_prefix("fb258/").expect("vendor/SHA256SUMS 中的路径应以 fb258/ 开头");
        writeln!(
            code,
            "    Embedded {{ name: {name:?}, sha256: {:?}, data: include_bytes!({path:?}) }},",
            actual.as_slice()
        )
        .unwrap();
    }
    code.push_str("];\n");
    fs::write(out.join("embedded.rs"), code).expect("写入 embedded.rs 失败");
}
