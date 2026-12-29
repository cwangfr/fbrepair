//! 界面(第一版):选文件,点一次按钮,看结果。

use std::{
    cell::RefCell,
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

use crate::repair::{repair, Outcome, Single, Status};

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
        loop {
            // 不能在借用期间弹出对话框:对话框运行时还会收到其他事件。
            let msg = match &*self.running.borrow() {
                Some(rx) => rx.try_recv(),
                None => return,
            };
            match msg {
                Ok(Msg::Step(step)) => self.log.appendln(&step),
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
        // 表很多时对话框放不下,完整内容在窗口和报告文件中。
        let brief: String = outcome.report.lines().take(18).collect::<Vec<_>>().join("\n");
        let partial = outcome.status == Status::Partial;
        let choice = nwg::modal_message(
            &self.window,
            &nwg::MessageParams {
                title: TITLE,
                content: &format!("{brief}\n\n是否现在启用修复后的数据库?\n原数据库会改名保留,不会删除。"),
                buttons: nwg::MessageButtons::YesNo,
                icons: if partial { nwg::MessageIcons::Warning } else { nwg::MessageIcons::Question },
            },
        );
        if choice != nwg::MessageChoice::Yes {
            let kept = outcome.repaired.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
            self.log.appendln(&format!("没有启用。原数据库没有改动,修复后的数据库在:{kept}"));
            return;
        }
        match outcome.apply() {
            Ok(backup) => {
                let text = format!("已启用修复后的数据库。\n原数据库保存为:\n{}", backup.display());
                self.log.appendln(&text.replace('\n', "\r\n"));
                nwg::modal_info_message(&self.window, TITLE, &text);
            }
            Err(e) => {
                self.log.appendln(&e);
                nwg::modal_error_message(&self.window, TITLE, &e);
            }
        }
    }

    fn close(&self, data: &nwg::EventData) {
        if self.running.borrow().is_none() {
            return nwg::stop_thread_dispatch();
        }
        if let nwg::EventData::OnWindowClose(data) = data {
            data.close(false);
        }
        let choice = nwg::modal_message(
            &self.window,
            &nwg::MessageParams {
                title: TITLE,
                content: "正在修复。要取消吗?\n原数据库不会改动。",
                buttons: nwg::MessageButtons::YesNo,
                icons: nwg::MessageIcons::Question,
            },
        );
        if choice == nwg::MessageChoice::Yes {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn busy(&self, on: bool) {
        self.browse.set_enabled(!on);
        self.start.set_enabled(!on);
        self.start.set_text(if on { "正在修复,请等待…" } else { "开始修复" });
        self.bar.set_marquee(on, 30);
    }
}
