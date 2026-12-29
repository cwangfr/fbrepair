//! 修复流程(第一版):复制 → 备份并恢复 → 不行就 mend、完整校验,再备份并恢复 → 仍不行就 sweep 后重试。
//!
//! 原库自始至终不写入:引擎只接触工作目录中的副本。引擎的每一步都在单独的子进程中运行,崩溃或停住时换下一种方法。

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{exit, Child, Command, Stdio},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value as Json};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HANDLE},
    Storage::FileSystem::{GetDiskFreeSpaceExW, ReplaceFileW, FILE_SHARE_DELETE, FILE_SHARE_READ},
    System::{
        Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX},
        JobObjects::*,
        SystemInformation::GetLocalTime,
        Threading::{
            CreateMutexW, GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, TerminateProcess, CREATE_NO_WINDOW,
            IO_COUNTERS,
        },
    },
};

use crate::{
    fb::{
        consts::*,
        db::{attach, sweep, AttachOpts, ErrCounts, Value},
        svc, Fb, FbError,
    },
    header::{support, Header, Support},
    runtime::{cleanup_stale, wide, Runtime},
};

/// 子进程既没有输出,也没有占用处理器或读写文件,超过这个时间就认为已经停住。
const IDLE_LIMIT: Duration = Duration::from_secs(60);

// ---- 子进程一侧 ----

const READ: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: true, no_db_triggers: true };

fn say(v: Json) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}").and_then(|()| out.flush());
}

/// 执行一项引擎操作并退出进程。
pub fn worker(args: &[&str]) -> ! {
    // SAFETY: 只设置本进程的标志:崩溃时直接结束,不弹出系统的错误窗口。
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let code = match job(args) {
        Ok(result) => {
            say(json!({ "done": result }));
            0
        }
        Err(e) => {
            say(json!({ "error": e.to_string() }));
            1
        }
    };
    // 引擎在进程正常退出时会等待约 5 秒。此时连接都已断开、文件都已写完,直接结束。
    // SAFETY: 结束的是当前进程。
    unsafe { TerminateProcess(GetCurrentProcess(), code) };
    exit(code as i32)
}

fn job(args: &[&str]) -> Result<Json, FbError> {
    let exe = std::env::current_exe()?;
    let fb = &Fb::load(exe.parent().expect("exe 有上级目录"))?;
    let mut log = |line: &str| say(json!({ "log": line }));
    match *args {
        ["verify", db] => verify(fb, db, VERIFY_DIAGNOSE),
        ["mend", db] => verify(fb, db, VERIFY_MEND),
        ["sweep", db] => sweep(fb, db).map(|()| Json::Null),
        ["backup", db, fbk, "plain"] => svc::backup(fb, db, fbk, BACKUP_PLAIN, &mut log).map(|()| Json::Null),
        ["backup", db, fbk, "ignore"] => svc::backup(fb, db, fbk, BACKUP_IGNORE_ERRORS, &mut log).map(|()| Json::Null),
        ["restore", fbk, db, owner] => svc::restore(fb, fbk, db, owner, RESTORE_FULL, &mut log).map(|()| Json::Null),
        ["restore-no-index", fbk, db, owner] => {
            svc::restore(fb, fbk, db, owner, RESTORE_FULL | ISC_SPB_RES_DEACTIVATE_IDX, &mut log).map(|()| Json::Null)
        }
        ["info", db] => info(fb, db),
        ["counts", db, skip] => counts(fb, db, skip.parse().unwrap_or(0)),
        ["finish", db, known] => finish(fb, db, &serde_json::from_str::<Vec<String>>(known).unwrap_or_default()),
        _ => Err(io::Error::other(format!("未知的任务: {args:?}")).into()),
    }
}

fn verify(fb: &Fb, path: &str, flags: u8) -> Result<Json, FbError> {
    let db = attach(fb, path, &AttachOpts { user: "SYSDBA", verify: Some(flags), no_gc: false, no_db_triggers: true })?;
    let counts = db.err_counts()?;
    // 修补的结果在断开时才写完。
    db.close()?;
    Ok(serde_json::to_value(counts).expect("计数可以序列化"))
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Bytes(b)) => String::from_utf8_lossy(b).trim_end().to_owned(),
        _ => String::new(),
    }
}

const TABLES: &str = "SELECT RDB$RELATION_NAME FROM RDB$RELATIONS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 \
     AND RDB$VIEW_BLR IS NULL AND RDB$EXTERNAL_FILE IS NULL AND COALESCE(RDB$RELATION_TYPE, 0) = 0 \
     ORDER BY RDB$RELATION_NAME";
/// 外键排在最后:它要用到所引用表的主键索引。
const INACTIVE: &str = "SELECT RDB$INDEX_NAME FROM RDB$INDICES WHERE COALESCE(RDB$INDEX_INACTIVE, 0) <> 0 \
     AND COALESCE(RDB$SYSTEM_FLAG, 0) = 0 \
     ORDER BY CASE WHEN RDB$FOREIGN_KEY IS NULL THEN 0 ELSE 1 END, RDB$INDEX_NAME";

fn info(fb: &Fb, path: &str) -> Result<Json, FbError> {
    let db = attach(fb, path, &READ)?;
    let list = |sql| Ok::<_, FbError>(db.query(sql, &[])?.iter().map(|r| text(r.first())).collect::<Vec<_>>());
    Ok(json!({
        "shadow": !db.query("SELECT RDB$FILE_NAME FROM RDB$FILES WHERE RDB$SHADOW_NUMBER > 0", &[])?.is_empty(),
        "owner": list("SELECT RDB$OWNER_NAME FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'RDB$DATABASE'")?.pop(),
        "tables": list(TABLES)?,
        "inactive": list(INACTIVE)?,
    }))
}

fn counts(fb: &Fb, path: &str, skip: usize) -> Result<Json, FbError> {
    let db = attach(fb, path, &READ)?;
    let dialect = db.dialect()?;
    for row in db.query(TABLES, &[])?.iter().skip(skip) {
        let name = text(row.first());
        let ident = if dialect == 1 { name.clone() } else { format!("\"{}\"", name.replace('"', "\"\"")) };
        match db.query(&format!("SELECT COUNT(*) FROM {ident}"), &[]) {
            Ok(rows) => match rows.first().and_then(|r| r.first()) {
                Some(Value::Int(n)) => say(json!({ "table": name, "rows": n })),
                _ => say(json!({ "table": name, "rows": null })),
            },
            Err(e) => {
                say(json!({ "table": name, "rows": null, "log": e.to_string() }));
                // 引擎内部错误之后这个进程不可再用,连断开连接都可能停住。
                if e.is_bugcheck() {
                    exit(3);
                }
            }
        }
    }
    Ok(Json::Null)
}

/// 让新库联机,重建没有建成的索引。返回仍然建不成的索引。`known` 是原库中本来就停用的索引。
fn finish(fb: &Fb, path: &str, known: &[String]) -> Result<Json, FbError> {
    // 已经联机时引擎可能报错;是否真的联机由调用者看文件头。
    let online = svc::bring_online(fb, path);
    let db = attach(fb, path, &READ)?;
    let dialect = db.dialect()?;
    let mut failed = Vec::new();
    for row in db.query(INACTIVE, &[])? {
        let name = text(row.first());
        if known.contains(&name) {
            continue;
        }
        let ident = if dialect == 1 { name.clone() } else { format!("\"{}\"", name.replace('"', "\"\"")) };
        if let Err(e) = db.exec(&format!("ALTER INDEX {ident} ACTIVE")) {
            say(json!({ "log": format!("索引 {name}: {e}") }));
            failed.push(name);
        }
    }
    db.close()?;
    Ok(json!({ "failed": failed, "online": online.err().map(|e| e.to_string()) }))
}

// ---- 主程序一侧 ----

/// 一次只允许运行一个修复。
pub struct Single(HANDLE);

impl Single {
    pub fn acquire() -> Result<Single, String> {
        let name = wide("Global\\FbRepair-single".as_ref());
        // SAFETY: 名称以 0 结尾;安全属性允许为空。
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        // SAFETY: 只读取本线程的错误码。
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let single = Single(handle);
        if handle.is_null() || exists {
            return Err("修复工具已经在运行,请不要重复打开。".into());
        }
        Ok(single)
    }
}

impl Drop for Single {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 句柄由 CreateMutexW 给出,只关闭一次。
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status {
    /// 没有发现损坏,不需要替换。
    Healthy,
    /// 只有索引损坏,数据完整。
    Fixed,
    /// 得到了可用的新库,但可能丢失部分数据,需要人决定。
    Partial,
    Failed,
}

pub struct Outcome {
    pub status: Status,
    /// 给操作人员看的说明。
    pub report: String,
    /// 修复后的数据库。
    pub repaired: Option<PathBuf>,
    pub work_dir: PathBuf,
    original: PathBuf,
    stamp: String,
    /// 锁住原库:在替换之前,其他程序不能写入。
    _lock: File,
}

/// 每一步的说明。
pub type Progress<'a> = &'a dyn Fn(&str);

struct Ctx<'a> {
    rt: &'a Runtime,
    log: File,
    progress: Progress<'a>,
    cancel: &'a AtomicBool,
}

const CANCELLED: &str = "已取消";

pub fn stamp() -> String {
    let mut t = unsafe { std::mem::zeroed() };
    // SAFETY: t 是有效的输出变量。
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

struct Snapshot {
    info: Option<Json>,
    /// 表 → 行数,读不出来时为 None。
    rows: BTreeMap<String, Option<i64>>,
}

struct Candidate {
    path: PathBuf,
    rows: BTreeMap<String, Option<i64>>,
    failed_indexes: Vec<String>,
}

impl Candidate {
    fn total(&self) -> i64 {
        self.rows.values().flatten().sum()
    }
}

/// 修复 `original`。返回 `Err` 表示没能开始(例如数据库正在使用),此时没有留下任何文件。
pub fn repair(original: &Path, progress: Progress, cancel: &AtomicBool) -> Result<Outcome, String> {
    progress("正在检查数据库文件…");
    // 其他程序打开着数据库时(Firebird 总是以写方式打开),这里会失败。允许改名,最后替换时要用。
    let mut lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(original)
        .map_err(|e| match e.raw_os_error() {
            Some(32 | 33) => "数据库正在使用。请先关闭使用它的软件(所有电脑上的),并停止 Firebird 服务,再重试。".into(),
            _ => format!("打不开数据库文件:{e}"),
        })?;
    let size = lock.metadata().map_err(|e| e.to_string())?.len();
    let mut first = Vec::new();
    (&mut lock).take(1024).read_to_end(&mut first).map_err(|e| format!("读取数据库文件失败:{e}"))?;
    let header = Header::parse(&first)
        .map_err(|_| "这个文件不是 Firebird 数据库,或者文件开头已经损坏,本工具处理不了。".to_owned())?;
    let old = match support(&header) {
        Support::Unsupported(why) => return Err(why.into()),
        Support::OldOds => true,
        Support::Full => false,
    };

    let parent = original.parent().ok_or("请选择数据库文件的完整路径")?;
    let need = size.saturating_mul(3) + (100 << 20);
    let free = free_space(parent).map_err(|e| format!("查询磁盘空间失败:{e}"))?;
    if free < need {
        return Err(format!("磁盘空间不足:需要 {} MB,只剩 {} MB。", need >> 20, free >> 20));
    }
    let _ = cleanup_stale();
    let rt = Runtime::extract().map_err(|e| format!("准备运行环境失败:{e}"))?;
    let stamp = stamp();
    let work_dir = parent.join(format!("FbRepair-{stamp}"));
    fs::create_dir(&work_dir).map_err(|e| format!("创建工作目录失败:{e}"))?;
    let log = File::create(work_dir.join("log.txt"))
        .and_then(|mut f| f.write_all("\u{feff}".as_bytes()).map(|()| f))
        .map_err(|e| format!("创建日志失败:{e}"))?;
    let mut ctx = Ctx { rt: &rt, log, progress, cancel };

    let result = ctx.run(&mut lock, size, &work_dir, &header);
    for name in ["work.fdb", "level1.fbk", "level2.fbk"] {
        let _ = fs::remove_file(work_dir.join(name));
    }
    match result {
        Ok((status, mut report, repaired)) => {
            if old && repaired.is_some() {
                report.push_str("\n注意:原库的格式较旧,修复后变为 Firebird 2.5 格式。请确认现场使用的是 Firebird 2.5。\n");
            }
            let _ = fs::write(work_dir.join("report.txt"), format!("\u{feff}{report}").replace('\n', "\r\n"));
            Ok(Outcome { status, report, repaired, work_dir, original: original.into(), stamp, _lock: lock })
        }
        Err(e) => {
            // 取消或无法继续:原库没有改动,去掉工作文件,只留日志。
            for name in ["level1.fdb", "level2.fdb"] {
                let _ = fs::remove_file(work_dir.join(name));
            }
            if e == CANCELLED {
                drop(ctx);
                let _ = fs::remove_dir_all(&work_dir);
            }
            Err(e)
        }
    }
}

impl Ctx<'_> {
    fn note(&mut self, line: &str) {
        let _ = writeln!(self.log, "{line}\r");
    }

    fn step(&mut self, line: &str) {
        (self.progress)(line);
        self.note(&format!("== {} {line}", stamp()));
    }

    fn run(
        &mut self,
        original: &mut File,
        size: u64,
        dir: &Path,
        header: &Header,
    ) -> Result<(Status, String, Option<PathBuf>), String> {
        let file = |name: &str| dir.join(name).to_str().map(str::to_owned).ok_or("路径中有无法识别的字符".to_owned());
        let work = file("work.fdb")?;

        self.step("正在复制数据库(原文件不会改动)…");
        self.copy(original, size, &work)?;

        self.step("正在读取表和记录数…");
        let base = self.snapshot(&work)?;
        if base.info.as_ref().is_some_and(|i| i["shadow"] == true) {
            return Err("这个数据库带有影子文件,本工具处理不了,请联系技术人员。".into());
        }
        self.step("正在检查损坏情况…");
        let errors = self.verify("verify", &work)?;

        self.step("正在尝试直接备份并恢复…");
        let mut best = self.level(&work, &file("level1.fbk")?, &file("level1.fdb")?, "plain", &base)?;
        let _ = fs::remove_file(dir.join("level1.fbk"));

        if !best.as_ref().is_some_and(|c| complete(&base, c)) {
            self.step("直接备份不完整,正在修补数据库(mend)…");
            // 从原库重新复制:前面的步骤可能已经改动了副本。
            self.copy(original, size, &work)?;
            let mut last = u32::MAX;
            for _ in 0..3 {
                self.call(&["mend", &work])?.ok();
                self.step("正在完整校验(validate full)…");
                match self.verify("verify", &work)? {
                    Some(e) if e.total() > 0 && e.total() < last => last = e.total(),
                    _ => break,
                }
            }
            self.step("正在备份并恢复修补后的数据库…");
            let (fbk, fdb) = (file("level2.fbk")?, file("level2.fdb")?);
            let mut second = self.level(&work, &fbk, &fdb, "ignore", &base)?;
            if second.is_none() {
                self.step("备份仍然失败,正在清理(sweep)后重试…");
                self.call(&["sweep", &work])?.ok();
                second = self.level(&work, &fbk, &fdb, "ignore", &base)?;
            }
            best = match (best, second) {
                (Some(a), Some(b)) => Some(if b.total() > a.total() { b } else { a }),
                (a, b) => a.or(b),
            };
        }

        let Some(best) = best else {
            let report = "修复失败:直接备份、修补后备份、清理后重试都没有成功。\n原数据库没有改动。\
                          请把工作目录中的“log.txt”交给技术人员。\n";
            return Ok((Status::Failed, report.into(), None));
        };
        // 不采用的那一份占空间,删掉。
        for name in ["level1.fdb", "level2.fdb"] {
            if best.path != dir.join(name) {
                let _ = fs::remove_file(dir.join(name));
            }
        }
        self.step("正在检查修复后的数据库…");
        let clean = self.verify("verify", best.path.to_str().unwrap_or_default())?.is_some_and(|e| e.total() == 0);
        let whole = complete(&base, &best) && best.failed_indexes.is_empty() && clean;
        let status = match errors {
            Some(e) if whole && e.total() == 0 => Status::Healthy,
            Some(e) if whole && e.index_only() => Status::Fixed,
            _ => Status::Partial,
        };
        let mut report = report(status, &base, errors, &best, clean);
        if best.path == dir.join("level2.fdb") {
            report.push_str("数据库经过修补,损坏位置附近的长文本、图片等内容也可能丢失,不体现在记录数上。\n");
        }
        let new = Header::parse(&read_head(&best.path)?).map_err(|_| "修复后的数据库文件头不正确")?;
        if new.forced_writes() != header.forced_writes() {
            report.push_str("\n注意:“强制写入”设置与原库不同。\n");
        }
        if status == Status::Healthy {
            let _ = fs::remove_file(&best.path);
            return Ok((status, report, None));
        }
        Ok((status, report, Some(best.path)))
    }

    /// 备份 `work`,恢复成 `fdb`,让它联机并统计行数。得不到可用的新库时返回 None。
    fn level(&mut self, work: &str, fbk: &str, fdb: &str, mode: &str, base: &Snapshot) -> Result<Option<Candidate>, String> {
        let _ = fs::remove_file(fbk);
        let _ = fs::remove_file(fdb);
        if self.call(&["backup", work, fbk, mode])?.is_err() {
            return Ok(None);
        }
        let known = |key: &str| base.info.as_ref().map(|i| i[key].clone()).unwrap_or_default();
        let owner = known("owner").as_str().filter(|o| !o.is_empty()).unwrap_or("SYSDBA").to_owned();
        if self.call(&["restore", fbk, fdb, &owner])?.is_err() {
            // 重复的主键等会让整个恢复失败:先不建索引,之后由 finish 逐个建,建不成的写进报告。
            let _ = fs::remove_file(fdb);
            if self.call(&["restore-no-index", fbk, fdb, &owner])?.is_err() {
                let _ = fs::remove_file(fdb);
                return Ok(None);
            }
        }
        let inactive = match known("inactive") {
            Json::Null => "[]".into(),
            list => list.to_string(),
        };
        let finished = self.call(&["finish", fdb, &inactive])?;
        let header = Header::parse(&read_head(Path::new(fdb))?);
        let (Ok(finished), Ok(header)) = (finished, header) else { return Ok(None) };
        if header.shutdown() {
            self.note("恢复出的数据库仍处于离线状态,不采用");
            return Ok(None);
        }
        let failed_indexes = serde_json::from_value(finished["failed"].clone()).unwrap_or_default();
        let snap = self.snapshot(fdb)?;
        if snap.info.is_none() {
            return Ok(None);
        }
        Ok(Some(Candidate { path: fdb.into(), rows: snap.rows, failed_indexes }))
    }

    /// 错误个数。损坏严重时引擎连校验都做不了,返回 None。
    fn verify(&mut self, job: &str, path: &str) -> Result<Option<ErrCounts>, String> {
        let counts: Option<ErrCounts> = self.call(&[job, path])?.ok().and_then(|v| serde_json::from_value(v).ok());
        self.note(&format!("校验结果: {counts:?}"));
        Ok(counts)
    }

    fn snapshot(&mut self, path: &str) -> Result<Snapshot, String> {
        let Ok(info) = self.call(&["info", path])? else { return Ok(Snapshot { info: None, rows: BTreeMap::new() }) };
        let tables: Vec<String> = serde_json::from_value(info["tables"].clone()).unwrap_or_default();
        let mut rows = BTreeMap::new();
        let mut at = 0;
        while at < tables.len() {
            let mut seen = Vec::new();
            let result = self.spawn(&["counts", path, &at.to_string()], &mut |v| {
                if v.get("table").is_some() {
                    seen.push(v["rows"].as_i64());
                }
            })?;
            for n in seen.iter() {
                if let Some(name) = tables.get(at) {
                    rows.insert(name.clone(), *n);
                    at += 1;
                }
            }
            if result.is_ok() {
                break;
            }
            // 在某个表上崩溃、停住,没来得及报告:跳过它。
            if seen.last() != Some(&None) {
                if let Some(name) = tables.get(at) {
                    rows.insert(name.clone(), None);
                    at += 1;
                }
            }
        }
        for name in tables {
            rows.entry(name).or_insert(None);
        }
        Ok(Snapshot { info: Some(info), rows })
    }

    fn copy(&mut self, from: &mut File, size: u64, to: &str) -> Result<(), String> {
        use io::Seek;
        let fail = |e: io::Error| format!("复制数据库失败(磁盘可能有坏道或空间不足):{e}");
        from.rewind().map_err(fail)?;
        let mut out = File::create(to).map_err(fail)?;
        let mut buf = vec![0; 1 << 20];
        let mut done = 0u64;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let n = from.read(&mut buf).map_err(fail)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(fail)?;
            done += n as u64;
        }
        if done != size {
            return Err(format!("复制数据库失败:应有 {size} 字节,只读到 {done} 字节"));
        }
        out.sync_all().map_err(fail)
    }

    fn call(&mut self, args: &[&str]) -> Result<Result<Json, String>, String> {
        self.spawn(args, &mut |_| ())
    }

    /// 在子进程中执行一项操作。外层的 Err 表示用户取消;内层的 Err 表示这项操作失败。
    fn spawn(&mut self, args: &[&str], on: &mut dyn FnMut(&Json)) -> Result<Result<Json, String>, String> {
        self.note(&format!("-- {args:?}"));
        let result = self.spawn_inner(args, on);
        if let Ok(Err(e)) = &result {
            self.note(&format!("失败: {e}"));
        }
        result
    }

    fn spawn_inner(&mut self, args: &[&str], on: &mut dyn FnMut(&Json)) -> Result<Result<Json, String>, String> {
        let child = Command::new(self.rt.worker_exe())
            .args(["--worker", "repair"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let mut child = match child {
            Ok(child) => Guard::new(child),
            Err(e) => return Ok(Err(format!("启动子进程失败: {e}"))),
        };
        let out = BufReader::new(child.0.stdout.take().expect("标准输出已重定向"));
        let (tx, rx) = channel();
        thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut result = Err("引擎崩溃,没有给出结果".to_owned());
        let (mut activity, mut since) = (child.activity(), Instant::now());
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(line) => {
                    since = Instant::now();
                    let Ok(v) = serde_json::from_str::<Json>(&line) else { continue };
                    if let Some(text) = v["log"].as_str() {
                        self.note(text);
                    }
                    if let Some(done) = v.get("done") {
                        result = Ok(done.clone());
                    } else if let Some(e) = v["error"].as_str() {
                        result = Err(e.to_owned());
                    }
                    on(&v);
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    let now = child.activity();
                    if now != activity {
                        (activity, since) = (now, Instant::now());
                    } else if since.elapsed() > IDLE_LIMIT {
                        // 已给出结果、只是退出时停住的,结果仍然有效。
                        return Ok(result.map_err(|_| "引擎停住,没有响应".into()));
                    }
                }
            }
        }
        match child.0.wait() {
            Ok(_) => Ok(result),
            Err(e) => Ok(Err(e.to_string())),
        }
    }
}

/// 子进程:Drop 时结束它。放在作业对象中,主程序意外退出时系统会一并结束它。
struct Guard(Child, HANDLE);

impl Guard {
    fn new(child: Child) -> Guard {
        // SAFETY: 参数允许为空;结构体大小如实传入;子进程句柄在 child 存在期间有效。
        // 作业对象只是额外保护,失败时忽略。
        let job = unsafe {
            let job = CreateJobObjectW(null(), null());
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            );
            AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE);
            job
        };
        Guard(child, job)
    }

    /// 占用的处理器时间和读写次数,用来判断是否停住。
    fn activity(&self) -> (u64, u64, u64) {
        let handle = self.0.as_raw_handle() as HANDLE;
        // SAFETY: 句柄有效;各输出变量有效。
        unsafe {
            let mut t: [FILETIME; 4] = std::mem::zeroed();
            let [a, b, kernel, user] = &mut t;
            GetProcessTimes(handle, a, b, kernel, user);
            let mut io: IO_COUNTERS = std::mem::zeroed();
            GetProcessIoCounters(handle, &mut io);
            let time = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
            (time(kernel) + time(user), io.ReadOperationCount, io.WriteOperationCount)
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        if !self.1.is_null() {
            // SAFETY: 句柄由 CreateJobObjectW 给出,只关闭一次。
            unsafe { CloseHandle(self.1) };
        }
    }
}

fn read_head(path: &Path) -> Result<Vec<u8>, String> {
    let mut head = Vec::new();
    let result = File::open(path).and_then(|f| f.take(1024).read_to_end(&mut head));
    result.map(|_| head).map_err(|e| format!("读取 {} 失败:{e}", path.display()))
}

fn free_space(dir: &Path) -> io::Result<u64> {
    let mut free = 0;
    // SAFETY: 路径以 0 结尾;不需要的输出允许为空。
    match unsafe { GetDiskFreeSpaceExW(wide(dir.as_os_str()).as_ptr(), &mut free, null_mut(), null_mut()) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(free),
    }
}

/// 每个表都读得出来,而且行数不少于原库。
fn complete(base: &Snapshot, c: &Candidate) -> bool {
    base.info.is_some()
        && base.rows.iter().all(|(t, n)| match (n, c.rows.get(t)) {
            (Some(n), Some(Some(m))) => m >= n,
            _ => false,
        })
}

fn report(status: Status, base: &Snapshot, errors: Option<ErrCounts>, best: &Candidate, clean: bool) -> String {
    let mut out = String::from(match status {
        Status::Healthy => "没有发现损坏,数据库不需要修复,原文件没有改动。\n如果软件仍然报错,问题可能不在数据库文件。\n",
        Status::Fixed => "修复成功:只有索引损坏,已经重建。每个表的记录数都与原库一致。\n",
        _ => "已得到可以使用的数据库,但原库的数据有损坏,请查看下面的情况再决定是否启用。\n",
    });
    match errors {
        Some(e) => out += &format!("原库校验错误:共 {} 处,其中索引 {} 处。\n", e.total(), e.index),
        None => out += "原库损坏较重,无法完成校验。\n",
    }
    if base.info.is_none() {
        out += "\n原库的表清单读不出来,无法确认丢失了哪些数据。\n";
    }
    let mut same = 0;
    for (table, n) in &base.rows {
        match (n, best.rows.get(table).copied().flatten()) {
            (Some(n), Some(m)) if m >= *n => same += 1,
            (Some(n), Some(m)) => out += &format!("表 {table}:原有 {n} 条,修复后 {m} 条,少 {} 条\n", n - m),
            (Some(n), None) => out += &format!("表 {table}:原有 {n} 条,修复后读不出来\n"),
            (None, Some(m)) => out += &format!("表 {table}:原有条数无法统计,修复后 {m} 条,可能有丢失\n"),
            (None, None) => out += &format!("表 {table}:没有救回来\n"),
        }
    }
    out += &format!("记录数一致的表:{same} 个;修复后共 {} 条记录。\n", best.total());
    if !best.failed_indexes.is_empty() {
        out += &format!(
            "以下索引没有建成(可能有重复或缺失的数据,主键、外键检查会失效):{}\n",
            best.failed_indexes.join("、")
        );
    }
    if !clean {
        out += "修复后的数据库校验没有通过,请谨慎使用。\n";
    }
    out
}

impl Outcome {
    /// 用修复后的数据库替换原库。原库改名保留在同一目录,返回它的新路径。
    pub fn apply(self) -> Result<PathBuf, String> {
        let new = self.repaired.as_ref().ok_or("没有可以启用的数据库")?;
        let stem = self.original.file_stem().unwrap_or_default().to_string_lossy();
        let ext = self.original.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let backup = self.original.with_file_name(format!("{stem}.original-{}{ext}", self.stamp));
        if backup.exists() {
            return Err(format!("{} 已经存在", backup.display()));
        }
        File::options().write(true).open(new).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
        let [a, b, c] = [&self.original, new, &backup].map(|p| wide(p.as_os_str()));
        // SAFETY: 三个路径都以 0 结尾;保留参数按文档传空。
        let ok = unsafe { ReplaceFileW(a.as_ptr(), b.as_ptr(), c.as_ptr(), 0, null(), null()) };
        if ok == 0 {
            let e = io::Error::last_os_error();
            // 第二次改名失败时原库已经改名,改回去。
            if !self.original.exists() && backup.exists() {
                fs::rename(&backup, &self.original)
                    .map_err(|e2| format!("替换失败:{e};原库现在的名字是 {},改回原名也失败:{e2}", backup.display()))?;
            }
            return Err(format!("替换失败:{e}。原数据库没有改动。"));
        }
        Ok(backup)
    }
}
