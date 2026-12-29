//! 各集成测试共用的部分。每个测试程序只用到其中一些。
#![allow(dead_code)]

pub mod corrupt;
pub mod fixture;
pub mod states;

use std::{env, fs, path::PathBuf, process, sync::OnceLock};

use fbrepair::{
    fb::{
        db::{attach, AttachOpts, Db, ErrCounts},
        Fb,
    },
    runtime::{cleanup_stale, Runtime},
};

/// 引擎加载后不能卸载,环境变量也属于整个进程,所以各测试共用一份。
/// 运行目录在进程结束后才能删除,由下次运行清理。
///
/// 测试启动的子进程要用引擎时,必须共用这个运行目录,见 `Fb::load`。
pub fn engine() -> &'static (Runtime, Fb) {
    static ENGINE: OnceLock<(Runtime, Fb)> = OnceLock::new();
    ENGINE.get_or_init(|| {
        cleanup_stale().unwrap();
        let rt = Runtime::extract().unwrap();
        let fb = Fb::load(&rt.dir).unwrap();
        (rt, fb)
    })
}

/// 一个测试专用的临时目录。
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Dir {
        let dir = env::temp_dir().join(format!("fbrepair-test-{}-{name}", process::id()));
        // Wine 中进程号会重复,上次失败的运行可能留下同名目录。
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    pub fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let result = fs::remove_dir_all(&self.0);
        // 文件仍被占用说明有句柄没有释放。
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}

pub const SYSDBA: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: false, no_db_triggers: false };

pub fn open(path: &str) -> Db<'static> {
    attach(&engine().1, path, &SYSDBA).unwrap()
}

/// 引擎的完整校验(校验每条记录和每个 BLOB),不改动文件。
pub fn validate(path: &str) -> ErrCounts {
    // isc_dpb_verify 的 pages、records、no_update。
    let full = AttachOpts { verify: Some(1 | 2 | 16), ..SYSDBA };
    attach(&engine().1, path, &full).unwrap().err_counts().unwrap()
}
