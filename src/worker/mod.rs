//! 两个 exe 共用的命令行入口。

use std::{
    env,
    io::{self, Write},
    process::{exit, Command},
};

use crate::{
    fb::{loaded_modules, Fb, FbError},
    runtime::{cleanup_stale, wide, Runtime},
};

/// 一条命令的结果:要显示的文本和退出码。
pub struct Finished {
    pub text: String,
    pub code: i32,
}

impl Finished {
    /// 输出文本并退出进程。界面程序可能没有标准输出,写入失败时忽略。
    pub fn exit(self) -> ! {
        let text = self.text.trim_end();
        let _ = if self.code == 0 { writeln!(io::stdout(), "{text}") } else { writeln!(io::stderr(), "{text}") };
        exit(self.code)
    }
}

/// 处理 `--worker <任务>` 和 `--selftest`。没有这两个参数时返回 `None`,由调用者决定做什么。
pub fn command_line() -> Option<Finished> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or_default()).collect();
    match args[..] {
        ["--worker", "selftest"] => Some(finish(report_version())),
        ["--worker", "repair", ref rest @ ..] => crate::repair::worker(rest),
        ["--worker", ..] => Some(Finished { text: format!("未知的任务: {args:?}"), code: 2 }),
        ["--selftest"] => Some(selftest()),
        _ => None,
    }
}

/// 自检:释放运行目录,启动 worker 加载引擎,转达它的输出和退出码,然后清理。
pub fn selftest() -> Finished {
    let run = || -> io::Result<Finished> {
        cleanup_stale()?;
        let rt = Runtime::extract()?;
        let out = Command::new(rt.worker_exe()).args(["--worker", "selftest"]).current_dir(&rt.dir).output()?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text += &String::from_utf8_lossy(&out.stderr);
        if text.is_empty() {
            text = format!("worker 没有输出就退出了({})", out.status);
        }
        Ok(Finished { text, code: out.status.code().unwrap_or(1) })
    };
    run().unwrap_or_else(|e| finish(Err(e.into())))
}

fn finish(result: Result<String, FbError>) -> Finished {
    match result {
        Ok(text) => Finished { text, code: 0 },
        Err(e) => Finished { text: format!("自检失败: {e}"), code: 1 },
    }
}

/// 引擎版本,以及引擎和 C 运行库实际从哪里加载(机器上可能装有别的 Firebird 或 VC++ 运行库)。
fn report_version() -> Result<String, FbError> {
    let exe = env::current_exe()?;
    let dir = exe.parent().expect("exe 有上级目录");
    let fb = Fb::load(dir)?;
    let mut lines = vec![fb.server_version()?];
    for module in loaded_modules() {
        let name = module.file_name().unwrap_or_default().to_ascii_lowercase();
        if name == "fbembed.dll" || name == "msvcr80.dll" {
            lines.push(module.display().to_string());
        }
    }
    Ok(lines.join("\n"))
}

/// 用消息框显示结果。界面完成后删除。
pub fn show(finished: &Finished) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION};
    let icon = if finished.code == 0 { MB_ICONINFORMATION } else { MB_ICONERROR };
    let text = wide(finished.text.as_ref());
    let title = wide("Firebird 数据库修复工具".as_ref());
    // SAFETY: 两个字符串都以 0 结尾,在调用期间有效;窗口句柄允许为空。
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), icon) };
}
