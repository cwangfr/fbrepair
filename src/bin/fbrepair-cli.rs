//! 命令行版本:`fbrepair-cli repair <数据库> [--apply]`,供测试和批处理使用。

fn main() {
    #[cfg(windows)]
    if let Some(finished) = fbrepair::worker::command_line() {
        finished.exit();
    }
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let [cmd, path, rest @ ..] = &args[..] {
            if cmd == "repair" {
                std::process::exit(repair(path, rest.iter().any(|a| a == "--apply")));
            }
        }
    }
    println!("{}", fbrepair::VERSION);
}

/// 退出码:0 没有损坏或已修复,1 部分数据可能丢失,2 失败或没有开始。
#[cfg(windows)]
fn repair(path: &str, apply: bool) -> i32 {
    use fbrepair::repair::{repair, Single, Status};
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let progress = |step: &str| {
        println!("{step}");
        // 测试用:走到指定的步骤时取消。
        #[cfg(feature = "test-hooks")]
        if std::env::var("FBREPAIR_CANCEL_AT").is_ok_and(|at| step.contains(&at)) {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let result = Single::acquire().and_then(|_single| repair(path.as_ref(), &progress, &cancel));
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("没有修复:{e}");
            return 2;
        }
    };
    println!("{:?}\n{}", outcome.status, outcome.report);
    let code = match outcome.status {
        Status::Healthy | Status::Fixed => 0,
        Status::Partial => 1,
        Status::Failed => 2,
    };
    if apply && outcome.repaired.is_some() {
        match outcome.apply() {
            Ok(backup) => println!("原库保存为 {}", backup.display()),
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    }
    code
}
