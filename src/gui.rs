//! 界面(第一版):选文件,点一次按钮,看结果。

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver},
        Arc,
    },
    thread,
};

use native_windows_gui as nwg;

use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDRETRY, IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONQUESTION, MB_ICONWARNING, MB_RETRYCANCEL, MB_YESNO,
};

use crate::{
    repair::{repair, Outcome, Single, Status, SALVAGING},
    runtime::wide,
};

const TITLE: &str = "Firebird 数据库修复工具";

enum Msg {
    Step(String),
    Done(Result<Outcome, String>),
}

#[derive(Default)]
struct App {
    window: nwg::Window,
    label: nwg::Label,
    path: nwg::TextInput,
    browse: nwg::Button,
    start: nwg::Button,
    bar: nwg::ProgressBar,
    log: nwg::TextBox,
    dialog: nwg::FileDialog,
    notice: nwg::Notice,
    cancel: Arc<AtomicBool>,
    running: RefCell<Option<Receiver<Msg>>>,
    /// 正在询问是否取消。此时先不处理进度和结果,以免两个对话框叠在一起。
    asking: Cell<bool>,
}

pub fn run() {
    if let Err(e) = nwg::init() {
        return eprintln!("{e}");
    }
    let _ = nwg::Font::set_global_family("Segoe UI");
    let _single = match Single::acquire() {
        Ok(single) => single,
        Err(e) => {
            nwg::error_message(TITLE, &e);
            return;
        }
    };
    let app = match build() {
        Ok(app) => Rc::new(app),
        Err(e) => {
            nwg::error_message(TITLE, &format!("无法显示窗口:{e}"));
            return;
        }
    };
    // 把数据库文件拖到程序图标上时,路径作为参数传入。
    if let Some(path) = std::env::args_os().nth(1) {
        app.path.set_text(&path.to_string_lossy());
        app.start.set_enabled(true);
    }
    let ui = app.clone();
    let handler = nwg::full_bind_event_handler(&app.window.handle, move |event, data, handle| match event {
        nwg::Event::OnButtonClick if handle == ui.browse.handle => ui.choose(),
        nwg::Event::OnButtonClick if handle == ui.start.handle => ui.start(),
        nwg::Event::OnNotice if handle == ui.notice.handle => ui.receive(),
        nwg::Event::OnWindowClose if handle == ui.window.handle => ui.close(&data),
        _ => {}
    });
    nwg::dispatch_thread_events();
    nwg::unbind_event_handler(&handler);
}

fn build() -> Result<App, nwg::NwgError> {
    let mut a = App::default();
    nwg::Window::builder()
        .size((640, 420))
        .center(true)
        .title(&format!("{TITLE} {}(试用版)", crate::VERSION))
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX | nwg::WindowFlags::VISIBLE)
        .build(&mut a.window)?;
    nwg::Label::builder()
        .text("请先关闭使用数据库的软件,再选择数据库文件,然后点“开始修复”。")
        .size((610, 24))
        .position((15, 12))
        .parent(&a.window)
        .build(&mut a.label)?;
    nwg::TextInput::builder()
        .size((500, 26))
        .position((15, 42))
        .readonly(true)
        .parent(&a.window)
        .build(&mut a.path)?;
    nwg::Button::builder().text("选择…").size((100, 28)).position((525, 41)).parent(&a.window).build(&mut a.browse)?;
    nwg::Button::builder()
        .text("开始修复")
        .size((610, 44))
        .position((15, 80))
        .enabled(false)
        .parent(&a.window)
        .build(&mut a.start)?;
    nwg::ProgressBar::builder()
        .size((610, 16))
        .position((15, 134))
        .flags(nwg::ProgressBarFlags::VISIBLE | nwg::ProgressBarFlags::MARQUEE)
        .parent(&a.window)
        .build(&mut a.bar)?;
    nwg::TextBox::builder()
        .size((610, 240))
        .position((15, 162))
        .readonly(true)
        .flags(nwg::TextBoxFlags::VISIBLE | nwg::TextBoxFlags::VSCROLL | nwg::TextBoxFlags::AUTOVSCROLL)
        .parent(&a.window)
        .build(&mut a.log)?;
    nwg::FileDialog::builder()
        .title("选择要修复的数据库")
        .action(nwg::FileDialogAction::Open)
        .filters("Firebird 数据库(*.fdb;*.gdb;*.ib)|所有文件(*.*)")
        .build(&mut a.dialog)?;
    nwg::Notice::builder().parent(&a.window).build(&mut a.notice)?;
    Ok(a)
}

impl App {
    fn choose(&self) {
        if self.dialog.run(Some(&self.window)) {
            if let Ok(path) = self.dialog.get_selected_item() {
                self.path.set_text(&path.to_string_lossy());
                self.start.set_enabled(true);
            }
        }
    }

    fn start(&self) {
        let path = PathBuf::from(self.path.text());
        self.log.set_text("");
        self.busy(true);
        self.cancel.store(false, Ordering::Relaxed);
        let (tx, rx) = channel();
        *self.running.borrow_mut() = Some(rx);
        let (cancel, sender) = (self.cancel.clone(), self.notice.sender());
        thread::spawn(move || {
            let progress = |step: &str| {
                let _ = tx.send(Msg::Step(step.into()));
                sender.notice();
            };
            let result = repair(&path, &progress, &cancel);
            let _ = tx.send(Msg::Done(result));
            sender.notice();
        });
    }

    fn receive(&self) {
        if self.asking.get() {
            return;
        }
        loop {
            // 不能在借用期间弹出对话框:对话框运行时还会收到其他事件。
            let msg = match &*self.running.borrow() {
                Some(rx) => rx.try_recv(),
                None => return,
            };
            match msg {
                Ok(Msg::Step(step)) => {
                    if step.starts_with(SALVAGING) {
                        self.log.set_text(without_last_progress(&self.log.text()));
                    }
                    self.log.appendln(&step);
                }
                Ok(Msg::Done(result)) => {
                    *self.running.borrow_mut() = None;
                    self.busy(false);
                    return self.finish(result);
                }
                Err(_) => return,
            }
        }
    }

    fn finish(&self, result: Result<Outcome, String>) {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(e) => {
                self.log.appendln(&format!("没有修复:{e}\r\n原数据库没有改动。"));
                nwg::modal_error_message(&self.window, TITLE, &format!("{e}\n\n原数据库没有改动。"));
                return;
            }
        };
        self.log.appendln(&format!("\r\n{}", outcome.report.replace('\n', "\r\n")));
        self.log.appendln(&format!("报告和日志:{}", outcome.work_dir.display()));
        if outcome.repaired.is_none() {
            match outcome.status {
                Status::Healthy => nwg::modal_info_message(&self.window, TITLE, &outcome.report),
                _ => nwg::modal_error_message(&self.window, TITLE, &outcome.report),
            };
            return;
        }
        // 内容很多时对话框放不下,完整内容在窗口和报告文件中。
        let lines: Vec<_> = outcome.report.lines().collect();
        let mut brief = lines[..lines.len().min(18)].join("\n");
        if lines.len() > 18 {
            brief += &format!("\n……还有 {} 行,请看窗口或 report.txt", lines.len() - 18);
        }
        let partial = outcome.status == Status::Partial;
        let text = format!("{brief}\n\n是否现在启用修复后的数据库?\n原数据库会改名保留,不会删除。");
        // 可能丢失数据时,按回车不会误选“是”。
        let style = MB_YESNO | if partial { MB_ICONWARNING | MB_DEFBUTTON2 } else { MB_ICONQUESTION };
        let kept = outcome.repaired.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        if self.ask(&text, style) != IDYES {
            self.log.appendln(&format!("没有启用。原数据库没有改动,修复后的数据库在:{kept}"));
            return;
        }
        loop {
            match outcome.apply() {
                Ok(backup) => {
                    let text = format!("已启用修复后的数据库。\n原数据库保存为:\n{}", backup.display());
                    self.log.appendln(&text.replace('\n', "\r\n"));
                    nwg::modal_info_message(&self.window, TITLE, &text);
                    return;
                }
                Err(e) => {
                    self.log.appendln(&e.replace('\n', "\r\n"));
                    let text = format!("{e}\n\n可能有备份或杀毒软件占用着文件,可以稍后重试。");
                    if self.ask(&text, MB_RETRYCANCEL | MB_ICONERROR) != IDRETRY {
                        return;
                    }
                }
            }
        }
    }

    fn ask(&self, text: &str, style: u32) -> i32 {
        let (text, title) = (wide(text.as_ref()), wide(TITLE.as_ref()));
        let window = self.window.handle.hwnd().map_or(std::ptr::null_mut(), |h| h.cast());
        // SAFETY: 两个字符串都以 0 结尾,在调用期间有效;窗口句柄属于本线程。
        unsafe { MessageBoxW(window, text.as_ptr(), title.as_ptr(), style) }
    }

    fn close(&self, data: &nwg::EventData) {
        if self.running.borrow().is_none() {
            return nwg::stop_thread_dispatch();
        }
        if let nwg::EventData::OnWindowClose(data) = data {
            data.close(false);
        }
        if self.asking.replace(true) {
            return;
        }
        if self.ask("正在修复。要取消吗?\n原数据库不会改动。", MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) == IDYES {
            self.cancel.store(true, Ordering::Relaxed);
        }
        self.asking.set(false);
        self.receive();
    }

    fn busy(&self, on: bool) {
        self.browse.set_enabled(!on);
        self.start.set_enabled(!on);
        self.start.set_text(if on { "正在修复,请等待…" } else { "开始修复" });
        self.bar.set_marquee(on, 30);
    }
}

/// 最后一行是逐表抢救的进度时去掉它,换成新的:大库要抢救几个小时,每 2 秒就有一行。
fn without_last_progress(text: &str) -> &str {
    let last = text.trim_end().rfind('\n').map_or(0, |i| i + 1);
    if text[last..].starts_with(SALVAGING) { &text[..last] } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_salvage_progress_is_kept() {
        let line = format!("{SALVAGING}ORDERS(第 1 张,共 2 张):已复制 5 条\r\n");
        assert_eq!(without_last_progress(&format!("准备\r\n{line}")), "准备\r\n");
        assert_eq!(without_last_progress(&line), "");
        let done = format!("{line}正在检查\r\n");
        assert_eq!(without_last_progress(&done), done);
        assert_eq!(without_last_progress(""), "");
    }
}
