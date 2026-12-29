//! 修复流程(第一版):复制 → 备份并恢复 → 不行就 mend、完整校验,再备份并恢复 → 仍不行就 sweep 后重试
//! → 还没有救全就逐表抢救(见 `salvage`)。
//!
//! 原库自始至终不写入:引擎只接触工作目录中的副本。引擎的每一步都在单独的子进程中运行,崩溃或停住时换下一种方法。

use std::{
    cmp::{Ordering as CmpOrdering, Reverse},
    collections::{BTreeMap, BTreeSet},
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
    Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, FILETIME, HANDLE, LUID,
    },
    Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, PrivilegeCheck, LUID_AND_ATTRIBUTES, PRIVILEGE_SET,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    },
    Storage::FileSystem::{GetDiskFreeSpaceExW, ReplaceFileW, FILE_SHARE_DELETE, FILE_SHARE_READ},
    System::{
        Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX},
        JobObjects::*,
        RemoteDesktop::ProcessIdToSessionId,
        SystemInformation::GetLocalTime,
        Threading::{
            CreateMutexW, GetCurrentProcess, GetCurrentProcessId, GetProcessIoCounters, GetProcessTimes, OpenEventW,
            OpenProcessToken, TerminateProcess, CREATE_NO_WINDOW, IO_COUNTERS, SYNCHRONIZATION_SYNCHRONIZE,
        },
    },
};

use crate::{
    census::{census, last_transaction, renew_header, Census},
    fb::{
        consts::*,
        db::{attach, create, sweep, AttachOpts, Db, ErrCounts, Value},
        svc, Fb, FbError,
    },
    header::{support, Header, Support},
    pointer::{rebuild, Rebuilt, FIRST_USER_TABLE},
    runtime::{cleanup_stale, wide, Runtime},
    salvage::{salvage, write_index, Salvage, TableSalvage, REJECTED},
};

/// 子进程既没有输出,也没有占用处理器或读写文件,超过这个时间就认为已经停住。
/// 系统把大量缓存写入慢速磁盘时,也会很久看不到变化,所以不能太短。
pub(crate) const IDLE_LIMIT: Duration = Duration::from_secs(300);
/// 占用着处理器,但没有输出也没有读写文件:可能陷入了死循环。大库在内存中排序也会这样,所以多等一些。
const SPIN_LIMIT: Duration = Duration::from_secs(600);
/// 试运行引擎的时限。
/// 旧电脑上杀毒软件会先扫描刚释放的引擎文件。
const PROBE_LIMIT: Duration = Duration::from_secs(90);
/// 逐个读取表时,停住这么多次之后其余的不再尝试。
const MAX_STALLS: u32 = 3;

const BUSY: &str = "这台电脑上有另一个程序正在使用 Firebird。\n\
                    请停止 Firebird 服务,关闭其他使用 Firebird 的软件(包括使用别的数据库的),再重试。";
pub(crate) const STALLED: &str = "引擎停住,没有响应";

/// 测试时可以缩短时限。
fn limit(name: &str, default: Duration) -> Duration {
    if cfg!(feature = "test-hooks") {
        if let Some(secs) = std::env::var(name).ok().and_then(|v| v.parse().ok()) {
            return Duration::from_secs(secs);
        }
    }
    default
}

// ---- 子进程一侧 ----

pub(crate) const READ: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: true, no_db_triggers: true };

pub(crate) fn say(v: Json) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}").and_then(|()| out.flush());
}

/// 执行一项引擎操作并退出进程。
pub fn worker(args: &[&str]) -> ! {
    // SAFETY: 只设置本进程的标志:崩溃时直接结束,不弹出系统的错误窗口。
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let code = match choose_namespace().and_then(|()| job(args)) {
        Ok(result) => {
            say(json!({ "done": result }));
            0
        }
        Err(e) => {
            say(json!({ "error": e.to_string() }));
            1
        }
    };
    die(code)
}

/// 立即结束进程。引擎在进程正常退出时会等待约 5 秒,内部错误之后还可能停住。
/// 调用时连接都已断开、文件都已写完,或者这个进程已经不可用。
pub(crate) fn die(code: u32) -> ! {
    // SAFETY: 结束的是当前进程。
    unsafe { TerminateProcess(GetCurrentProcess(), code) };
    exit(code as i32)
}

/// 避免与机器上其他 Firebird 引擎互相等待。
///
/// 2.5 的引擎用固定的名字 `fb_trace` 建立共享内存,名字中不含锁目录。两个引擎的锁目录不同而名字相同时,后一个
/// 会在第一次连接时无限重试,直到前一个退出。有 SeCreateGlobalPrivilege 权限的进程(服务、管理员程序)使用
/// 全机共用的名字,其他进程使用本次登录会话内的名字,后者还带会话编号。
///
/// 所以优先放弃这个权限:这样既不会等待 Firebird 服务,也不会让它等待我们。
pub fn choose_namespace() -> Result<(), FbError> {
    let mut session = 0;
    // SAFETY: session 是有效的输出变量。
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    let local = if session == 0 { "fb_trace_event".to_owned() } else { format!("fb_trace.{session}_event") };
    if !event_exists(&local) {
        global_names(false)?;
        return Ok(());
    }
    if session != 0 && global_names(true)? && !event_exists("Global\\fb_trace_event") {
        return Ok(());
    }
    Err(io::Error::other(BUSY).into())
}

fn event_exists(name: &str) -> bool {
    let name = wide(name.as_ref());
    // SAFETY: 名称以 0 结尾;打开成功的句柄随即关闭。
    unsafe {
        let event = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
        if event.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        CloseHandle(event);
    }
    true
}

/// `keep` 为 false 时停用本进程的 SeCreateGlobalPrivilege。返回之后它是否有效。
fn global_names(keep: bool) -> io::Result<bool> {
    let check = |ok: i32| if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    let name = wide("SeCreateGlobalPrivilege".as_ref());
    let mut token: HANDLE = null_mut();
    // SAFETY: 各输出变量有效;名称以 0 结尾;令牌句柄只关闭一次。
    unsafe {
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES, &mut token))?;
        let result = (|| {
            let mut luid = LUID { LowPart: 0, HighPart: 0 };
            check(LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid))?;
            if !keep {
                let off = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: 0 }],
                };
                // 本来就没有这个权限时也返回成功。
                check(AdjustTokenPrivileges(token, 0, &off, 0, null_mut(), null_mut()))?;
            }
            let mut set = PRIVILEGE_SET {
                PrivilegeCount: 1,
                Control: 1,
                Privilege: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            let mut enabled = 0;
            check(PrivilegeCheck(token, &mut set, &mut enabled))?;
            Ok(enabled != 0)
        })();
        CloseHandle(token);
        result
    }
}

fn job(args: &[&str]) -> Result<Json, FbError> {
    let exe = std::env::current_exe()?;
    let fb = &Fb::load(exe.parent().expect("exe 有上级目录"))?;
    let mut log = |line: &str| say(json!({ "log": line }));
    match *args {
        ["probe", db] => {
            create(fb, db, "SYSDBA", 4096, 3)?.close()?;
            attach(fb, db, &READ)?.close().map(|()| Json::Null)
        }
        ["verify", db] => verify(fb, db, VERIFY_DIAGNOSE),
        ["mend", db] => verify(fb, db, VERIFY_MEND),
        ["reclaim", db] => verify(fb, db, VERIFY_RECLAIM),
        ["online", db] => svc::bring_online(fb, db).map(|()| Json::Null),
        ["sweep", db] => sweep(fb, db).map(|()| Json::Null),
        ["backup", db, fbk, "plain"] => svc::backup(fb, db, fbk, BACKUP_PLAIN, &mut log).map(|()| Json::Null),
        ["backup", db, fbk, "ignore"] => svc::backup(fb, db, fbk, BACKUP_IGNORE_ERRORS, &mut log).map(|()| Json::Null),
        ["backup", db, fbk, "metadata"] => svc::backup(fb, db, fbk, BACKUP_METADATA_ONLY, &mut log).map(|()| Json::Null),
        ["restore", fbk, db, owner] => svc::restore(fb, fbk, db, owner, RESTORE_FULL, &mut log).map(|()| Json::Null),
        ["restore-no-index", fbk, db, owner] => {
            svc::restore(fb, fbk, db, owner, RESTORE_FULL | ISC_SPB_RES_DEACTIVATE_IDX, &mut log).map(|()| Json::Null)
        }
        ["restore-metadata", fbk, db, owner] => {
            svc::restore(fb, fbk, db, owner, RESTORE_METADATA_ONLY, &mut log).map(|()| Json::Null)
        }
        ["info", db] => info(fb, db),
        ["counts", db, skip] => counts(fb, db, skip.parse().unwrap_or(0)),
        ["objects", db, skip] => objects(fb, db, skip.parse().unwrap_or(0)),
        ["finish", db, known] => finish(fb, db, &serde_json::from_str::<Vec<String>>(known).unwrap_or_default()),
        _ => crate::salvage::job(fb, args),
    }
}

fn verify(fb: &Fb, path: &str, flags: u8) -> Result<Json, FbError> {
    let db = attach(fb, path, &AttachOpts { user: "SYSDBA", verify: Some(flags), no_gc: false, no_db_triggers: true })?;
    let counts = db.err_counts()?;
    // 修补的结果在断开时才写完。
    db.close()?;
    Ok(serde_json::to_value(counts).expect("计数可以序列化"))
}

pub(crate) fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Bytes(b)) => String::from_utf8_lossy(b).trim_end().to_owned(),
        _ => String::new(),
    }
}

// 读系统表时一律不用索引:系统索引损坏时,经过索引的查询会悄悄漏掉内容。排序也在程序中做。
/// 存有数据的用户表:不含视图、外部表和临时表。接在 SELECT 的列之后。
pub(crate) const USER_TABLES: &str = "FROM RDB$RELATIONS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 \
     AND RDB$VIEW_BLR IS NULL AND RDB$EXTERNAL_FILE IS NULL AND COALESCE(RDB$RELATION_TYPE, 0) = 0 \
     PLAN (RDB$RELATIONS NATURAL)";
const INACTIVE: &str = "SELECT RDB$INDEX_NAME, RDB$FOREIGN_KEY FROM RDB$INDICES \
     WHERE COALESCE(RDB$INDEX_INACTIVE, 0) <> 0 AND COALESCE(RDB$SYSTEM_FLAG, 0) = 0 PLAN (RDB$INDICES NATURAL)";

/// 用户表的名字和编号,按名字排列。
fn user_tables(db: &Db) -> Result<Vec<(String, Option<i64>)>, FbError> {
    let rows = db.query(&format!("SELECT RDB$RELATION_NAME, RDB$RELATION_ID {USER_TABLES}"), &[])?;
    let id = |v: Option<&Value>| if let Some(Value::Int(n)) = v { Some(*n) } else { None };
    let mut tables: Vec<_> = rows.iter().map(|r| (text(r.first()), id(r.get(1)))).collect();
    tables.sort();
    Ok(tables)
}

/// 停用的索引。外键排在最后:重建它要用到所引用表的主键索引。
fn inactive(db: &Db) -> Result<Vec<String>, FbError> {
    let mut rows: Vec<_> =
        db.query(INACTIVE, &[])?.iter().map(|r| (!text(r.get(1)).is_empty(), text(r.first()))).collect();
    rows.sort();
    Ok(rows.into_iter().map(|r| r.1).collect())
}

/// 只能用于方言 3 的语句,见 [`Db::use_dialect_3`]。
pub(crate) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn info(fb: &Fb, path: &str) -> Result<Json, FbError> {
    let db = attach(fb, path, &READ)?;
    let owner = db.query(
        "SELECT RDB$OWNER_NAME FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'RDB$DATABASE' PLAN (RDB$RELATIONS NATURAL)",
        &[],
    )?;
    let shadow = "SELECT RDB$FILE_NAME FROM RDB$FILES WHERE RDB$SHADOW_NUMBER > 0 PLAN (RDB$FILES NATURAL)";
    let (tables, ids): (Vec<_>, Vec<_>) = user_tables(&db)?.into_iter().unzip();
    Ok(json!({
        "shadow": !db.query(shadow, &[])?.is_empty(),
        "owner": owner.first().map(|r| text(r.first())),
        "tables": tables,
        "ids": ids,
        "inactive": inactive(&db)?,
    }))
}

/// 报告第 `item` 项的结果,读不出来时为 null。引擎内部错误之后这个进程不可再用,立即结束,由主程序接着读下一项。
pub(crate) fn say_item(item: usize, result: Result<Json, FbError>) {
    match result {
        Ok(value) => say(json!({ "item": item, "value": value })),
        Err(e) => {
            say(json!({ "item": item, "value": null, "log": e.to_string() }));
            if e.is_bugcheck() {
                die(3);
            }
        }
    }
}

fn counts(fb: &Fb, path: &str, skip: usize) -> Result<Json, FbError> {
    let db = attach(fb, path, &READ)?.use_dialect_3();
    for (i, (name, _)) in user_tables(&db)?.iter().enumerate().skip(skip) {
        let rows = db.query(&format!("SELECT COUNT(*) FROM {}", quoted(name)), &[]);
        say_item(i, rows.map(|r| match r.first().and_then(|r| r.first()) {
            Some(Value::Int(n)) => json!(n),
            _ => Json::Null,
        }));
    }
    Ok(Json::Null)
}

/// 数据库中除数据以外的内容。备份和修补都可能悄悄丢掉它们,所以前后各列一份清单作比较。
const KINDS: [&str; 13] = [
    "表", "视图", "字段", "自定义类型", "触发器", "存储过程", "存储过程参数", "生成器", "索引", "约束", "异常", "角色和外部函数",
    "权限",
];

fn objects(fb: &Fb, path: &str, skip: usize) -> Result<Json, FbError> {
    let db = attach(fb, path, &READ)?.use_dialect_3();
    for (i, kind) in KINDS.iter().enumerate().skip(skip) {
        say_item(i, object_list(&db, kind).map(|list| json!(list)));
    }
    Ok(Json::Null)
}

fn object_list(db: &Db, kind: &str) -> Result<Vec<String>, FbError> {
    let read = |table: &str, columns: &str| -> Result<Vec<Vec<String>>, FbError> {
        let rows = db.query(&format!("SELECT {columns} FROM {table} PLAN ({table} NATURAL)"), &[])?;
        let cell = |v: &Value| match v {
            Value::Int(n) => n.to_string(),
            v => text(Some(v)),
        };
        Ok(rows.iter().map(|r| r.iter().map(cell).collect()).collect())
    };
    let user = |name: &str| !name.starts_with("RDB$") && !name.starts_with("MON$") && !name.is_empty();
    let names = |table: &str, column: &str| -> Result<Vec<String>, FbError> {
        Ok(read(table, column)?.into_iter().map(|mut r| r.remove(0)).filter(|n| user(n)).collect())
    };
    let relations = |view: &str| -> Result<Vec<String>, FbError> {
        let rows = read("RDB$RELATIONS", "RDB$RELATION_NAME, CASE WHEN RDB$VIEW_BLR IS NULL THEN 0 ELSE 1 END")?;
        Ok(rows.into_iter().filter(|r| user(&r[0]) && r[1] == view).map(|mut r| r.remove(0)).collect())
    };
    let mut list = match kind {
        "表" => relations("0")?,
        "视图" => relations("1")?,
        "字段" => {
            let columns = "RDB$RELATION_NAME, RDB$FIELD_NAME, COALESCE(RDB$NULL_FLAG, 0), \
                           CASE WHEN RDB$DEFAULT_VALUE IS NULL THEN 0 ELSE 1 END";
            let mut list = Vec::new();
            for r in read("RDB$RELATION_FIELDS", columns)?.iter().filter(|r| user(&r[0])) {
                list.push(format!("{}.{}", r[0], r[1]));
                if r[2] != "0" {
                    list.push(format!("{}.{} 的非空规则", r[0], r[1]));
                }
                if r[3] != "0" {
                    list.push(format!("{}.{} 的默认值", r[0], r[1]));
                }
            }
            list
        }
        "自定义类型" => names("RDB$FIELDS", "RDB$FIELD_NAME")?,
        "触发器" => read("RDB$TRIGGERS", "RDB$TRIGGER_NAME, RDB$RELATION_NAME, COALESCE(RDB$SYSTEM_FLAG, 0)")?
            .into_iter()
            .filter_map(|r| match &r[2][..] {
                "0" => user(&r[0]).then(|| r[0].clone()),
                // 约束自动生成的触发器,恢复后名字会变。
                _ => user(&r[1]).then(|| format!("{} 的约束检查", r[1])),
            })
            .collect(),
        "存储过程" => names("RDB$PROCEDURES", "RDB$PROCEDURE_NAME")?,
        "存储过程参数" => read("RDB$PROCEDURE_PARAMETERS", "RDB$PROCEDURE_NAME, RDB$PARAMETER_NAME")?
            .iter()
            .map(|r| format!("{}.{}", r[0], r[1]))
            .collect(),
        "生成器" => {
            let mut list = Vec::new();
            // 系统标志不为 0 的是引擎自己的计数器(如 SQL$DEFAULT),恢复后会重新编号。
            for r in read("RDB$GENERATORS", "RDB$GENERATOR_NAME, COALESCE(RDB$SYSTEM_FLAG, 0)")? {
                let name = r[0].clone();
                if !user(&name) || r[1] != "0" {
                    continue;
                }
                let value = db.query(&format!("SELECT GEN_ID({}, 0) FROM RDB$DATABASE", quoted(&name)), &[])?;
                match value.first().and_then(|r| r.first()) {
                    Some(Value::Int(n)) => list.push(format!("{name} = {n}")),
                    _ => list.push(name),
                }
            }
            list
        }
        "索引" => {
            let mut columns: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
            for r in read("RDB$INDEX_SEGMENTS", "RDB$INDEX_NAME, RDB$FIELD_POSITION, RDB$FIELD_NAME")? {
                columns.entry(r[0].clone()).or_default().push((r[1].parse().unwrap_or(0), r[2].clone()));
            }
            read(
                "RDB$INDICES",
                "RDB$INDEX_NAME, RDB$RELATION_NAME, COALESCE(RDB$UNIQUE_FLAG, 0), COALESCE(RDB$INDEX_TYPE, 0), \
                 RDB$FOREIGN_KEY",
            )?
            .iter()
            .filter(|r| user(&r[1]))
            .map(|r| {
                let mut columns = columns.remove(&r[0]).unwrap_or_default();
                columns.sort();
                let columns: Vec<_> = columns.into_iter().map(|c| c.1).collect();
                // 自动生成的名字恢复后会变,只比较内容。
                let name = if user(&r[0]) { &r[0][..] } else { "" };
                let unique = if r[2] == "1" { " 唯一" } else { "" };
                let descending = if r[3] == "1" { " 降序" } else { "" };
                let foreign = if r[4].is_empty() { "" } else { " 外键" };
                format!("{name} {}({}){unique}{descending}{foreign}", r[1], columns.join(",")).trim().to_owned()
            })
            .collect()
        }
        "约束" => read("RDB$RELATION_CONSTRAINTS", "RDB$RELATION_NAME, RDB$CONSTRAINT_TYPE")?
            .iter()
            .map(|r| format!("{} {}", r[0], r[1]))
            .collect(),
        "异常" => names("RDB$EXCEPTIONS", "RDB$EXCEPTION_NAME")?,
        "角色和外部函数" => {
            let mut list = names("RDB$ROLES", "RDB$ROLE_NAME")?;
            list.extend(names("RDB$FUNCTIONS", "RDB$FUNCTION_NAME")?);
            list
        }
        "权限" => read("RDB$USER_PRIVILEGES", "RDB$RELATION_NAME, RDB$USER, RDB$PRIVILEGE, RDB$FIELD_NAME")?
            .iter()
            .filter(|r| user(&r[0]))
            .map(|r| format!("{} 对 {} {} 的 {} 权限", r[1], r[0], r[3], r[2]))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        _ => unreachable!("未知的种类"),
    };
    // 相同的条目编号,这样少了一个也能发现。
    list.sort();
    let mut same = 1;
    for i in 1..list.len() {
        let first = list[i] == list[i - same];
        same = if first { same + 1 } else { 1 };
        if first {
            list[i] = format!("{} #{same}", list[i]);
        }
    }
    Ok(list)
}

/// 让新库联机,重建没有建成的索引。返回仍然建不成的索引。`known` 是原库中本来就停用的索引。
fn finish(fb: &Fb, path: &str, known: &[String]) -> Result<Json, FbError> {
    // 已经联机时引擎可能报错;是否真的联机由调用者看文件头。
    let online = svc::bring_online(fb, path);
    let db = attach(fb, path, &READ)?;
    // 方言 1 的数据库不允许以方言 3 执行这条语句。
    let plain = db.dialect()? == 1;
    let mut failed = Vec::new();
    for name in inactive(&db)? {
        if known.contains(&name) {
            continue;
        }
        let ident = if plain { name.clone() } else { quoted(&name) };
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

/// 逐表抢救时每 2 秒报告一次进度,都以它开头。显示时只需保留最新的一行。
pub const SALVAGING: &str = "正在抢救表 ";

/// 每一步的说明。
pub type Progress<'a> = &'a dyn Fn(&str);

pub(crate) struct Ctx<'a> {
    rt: &'a Runtime,
    log: File,
    pub(crate) progress: Progress<'a>,
    cancel: &'a AtomicBool,
}

const CANCELLED: &str = "已取消";

pub fn stamp() -> String {
    let mut t = unsafe { std::mem::zeroed() };
    // SAFETY: t 是有效的输出变量。
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[derive(Clone, Default)]
struct Snapshot {
    /// 系统表读不出来时为 None。
    info: Option<Json>,
    /// 表 → 行数,读不出来时为 None。
    rows: BTreeMap<String, Option<i64>>,
    /// 只用于原库。表 → 直接从文件中数出的有效记录数,没有时不在其中。正常的库中与 `rows` 相同。
    live: BTreeMap<String, i64>,
    /// 其中没有登记在表的目录中、引擎一定找不到的。
    unlinked: BTreeMap<String, i64>,
    /// 只用于原库。不知道有没有提交过的记录数,不算丢失。没有时不在其中。
    unknown: BTreeMap<String, i64>,
    /// 只用于原库。其中不能确定的事务编号,最小的一个。见 [`Census::beyond`]。
    beyond: BTreeMap<String, u32>,
    /// 同上,在系统表中的。
    definitions: Option<u32>,
    /// 只用于原库。没能清点,不知道有哪些编号。
    unchecked: bool,
    /// 只用于原库。文件中有清零了的页。
    blank: bool,
    /// `rows` 中重复读出的,或者从别的表读出的。没有时不在其中。
    repeated: BTreeMap<String, i64>,
    /// 只用于原库。目录(指针页)损坏的表。
    damaged: BTreeSet<String>,
    /// 只用于原库。有 BLOB 再也读不到的表。
    blobs_lost: BTreeSet<String>,
    /// 种类 → 清单,读不出来时为 None。
    objects: BTreeMap<&'static str, Option<BTreeSet<String>>>,
}

impl Snapshot {
    /// 表中有这么多条记录还在文件中,引擎却找不到。
    fn hidden(&self, table: &str) -> i64 {
        let seen = self.rows.get(table).copied().flatten();
        let Some(seen) = seen else { return 0 };
        let get = |counts: &BTreeMap<String, i64>| counts.get(table).copied().unwrap_or(0);
        (get(&self.live) - (seen - self.repeated(table))).max(get(&self.unlinked))
    }

    fn repeated(&self, table: &str) -> i64 {
        self.repeated.get(table).copied().unwrap_or(0)
    }

    /// 表中不重复的记录数。读不出来时为 None。
    fn distinct(&self, table: &str) -> Option<i64> {
        self.rows.get(table).copied().flatten().map(|n| n - self.repeated(table))
    }

    /// 至少应当有的记录数。引擎读不出来时为 None。
    fn expected(&self, table: &str) -> Option<i64> {
        self.distinct(table).map(|n| n + self.hidden(table))
    }
}

struct Candidate {
    path: PathBuf,
    snap: Snapshot,
    failed_indexes: Vec<String>,
    /// 经过修补(mend)得到。
    mended: bool,
    /// 由逐表抢救得到。
    salvage: Option<Salvage>,
    directories: Directories,
    /// 引擎在副本中用到了哪个事务编号。
    last: u32,
}

/// 逐表抢救之前改正目录(指针页)的结果。
#[derive(Default)]
struct Directories {
    rebuilt: BTreeMap<String, Rebuilt>,
    /// 无法改正的表,以及原因。
    skipped: BTreeMap<String, String>,
}

/// 新库与原库相比缺少的内容。
struct Missing {
    objects: Vec<String>,
    /// 原库或新库中读不出来、无法比较的种类。
    unknown: Vec<&'static str>,
}

impl Candidate {
    fn total(&self) -> i64 {
        self.snap.rows.values().flatten().sum()
    }

    /// 不重复的记录数。各级别之间只能比较这个数。
    fn distinct(&self) -> i64 {
        self.total() - self.snap.repeated.values().sum::<i64>()
    }

    /// 逐表抢救的结果是否应当代替前两级的 `other`。相同时用前面的。
    fn rescues_more_than(&self, other: &Candidate, base: &Snapshot) -> bool {
        let rebuilt = !self.directories.rebuilt.is_empty();
        // 内容不全的记录不算救回:前两级保留数组,逐表抢救不能。
        // 目录损坏时,前两级会不声不响地把找不到的 BLOB 变成空的,这时留空的 BLOB 不算逐表抢救的缺点。
        let incomplete = self.salvage.as_ref().map_or(0, |s| if rebuilt { s.array_rows() } else { s.incomplete() }) as i64;
        let better = rebuilt || !other.snap.repeated.is_empty();
        let objects = |c: &Candidate| c.missing(base).objects.len();
        match (self.distinct() - incomplete).cmp(&other.distinct()) {
            CmpOrdering::Greater => true,
            CmpOrdering::Equal => better && objects(self) <= objects(other),
            CmpOrdering::Less => false,
        }
    }

    /// 有表的记录数少于原库,或者原库的记录数读不出来、无法确认。
    fn lacks_rows(&self, base: &Snapshot) -> bool {
        base.info.is_none()
            || base.rows.keys().any(|t| match (base.expected(t), self.snap.distinct(t)) {
                (Some(n), Some(m)) => m < n,
                _ => true,
            })
    }

    /// 引擎有没有用到这张表的记录中不能确定的编号。用到了,没有提交过的内容可能已经进入新库。
    fn reached(&self, base: &Snapshot, table: &str) -> bool {
        base.unchecked || base.beyond.get(table).is_some_and(|&n| self.last >= n)
    }

    /// 不知道有没有提交过的记录数。
    fn unknown(&self, base: &Snapshot, table: &str) -> i64 {
        let salvaged = self.salvaged(table).map_or(0, |t| t.unknown as i64);
        base.unknown.get(table).copied().unwrap_or(0).max(salvaged)
    }

    fn salvaged(&self, table: &str) -> Option<&TableSalvage> {
        self.salvage.as_ref()?.tables.iter().find(|t| t.table == table)
    }

    /// 一张表的目录已经重建时,结果怎么样。
    fn rebuilding(&self, base: &Snapshot, table: &str) -> &'static str {
        let Some(rebuilt) = self.directories.rebuilt.get(table) else { return "" };
        let expected = base.expected(table).or(base.live.get(table).copied()).unwrap_or(0);
        let whole = rebuilt.left == 0
            && self.unknown(base, table) == 0
            && !base.blobs_lost.contains(table)
            && self.salvaged(table).is_some_and(|t| t.unreadable + t.hidden + t.rejected + t.incomplete == 0)
            && self.snap.distinct(table).is_some_and(|m| m >= expected);
        // 指针页损坏时,旁边的数据页常常也损坏了,而且看不出来。清空了的项也可能是这样。
        // 原来就空着的项看不出来,但文件中有清零了的页时,也可能是这样。
        let uncertain = rebuilt.pages + rebuilt.gaps > 0 || base.blank;
        match () {
            _ if !whole && uncertain => "。目录损坏,已重建,但有内容没有找回;如果还有数据页损坏,其中的记录无法计数",
            _ if !whole => "。目录损坏,已重建,但有内容没有找回",
            _ if uncertain => "。目录损坏,已重建,文件中还能找到的记录都已救回;如果还有数据页损坏,其中的记录无法计数",
            _ => FOUND,
        }
    }

    /// 目录损坏造成的、不体现在记录数上的问题。
    fn directory_notes(&self, base: &Snapshot) -> Vec<String> {
        let mut notes = Vec::new();
        let left: Vec<_> = base.damaged.iter().filter(|t| !self.directories.rebuilt.contains_key(*t)).map(|t| {
            self.directories.skipped.get(t).map_or(t.clone(), |why| format!("{t}({why})"))
        }).collect();
        if !left.is_empty() {
            notes.push(format!(
                "以下表的目录损坏,没有重建,其中的记录、长文本和图片可能有丢失,不一定都体现在记录数上:{}。",
                left.join("、")
            ));
        }
        let list = |count: fn(&Rebuilt) -> u32| -> Vec<_> {
            self.directories.rebuilt.iter().filter(|t| count(t.1) > 0).map(|(t, r)| format!("{t} {} 处", count(r))).collect()
        };
        let empty = list(|r| r.left);
        if !empty.is_empty() {
            notes.push(format!(
                "以下表的目录有些位置留空了,因为分不清哪一个数据页正确,或者那一页中有无法判断是否保存过的记录;\
                 那里的记录、长文本和图片没有救回:{}。",
                empty.join("、")
            ));
        }
        let gaps = list(|r| r.gaps);
        if !gaps.is_empty() {
            notes.push(format!(
                "以下表重建的目录中有些位置找不到数据页。可能是以前删除记录后空出来的,也可能是那里的数据页已经损坏,无法区分:{}。",
                gaps.join("、")
            ));
        }
        if !base.blobs_lost.is_empty() {
            let tables: Vec<_> = base.blobs_lost.iter().map(String::as_str).collect();
            notes.push(format!(
                "以下表有长文本、图片等内容无法找回,修复后是空的或者不正确,不体现在记录数上:{}。",
                tables.join("、")
            ));
        }
        let repeated: Vec<_> = self.snap.repeated.iter().map(|(t, n)| format!("{t} 约 {n} 条")).collect();
        if !repeated.is_empty() {
            notes.push(format!(
                "修复后的数据库中有重复的记录,或者混进了别的表的记录,请技术人员核对后删除:{}。",
                repeated.join("、")
            ));
        }
        notes
    }

    fn missing(&self, base: &Snapshot) -> Missing {
        let mut missing = Missing { objects: Vec::new(), unknown: Vec::new() };
        for kind in KINDS {
            let list = |s: &Snapshot| s.objects.get(kind).cloned().flatten();
            match (list(base), list(&self.snap)) {
                (Some(old), Some(new)) => missing.objects.extend(old.difference(&new).map(|n| format!("{kind} {n}"))),
                _ => missing.unknown.push(kind),
            }
        }
        missing
    }

    /// 每个表的行数都不少于原库,没有重复,其他内容也一样不缺。
    fn complete(&self, base: &Snapshot) -> bool {
        let missing = self.missing(base);
        !self.lacks_rows(base) && self.snap.repeated.is_empty() && missing.objects.is_empty() && missing.unknown.is_empty()
    }
}

/// 修复 `original`。返回 `Err` 表示没能进行下去(例如数据库正在使用、取消),原库没有改动。
/// 已经开始复制之后出错时,工作目录中留下 log.txt。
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
    // 最多同时存在:工作副本、第一次恢复的库、第二次的备份和恢复的库。逐表抢救之前会删掉其中较差的一份。
    enough_space(parent, size.saturating_mul(4) + (500 << 20))?;
    let _ = cleanup_stale();
    let rt = Runtime::extract().map_err(|e| format!("准备运行环境失败:{e}"))?;
    // 建索引时的排序文件放在这里。
    enough_space(&rt.dir, size / 4 + (200 << 20))?;
    let stamp = stamp();
    let work_dir = parent.join(format!("FbRepair-{stamp}"));
    fs::create_dir(&work_dir).map_err(|e| format!("创建工作目录失败:{e}"))?;
    let log = File::create(work_dir.join("log.txt"))
        .and_then(|mut f| f.write_all("\u{feff}".as_bytes()).map(|()| f))
        .map_err(|e| format!("创建日志失败:{e}"))?;
    let mut ctx = Ctx { rt: &rt, log, progress, cancel };

    let result = ctx.run(&mut lock, size, &work_dir, &header);
    for name in ["engine.fdb", "work.fdb", "level1.fbk", "level2.fbk", "level3.fbk", "level3.idx"] {
        let _ = fs::remove_file(work_dir.join(name));
    }
    match result {
        Ok((status, mut report, repaired)) => {
            if old && repaired.is_some() {
                report.insert_str(0, "注意:原库的格式较旧,修复后变为 Firebird 2.5 格式。请确认现场使用的是 Firebird 2.5。\n");
            }
            let _ = fs::write(work_dir.join("report.txt"), format!("\u{feff}{report}").replace('\n', "\r\n"));
            Ok(Outcome { status, report, repaired, work_dir, original: original.into(), stamp, _lock: lock })
        }
        Err(e) => {
            // 取消或无法继续:原库没有改动,去掉工作文件,只留日志。
            keep_only(&work_dir, None);
            if e == CANCELLED {
                drop(ctx);
                let _ = fs::remove_dir_all(&work_dir);
            }
            Err(e)
        }
    }
}

/// 删掉没有选中的新库,它们占空间。
fn keep_only(dir: &Path, best: Option<&Candidate>) {
    for name in ["level1.fdb", "level2.fdb", "level3.fdb"] {
        if best.map_or(true, |b| b.path != dir.join(name)) {
            let _ = fs::remove_file(dir.join(name));
        }
    }
    if best.and_then(|b| b.salvage.as_ref()).map_or(true, |s| s.rejected() == 0) {
        let _ = fs::remove_file(dir.join(REJECTED));
    }
}

const OFFLINE: &str = "原库处于离线(停用)状态,软件可能因此打不开它。";
const SHADOW: &str = "这个数据库带有(或曾经带有)影子文件,本工具处理不了,请联系技术人员。\n\
                      如果影子文件早已删除,技术人员可以用 gbak 备份并恢复一次,清除残留的记录。\n\
                      如果 gbak 提示找不到影子文件,先在数据库的副本上运行 gfix -kill。";
/// 只在每一条都确实找回了时才能这样说。
const FOUND: &str = "。目录损坏,已重建,记录已找回";
/// 引擎日志最多抄录这么多行:损坏严重时每条坏记录都有一行。
const LOG_LINES: usize = 5000;

/// 根据校验时的引擎日志判断系统索引是否损坏。`index` 是校验计数中的索引错误数。
///
/// 每个索引错误在日志中都有一行,写明所在的表。行数不够(日志没有写全或读不出来)时,当作损坏。
fn system_index_damaged(log: impl BufRead, index: u64, mut note: impl FnMut(&str)) -> bool {
    let (mut named, mut in_system) = (0, false);
    // 日志可能很大,逐行处理,不整个读入内存。
    for (n, line) in log.split(b'\n').enumerate() {
        let Ok(line) = line else {
            named = 0;
            break;
        };
        let line = String::from_utf8_lossy(&line);
        named += u64::from(line.contains("in table "));
        in_system |= line.contains("in table RDB$");
        if n < LOG_LINES {
            note(line.trim_end());
        }
    }
    index > 0 && (in_system || named < index)
}

/// 读大文件时随时可以取消。
struct Cancellable<'a>(File, &'a AtomicBool);

impl Read for Cancellable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        self.0.read(buf)
    }
}

impl io::Seek for Cancellable<'_> {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl Ctx<'_> {
    pub(crate) fn note(&mut self, line: &str) {
        let _ = writeln!(self.log, "{line}\r");
    }

    pub(crate) fn step(&mut self, line: &str) {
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

        self.step("正在检查运行环境…");
        // 先在工作目录中建一个空库:引擎用不了、路径不受支持,都在这里发现,不会误认为是数据库损坏。
        // 文件名与之后用到的最长的一样长。
        let probe = limit("FBREPAIR_PROBE_SECS", PROBE_LIMIT);
        match self.spawn(&["probe", &file("engine.fdb")?], probe, &mut |_| ())? {
            Ok(_) => {}
            Err(e) if e == STALLED => return Err(BUSY.into()),
            Err(e) => return Err(format!("数据库引擎无法在这里工作:{e}")),
        }

        self.step("正在复制数据库(原文件不会改动)…");
        self.copy(original, size, &work)?;
        // 必须在引擎第一次打开副本之前检查:引擎会打开、甚至写入生产环境的影子文件。
        let mut copy = Cancellable(File::open(&work).map_err(|e| format!("读取副本失败:{e}"))?, self.cancel);
        // 引擎一打开副本就会改动文件头,所以各表的记录也在这时清点。
        let started = Instant::now();
        let census = census(&mut copy, header.page_size);
        if self.cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let census = census.map_err(|e| format!("读取副本失败:{e}"))?;
        if census.shadow {
            return Err(SHADOW.into());
        }
        drop(copy);
        self.note(&format!("清点文件中的记录用了 {:?}: {census:?}", started.elapsed()));
        self.renew(&work, &census)?;
        self.online(header, &work)?;

        self.step("正在读取表和记录数…");
        let mut base = self.snapshot(&work)?;
        base.live = by_table(&base, &census.live);
        base.unlinked = by_table(&base, &census.unlinked);
        base.unknown = by_table(&base, &census.unknown);
        base.repeated = by_table(&base, &census.repeated);
        base.beyond = census.beyond.iter().filter_map(|(&id, &n)| Some((table_name(&base, id)?, n))).collect();
        base.definitions = census.beyond.range(..FIRST_USER_TABLE).map(|(_, &n)| n).min();
        base.unchecked = census.failed.is_some();
        base.blank = census.blank > 0;
        base.damaged = census.directory.damaged().iter().filter_map(|&id| table_name(&base, id)).collect();
        base.blobs_lost = census.blobs_lost.iter().filter_map(|&id| table_name(&base, id)).collect();
        if base.info.as_ref().is_some_and(|i| i["shadow"] == true) {
            return Err(SHADOW.into());
        }
        self.step("正在检查损坏情况…");
        // 引擎把每个错误所在的表写进自己的日志。
        let engine_log = self.rt.dir.join("firebird.log");
        let _ = fs::remove_file(&engine_log);
        let errors = self.verify("verify", &work)?;
        let index = errors.map_or(0, |e| e.index);
        let log = File::open(&engine_log).map(BufReader::new);
        // 备份要经过系统索引查找各种定义,这些索引缺了内容,就会悄悄漏掉一部分,逐项核对也未必都能发现。
        let system = match log {
            Ok(log) => system_index_damaged(log, index as u64, |line| self.note(line)),
            Err(_) => index > 0,
        };

        // 测试时可以跳过前两种方法。
        let skip = cfg!(feature = "test-hooks") && std::env::var_os("FBREPAIR_FORCE_SALVAGE").is_some();
        let mut best = None;
        if !skip {
            self.step("正在尝试直接备份并恢复…");
            best = self.level(&work, &file("level1.fbk")?, &file("level1.fdb")?, "plain", header.page_size, &base)?;
            let _ = fs::remove_file(dir.join("level1.fbk"));
        }

        if !skip && !best.as_ref().is_some_and(|c| c.complete(&base)) {
            self.step("直接备份不完整,正在修补数据库(mend)…");
            // 从原库重新复制:前面的步骤可能已经改动了副本。
            self.copy(original, size, &work)?;
            self.renew(&work, &census)?;
            self.online(header, &work)?;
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
            let mut second = self.level(&work, &fbk, &fdb, "ignore", header.page_size, &base)?;
            if second.is_none() {
                self.step("备份仍然失败,正在清理(sweep)后重试…");
                self.call(&["sweep", &work])?.ok();
                second = self.level(&work, &fbk, &fdb, "ignore", header.page_size, &base)?;
            }
            best = match (best, second) {
                (Some(a), Some(b)) => {
                    let score = |c: &Candidate| {
                        (c.distinct(), Reverse(c.missing(&base).objects.len()), Reverse(c.total() - c.distinct()))
                    };
                    Some(if score(&b) > score(&a) { b } else { a })
                }
                (a, b) => a.or(b),
            };
        }

        let mut failed_salvage = None;
        // 目录损坏时,前两级即使一条记录也不少,也可能悄悄丢了 BLOB。
        if best.as_ref().map_or(true, |c: &Candidate| c.lacks_rows(&base) || !base.damaged.is_empty()) {
            keep_only(dir, best.as_ref());
            match (self.third_level(original, size, header, dir, &base, &census), &best) {
                (Ok(Some(third)), None) => best = Some(third),
                (Ok(Some(third)), Some(b)) => {
                    self.note(&format!("逐表抢救得到 {} 条,前面的方法得到 {} 条", third.distinct(), b.distinct()));
                    if third.rescues_more_than(b, &base) {
                        best = Some(third);
                    }
                }
                (Ok(None), _) => failed_salvage = Some(String::new()),
                // 已经有一份可用的结果,不因为这一步而作废。
                (Err(e), Some(_)) if e != CANCELLED && e != BUSY => failed_salvage = Some(format!(":{e}")),
                (Err(e), _) => return Err(e),
            }
        }
        keep_only(dir, best.as_ref());

        let Some(best) = best else {
            let mut report = "修复失败:直接备份、修补后备份、逐表抢救都没有成功。\n原数据库没有改动。\
                              请把工作目录中的“log.txt”交给技术人员。\n"
                .to_owned();
            if errors.is_some_and(|e| e.total() == 0) {
                report += "注意:校验没有发现损坏。失败可能是因为某个定义无法备份恢复,而不是数据损坏,原因见 log.txt。\n";
            }
            if header.shutdown() {
                report += &format!("注意:{OFFLINE}\n");
            }
            return Ok((Status::Failed, report, None));
        };
        self.step("正在检查修复后的数据库…");
        let clean = self.verify("verify", best.path.to_str().unwrap_or_default())?.is_some_and(|e| e.total() == 0);
        // 只有没经过修补就完整恢复出来的,才能说没有丢失数据。
        let direct = !best.mended && best.salvage.is_none();
        let hidden: i64 = base.rows.keys().map(|t| base.hidden(t)).sum();
        let states = base.unknown.is_empty() && census.beyond.is_empty() && !census.states_damaged && census.newest == 0;
        let whole = hidden == 0 && states && base.damaged.is_empty() && base.blobs_lost.is_empty() && best.complete(&base)
            && best.failed_indexes.is_empty() && clean && direct && !system;
        let status = match errors {
            Some(e) if whole && e.total() == 0 => Status::Healthy,
            Some(e) if whole && e.index_only() => Status::Fixed,
            _ => Status::Partial,
        };
        let mut notes = Vec::new();
        if !clean {
            notes.push("修复后的数据库校验没有通过,请谨慎使用。".to_owned());
        }
        if !best.failed_indexes.is_empty() {
            notes.push(format!(
                "以下索引没有建成(可能有重复或缺失的数据,主键、外键检查会失效):{}",
                best.failed_indexes.join("、")
            ));
        }
        if system {
            notes.push("数据库的内部目录(系统索引)损坏,恢复时可能漏掉部分定义,软件可能因此出错。".into());
        }
        if hidden > 0 && base.rows.keys().any(|t| base.hidden(t) > 0 && best.rebuilding(&base, t) != FOUND) {
            notes.push("有些记录还在文件中,但因损坏已经找不到,数目见下面各表。存放在同一位置的长文本、图片等内容也可能丢失,不体现在记录数上。".into());
        }
        notes.extend(best.directory_notes(&base));
        notes.extend(states_note(&census, &base, &best));
        notes.extend(unchecked(&census));
        notes.extend(unfinished(errors, &base, &census));
        if best.mended {
            notes.push("数据库经过修补,损坏位置附近的长文本、图片等内容也可能丢失,不体现在记录数上。".into());
        }
        if let Some(why) = failed_salvage {
            notes.push(format!("还试过逐表抢救,想救回更多记录,但没有成功{why}"));
        }
        if let Some(salvage) = &best.salvage {
            notes.push("前两种方法没有救全,这份数据库是逐表抢救出来的。".into());
            notes.extend(salvage.notes());
        }
        if base.info.is_none() {
            notes.push("原库的表清单读不出来,无法确认丢失了哪些数据。".into());
        } else if owner(&base).is_none() {
            notes.push("原库的所有者读不出来,修复后的所有者是 SYSDBA。".into());
        }
        let new = Header::parse(&read_head(&best.path)?).map_err(|_| "修复后的数据库文件头不正确")?;
        if new.forced_writes() != header.forced_writes() {
            notes.push("“强制写入”设置与原库不同。".into());
        }
        if header.shutdown() {
            notes.push(OFFLINE.into());
        }
        let report = report(status, &base, errors, &best, &notes);
        if status == Status::Healthy {
            let _ = fs::remove_file(&best.path);
            return Ok((status, report, None));
        }
        Ok((status, report, Some(best.path)))
    }

    /// 引擎第一次打开新的副本之前调用,见 [`renew_header`]。
    fn renew(&mut self, work: &str, census: &Census) -> Result<(), String> {
        let done = File::options().write(true).open(work).and_then(|mut f| renew_header(&mut f, census));
        done.map_err(|e| format!("改正副本的文件头失败:{e}"))
    }

    /// 原库处于离线状态时,先让副本联机,否则引擎拒绝打开它。
    fn online(&mut self, header: &Header, work: &str) -> Result<(), String> {
        if header.shutdown() {
            self.call(&["online", work])?.ok();
        }
        Ok(())
    }

    /// 备份 `work`,恢复成 `fdb`,让它联机并统计行数。得不到可用的新库时返回 None。
    fn level(
        &mut self,
        work: &str,
        fbk: &str,
        fdb: &str,
        mode: &str,
        page_size: u16,
        base: &Snapshot,
    ) -> Result<Option<Candidate>, String> {
        let _ = fs::remove_file(fbk);
        let _ = fs::remove_file(fdb);
        let mended = mode == "ignore";
        let mut repeated = base.repeated.clone();
        // 修补会去掉一部分重复的登记,所以重新看一遍。看不成时按没有去掉算。
        if mended && !repeated.is_empty() {
            let copy = File::open(work).map_err(|e| format!("读取副本失败:{e}"))?;
            let again = census(&mut Cancellable(copy, self.cancel), page_size);
            if self.cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            self.note(&format!("修补后再次清点: {again:?}"));
            if let Some(c) = again.ok().filter(|c| c.failed.is_none()) {
                repeated = by_table(base, &c.repeated);
            }
        }
        if self.call(&["backup", work, fbk, mode])?.is_err() {
            self.disk_full(fbk)?;
            return Ok(None);
        }
        let owner = owner(base).unwrap_or("SYSDBA").to_owned();
        if self.call(&["restore", fbk, fdb, &owner])?.is_err() {
            self.disk_full(fdb)?;
            // 重复的主键等会让整个恢复失败:先不建索引,之后由 finish 逐个建,建不成的写进报告。
            let _ = fs::remove_file(fdb);
            if self.call(&["restore-no-index", fbk, fdb, &owner])?.is_err() {
                self.disk_full(fdb)?;
                let _ = fs::remove_file(fdb);
                return Ok(None);
            }
        }
        let mut accepted = self.accept(fdb, base, mended, None)?;
        if let Some(c) = &mut accepted {
            c.snap.repeated = repeated;
            c.last = self.last_used(work);
        }
        Ok(accepted)
    }

    /// 重新制作副本,逐表抢救。得不到可用的新库时返回 None。
    fn third_level(
        &mut self,
        original: &mut File,
        size: u64,
        header: &Header,
        dir: &Path,
        base: &Snapshot,
        census: &Census,
    ) -> Result<Option<Candidate>, String> {
        let file = |name: &str| dir.join(name).to_str().map(str::to_owned).ok_or("路径中有无法识别的字符".to_owned());
        let (work, new) = (file("work.fdb")?, file("level3.fdb")?);
        self.copy(original, size, &work)?;
        self.renew(&work, census)?;
        // 都必须在引擎第一次打开副本之前。目录与清点时完全相同。
        let started = Instant::now();
        let directories = File::options().read(true).write(true).open(&work).and_then(|mut f| rebuild(&mut f, census));
        let (rebuilt, skipped) = match directories {
            Ok(done) => done,
            Err(e) => {
                self.note(&format!("改正目录失败: {e}"));
                self.disk_full(&work)?;
                return Ok(None);
            }
        };
        self.note(&format!("改正目录用了 {:?}: {rebuilt:?} {skipped:?}", started.elapsed()));
        let directories = Directories {
            rebuilt: rebuilt.into_iter().filter_map(|t| Some((table_name(base, t.relation)?, t))).collect(),
            skipped: skipped.into_iter().filter_map(|t| Some((table_name(base, t.relation)?, t.reason))).collect(),
        };
        let mut copy = Cancellable(File::open(&work).map_err(|e| format!("读取副本失败:{e}"))?, self.cancel);
        let indexed = write_index(&mut copy, header.page_size, &dir.join("level3.idx"));
        drop(copy);
        if self.cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        match indexed {
            Ok(true) => {}
            Ok(false) => self.note("内存不足,没有读出各事务的状态:引擎找不到的记录都无法判断有没有提交过"),
            Err(e) => {
                self.note(&format!("列出数据页失败: {e}"));
                self.disk_full(&work)?;
                return Ok(None);
            }
        }
        self.online(header, &work)?;
        let owner = owner(base).unwrap_or("SYSDBA").to_owned();
        match salvage(self, dir, &work, &new, &owner)? {
            Some(salvage) => {
                let accepted = self.accept(&new, base, false, Some(salvage))?;
                let last = self.last_used(&work);
                Ok(accepted.map(|c| Candidate { directories, last, ..c }))
            }
            None => Ok(None),
        }
    }

    /// 让恢复出的库联机,建好索引,统计行数。
    fn accept(
        &mut self,
        fdb: &str,
        base: &Snapshot,
        mended: bool,
        salvage: Option<Salvage>,
    ) -> Result<Option<Candidate>, String> {
        let inactive = base.info.as_ref().map_or("[]".into(), |i| i["inactive"].to_string());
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
        Ok(Some(Candidate { path: fdb.into(), snap, failed_indexes, mended, salvage, directories: Directories::default(), last: 0 }))
    }

    /// 引擎用完副本之后,最后的事务编号。读不出来时当作什么编号都用到了。
    fn last_used(&mut self, work: &str) -> u32 {
        let last = File::open(work).and_then(|mut f| last_transaction(&mut f));
        self.note(&format!("副本中最后的事务编号: {last:?}"));
        last.unwrap_or(u32::MAX)
    }

    /// 某一步失败后调用:如果是因为磁盘写满,就不必再试别的方法。
    pub(crate) fn disk_full(&self, path: &str) -> Result<(), String> {
        let dir = Path::new(path).parent().expect("文件有上级目录");
        enough_space(dir, 20 << 20).and_then(|()| enough_space(&self.rt.dir, 20 << 20))
    }

    /// 错误个数。损坏严重时引擎连校验都做不了,返回 None。
    fn verify(&mut self, job: &str, path: &str) -> Result<Option<ErrCounts>, String> {
        let counts: Option<ErrCounts> = self.call(&[job, path])?.ok().and_then(|v| serde_json::from_value(v).ok());
        self.note(&format!("校验结果: {counts:?}"));
        Ok(counts)
    }

    fn snapshot(&mut self, path: &str) -> Result<Snapshot, String> {
        let Ok(info) = self.call(&["info", path])? else { return Ok(Snapshot::default()) };
        let tables: Vec<String> = serde_json::from_value(info["tables"].clone()).unwrap_or_default();
        let counts = self.items(&["counts", path], tables.len())?;
        let rows = tables.into_iter().zip(counts.iter().map(Json::as_i64)).collect();
        let lists = self.items(&["objects", path], KINDS.len())?;
        let objects = KINDS.into_iter().zip(lists.into_iter().map(|l| serde_json::from_value(l).ok())).collect();
        Ok(Snapshot { info: Some(info), rows, objects, ..Default::default() })
    }

    /// 执行逐项报告结果的操作。在某一项上崩溃或停住时,跳过它继续。读不出来的项为 null。
    pub(crate) fn items(&mut self, job: &[&str], count: usize) -> Result<Vec<Json>, String> {
        let mut values = vec![Json::Null; count];
        let (mut at, mut stalls) = (0, 0);
        while at < count && stalls < MAX_STALLS {
            let mut next = at;
            let result = self.spawn(&[job, &[&at.to_string()]].concat(), IDLE_LIMIT, &mut |v| {
                if let Some(i) = v["item"].as_u64().map(|i| i as usize).filter(|&i| i < count) {
                    values[i] = v["value"].clone();
                    next = i + 1;
                }
            })?;
            let stalled = match result {
                Ok(_) => break,
                Err(e) => e == STALLED,
            };
            stalls += u32::from(stalled);
            // 停住、或者没有报告任何一项就结束了:跳过正在读的那一项,不再为它等一次。
            at = if stalled || next == at { next + 1 } else { next };
        }
        Ok(values)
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

    pub(crate) fn call(&mut self, args: &[&str]) -> Result<Result<Json, String>, String> {
        self.spawn(args, IDLE_LIMIT, &mut |_| ())
    }

    /// 在子进程中执行一项操作。外层的 Err 表示用户取消;内层的 Err 表示这项操作失败。
    pub(crate) fn spawn(
        &mut self,
        args: &[&str],
        idle: Duration,
        on: &mut dyn FnMut(&Json),
    ) -> Result<Result<Json, String>, String> {
        self.note(&format!("-- {args:?}"));
        let result = self.spawn_inner(args, idle, on);
        if let Ok(Err(e)) = &result {
            self.note(&format!("失败: {e}"));
            // 中途有别的引擎启动:这不是修复方法的问题,换方法也没有用。
            if e.contains(BUSY) {
                return Err(BUSY.into());
            }
        }
        result
    }

    fn spawn_inner(
        &mut self,
        args: &[&str],
        idle: Duration,
        on: &mut dyn FnMut(&Json),
    ) -> Result<Result<Json, String>, String> {
        let spin = limit("FBREPAIR_SPIN_SECS", SPIN_LIMIT);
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
            // 程序文件不见了,多半是被杀毒软件删除。换修复方法没有用。
            Err(e) => return Err(format!("无法启动修复程序(可能被杀毒软件拦截):{e}")),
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
        // 分别记录处理器和读写最后一次变化的时间。
        let ((mut cpu, mut io), started) = (child.activity(), Instant::now());
        let (mut cpu_since, mut io_since) = (started, started);
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(line) => {
                    (cpu_since, io_since) = (Instant::now(), Instant::now());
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
                    if now.0 != cpu {
                        (cpu, cpu_since) = (now.0, Instant::now());
                    }
                    if now.1 != io {
                        (io, io_since) = (now.1, Instant::now());
                    }
                    let quiet = cpu_since.max(io_since).elapsed();
                    // 试运行只需片刻,到时间没有完成就是停住了:引擎互相等待时也会占用一点处理器。
                    let probing = args[0] == "probe" && started.elapsed() > idle;
                    if quiet > idle || io_since.elapsed() > spin || probing {
                        // 已给出结果、只是退出时停住的,结果仍然有效。
                        return Ok(result.map_err(|_| STALLED.into()));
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
    fn activity(&self) -> (u64, (u64, u64)) {
        let handle = self.0.as_raw_handle() as HANDLE;
        // SAFETY: 句柄有效;各输出变量有效。
        unsafe {
            let mut t: [FILETIME; 4] = std::mem::zeroed();
            let [a, b, kernel, user] = &mut t;
            GetProcessTimes(handle, a, b, kernel, user);
            let mut io: IO_COUNTERS = std::mem::zeroed();
            GetProcessIoCounters(handle, &mut io);
            let time = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
            (time(kernel) + time(user), (io.ReadOperationCount, io.WriteOperationCount))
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

fn enough_space(dir: &Path, need: u64) -> Result<(), String> {
    let free = free_space(dir).map_err(|e| format!("查询磁盘空间失败:{e}"))?;
    if free < need {
        let dir = dir.display();
        return Err(format!("磁盘空间不足:{dir} 所在的磁盘需要 {} MB,只剩 {} MB。", need >> 20, free >> 20));
    }
    Ok(())
}

/// 把按表号的数目换成按表名的。不在表清单中的去掉。
fn by_table(base: &Snapshot, counts: &BTreeMap<u16, u64>) -> BTreeMap<String, i64> {
    counts.iter().filter_map(|(&id, &n)| Some((table_name(base, id)?, n as i64))).collect()
}

/// 编号为 `id` 的用户表的名字。
fn table_name(base: &Snapshot, id: u16) -> Option<String> {
    let info = base.info.as_ref()?;
    let at = info["ids"].as_array()?.iter().position(|i| *i == id)?;
    info["tables"][at].as_str().map(str::to_owned)
}

/// 没能直接从文件中清点记录时,丢失的记录可能没有列出来,必须说明。
fn unchecked(census: &Census) -> Option<String> {
    let why = census.failed?;
    Some(format!(
        "没能直接从文件中核对记录数({why})。如果有记录因损坏找不到,下面的数目不会包括它们;\
         有没有重复的记录、有没有混进别的表的记录,也没有检查。"
    ))
}

/// 记录事务状态的地方有损坏时的说明。
fn states_note(census: &Census, base: &Snapshot, best: &Candidate) -> Option<String> {
    let mut parts = Vec::new();
    if census.newest > 0 {
        parts.push("数据库的文件头与各次保存的记录对不上,已在副本中调整,原文件没有改动");
    }
    if census.states_damaged {
        parts.push("数据库中记录每次保存有没有完成的地方有损坏");
    }
    if !census.unknown.is_empty() {
        parts.push(if base.unknown.keys().any(|t| best.reached(base, t)) {
            "有些记录无法判断是否保存过,其中一部分可能已进入新库,请核对,数目见下面各表"
        } else {
            "有些记录无法判断是否保存过,没有放入新库,数目见下面各表"
        });
    }
    if base.definitions.is_some_and(|n| best.last >= n) {
        parts.push("有些表的定义等内容无法判断是否保存过,其中一部分可能已进入新库,请核对");
    }
    // 建表有没有完成也可能无法判断,这时引擎不知道有这张表。
    let known = |id: &u16| base.info.is_none() || table_name(base, *id).is_some();
    let stray: u64 = census.live.iter().chain(&census.unknown).filter(|(id, _)| !known(id)).map(|(_, n)| n).sum();
    let stray = format!("另有 {stray} 条记录所属的表找不到了,可能是删除了一半的表,也可能是新建的表没有救回");
    if census.states_damaged && !stray.starts_with("另有 0 ") {
        parts.push(&stray);
    }
    (!parts.is_empty()).then(|| parts.join(";") + "。")
}

/// 没有提交的记录不算丢失。但记录提交状态的地方本身有损坏时,这个判断不一定对,要说明有多少。
fn unfinished(errors: Option<ErrCounts>, base: &Snapshot, census: &Census) -> Option<String> {
    if errors.is_some_and(|e| e.tip == 0 && e.record == 0) {
        return None;
    }
    let list: Vec<_> = by_table(base, &census.pending).iter().map(|(t, n)| format!("{t} {n} 条")).collect();
    (!list.is_empty()).then(|| {
        format!("以下记录在文件中标为没有保存完成,所以没有算作丢失;但数据库有损坏,这个标记不一定可靠:{}。", list.join("、"))
    })
}

fn owner(base: &Snapshot) -> Option<&str> {
    base.info.as_ref()?["owner"].as_str().filter(|o| !o.is_empty())
}

/// 重要的提醒在前,逐项的清单在后:对话框只显示得下前面一部分。
fn report(status: Status, base: &Snapshot, errors: Option<ErrCounts>, best: &Candidate, notes: &[String]) -> String {
    let mut out = String::from(match status {
        Status::Healthy => {
            "没有发现损坏,数据库不需要修复,原文件没有改动。\n如果软件仍然报错,问题可能不在数据库文件。\n"
        }
        Status::Fixed => {
            "修复完成:只有索引损坏,已经重建,未发现数据丢失。\n启用后请打开软件,检查最近几天的单据是否齐全。\n"
        }
        _ => "已得到可以使用的数据库,但有数据损坏或丢失,请看完下面的情况再决定是否启用。\n",
    });
    match errors {
        Some(e) => out += &format!("原库校验错误:共 {} 处,其中索引 {} 处。\n", e.total(), e.index),
        None => out += "原库损坏较重,无法完成校验。\n",
    }
    for note in notes {
        out += &format!("注意:{note}\n");
    }
    let mut missing = best.missing(base);
    if let Some(s) = &best.salvage {
        // 推算的值与原来不同时,只写“生成器 X = 5000”会让人看不懂。
        for line in &mut missing.objects {
            let Some((name, value)) = line.strip_prefix("生成器 ").and_then(|l| l.split_once(" = ")) else { continue };
            if s.generators_guessed.iter().chain(&s.generators_unknown).any(|g| g == name) {
                *line = format!("自动编号 {name} 的当前值,原来是 {value}");
            }
        }
    }
    if !missing.unknown.is_empty() {
        out += &format!("注意:以下内容无法核对,可能有丢失:{}\n", missing.unknown.join("、"));
    }
    if !missing.objects.is_empty() {
        out += &format!("注意:以下内容没有恢复出来,软件可能因此出错(共 {} 项):\n", missing.objects.len());
        for name in &missing.objects {
            out += &format!("  {name}\n");
        }
    }
    let mut same = 0;
    for (table, n) in &base.rows {
        let (hidden, repeated) = (base.hidden(table), base.repeated(table));
        let unread = best.salvaged(table).is_some_and(|t| t.hidden > 0);
        let unknown = match best.unknown(base, table) {
            0 => String::new(),
            n if best.reached(base, table) => format!(";另有 {n} 条记录或修改无法判断是否保存过,其中一部分可能已进入新库,请核对"),
            n => format!(";另有 {n} 条记录或修改无法判断是否保存过,没有放入新库"),
        };
        // 不体现在记录数上的情况,有一样就不能说一致。
        let more = format!("{}{unknown}", best.rebuilding(base, table));
        // 重复的在上面说明中单独列出,这里不算。
        out += &match (n, best.snap.distinct(table)) {
            (Some(n), Some(m)) if hidden > 0 || repeated > 0 => {
                let mut line = format!("表 {table}:引擎读出 {n} 条");
                if repeated > 0 {
                    line += &format!("(其中 {repeated} 条是重复的或者别的表的)");
                }
                if hidden > 0 {
                    line += &format!(",另有至少 {hidden} 条在文件中却找不到");
                }
                let expected = n - repeated + hidden;
                let less = if m < expected { format!(",至少少 {} 条", expected - m) } else { String::new() };
                format!("{line};修复后 {m} 条{less}{more}\n")
            }
            // 具体的数目已在上面的说明中。
            (Some(n), Some(m)) if m >= *n && unread => format!("表 {table}:原有至少 {n} 条,修复后 {m} 条,仍有丢失{more}\n"),
            (Some(n), Some(m)) if m >= *n && !more.is_empty() => format!("表 {table}:原有 {n} 条,修复后 {m} 条{more}\n"),
            (Some(n), Some(m)) if m >= *n => {
                same += 1;
                continue;
            }
            (Some(n), Some(m)) => format!("表 {table}:原有 {n} 条,修复后 {m} 条,少 {} 条{more}\n", n - m),
            (Some(n), None) => format!("表 {table}:原有 {n} 条,修复后读不出来{unknown}\n"),
            (None, Some(m)) => {
                let live = base.live.get(table).copied();
                if best.rebuilding(base, table).is_empty() {
                    match live {
                        Some(live) => format!("表 {table}:原有至少 {live} 条,修复后 {m} 条,可能有丢失{more}\n"),
                        None => format!("表 {table}:原有条数无法统计,修复后 {m} 条,可能有丢失{more}\n"),
                    }
                } else {
                    let live = live.unwrap_or(0);
                    let less = if m < live { format!(",至少少 {} 条", live - m) } else { String::new() };
                    format!("表 {table}:引擎读不出来,文件中至少有 {live} 条记录;修复后 {m} 条{less}{more}\n")
                }
            }
            (None, None) => format!("表 {table}:没有救回来{unknown}\n"),
        };
    }
    out + &format!("记录数一致的表:{same} 个;修复后共 {} 条记录。\n", best.total())
}

impl Outcome {
    /// 用修复后的数据库替换原库。原库改名保留在同一目录,返回它的新路径。
    /// 失败后可以再试:原库仍然锁着。
    pub fn apply(&self) -> Result<PathBuf, String> {
        let new = self.repaired.as_ref().ok_or("没有可以启用的数据库")?;
        let stem = self.original.file_stem().unwrap_or_default().to_string_lossy();
        let ext = self.original.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let backup = self.original.with_file_name(format!("{stem}.original-{}{ext}", self.stamp));
        if backup.exists() {
            // 上一次替换到一半失败,而且没能改回原名。
            if self.original.exists() {
                return Err(format!("{} 已经存在", backup.display()));
            }
            fs::rename(&backup, &self.original)
                .map_err(|e| format!("原库现在的名字是 {},改回原名失败:{e}", backup.display()))?;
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
            let state = if self.original.exists() {
                "原数据库没有改动。".to_owned()
            } else {
                format!("请检查这两个文件:{} 和 {}", self.original.display(), backup.display())
            };
            return Err(format!("替换失败:{e}。{state}\n修复后的数据库在:{}", new.display()));
        }
        Ok(backup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(rows: i64, salvage: Option<Salvage>) -> Candidate {
        let snap = Snapshot { info: Some(Json::Null), rows: [("T".to_owned(), Some(rows))].into(), ..Default::default() };
        let directories = Directories::default();
        Candidate { path: PathBuf::new(), snap, failed_indexes: Vec::new(), mended: salvage.is_none(), salvage, directories, last: 0 }
    }

    #[test]
    fn salvage_replaces_only_a_worse_result() {
        let mended = candidate(100, None);
        let salvaged = |rows, incomplete| {
            let table = crate::salvage::TableSalvage { incomplete, ..Default::default() };
            candidate(rows, Some(Salvage { tables: vec![table], ..Default::default() }))
        };
        assert!(salvaged(101, 0).rescues_more_than(&mended, &Snapshot::default()));
        assert!(!salvaged(100, 0).rescues_more_than(&mended, &Snapshot::default()));
        // 多救回一条,却有许多条的数组或 BLOB 留空。
        assert!(!salvaged(101, 50).rescues_more_than(&mended, &Snapshot::default()));
        assert!(salvaged(151, 50).rescues_more_than(&mended, &Snapshot::default()));
    }

    /// 一张表 T 的目录损坏:引擎读出 `seen` 条,其中 `repeated` 条是重复的,文件中有 `live` 条。
    fn damaged(seen: i64, repeated: i64, live: i64) -> Snapshot {
        let of = |n| if n > 0 { [("T".to_owned(), n)].into() } else { BTreeMap::new() };
        Snapshot { live: of(live), repeated: of(repeated), damaged: ["T".to_owned()].into(), ..candidate(seen, None).snap }
    }

    fn rebuilt(rows: i64) -> Candidate {
        let table = crate::salvage::TableSalvage { table: "T".into(), ..Default::default() };
        let mut c = candidate(rows, Some(Salvage { tables: vec![table], ..Default::default() }));
        c.directories.rebuilt.insert("T".into(), Rebuilt { relation: 128, slots: 1, ..Default::default() });
        c
    }

    #[test]
    fn repeated_rows_do_not_count() {
        let base = damaged(100, 30, 90);
        assert_eq!((base.hidden("T"), base.expected("T")), (20, Some(90)));
        // 直接备份得到 100 条,其中 30 条是重复的,不如逐表抢救得到的 90 条。
        let copied = Candidate { snap: base.clone(), ..candidate(100, None) };
        assert!(copied.lacks_rows(&base) && !copied.complete(&base));
        assert!(rebuilt(90).rescues_more_than(&copied, &base) && !rebuilt(69).rescues_more_than(&copied, &base));
        let text = report(Status::Partial, &base, None, &rebuilt(90), &[]);
        assert!(text.contains("表 T:引擎读出 100 条(其中 30 条是重复的或者别的表的),另有至少 20 条在文件中却找不到;修复后 90 条。目录损坏,已重建,记录已找回\n"), "{text}");
        assert!(rebuilt(90).directory_notes(&base).is_empty());
        // 重建了整个指针页,或者有任何内容没有找回时,不能这样说。
        let sentence = |change: fn(&mut Candidate, &mut Snapshot)| {
            let (mut c, mut base) = (rebuilt(90), base.clone());
            change(&mut c, &mut base);
            c.rebuilding(&base, "T")
        };
        assert_eq!(sentence(|_, _| ()), FOUND);
        assert!(sentence(|c, _| c.directories.rebuilt.get_mut("T").unwrap().pages = 1).ends_with("都已救回;如果还有数据页损坏,其中的记录无法计数"));
        assert!(sentence(|c, _| c.directories.rebuilt.get_mut("T").unwrap().gaps = 1).ends_with("都已救回;如果还有数据页损坏,其中的记录无法计数"));
        assert!(sentence(|_, base| base.blank = true).ends_with("都已救回;如果还有数据页损坏,其中的记录无法计数"));
        let losses: [fn(&mut Candidate, &mut Snapshot); 6] = [
            |c, _| c.directories.rebuilt.get_mut("T").unwrap().left = 1,
            |c, _| c.salvage.as_mut().unwrap().tables[0].incomplete = 1,
            |c, _| c.salvage.as_mut().unwrap().tables[0].unknown = 1,
            |_, base| base.unknown = [("T".to_owned(), 1)].into(),
            |_, base| base.blobs_lost = ["T".to_owned()].into(),
            |_, base| base.live = [("T".to_owned(), 91)].into(),
        ];
        losses.into_iter().for_each(|change| assert!(sentence(change).contains("有内容没有找回")));
        let blobs = Snapshot { blobs_lost: ["T".to_owned()].into(), ..base.clone() };
        assert!(rebuilt(90).directory_notes(&blobs)[0].contains("长文本、图片等内容无法找回"));
        // 采用了有重复的一份时要说明。
        let text = report(Status::Partial, &base, None, &copied, &copied.directory_notes(&base));
        assert!(text.contains("修复后的数据库中有重复的记录") && text.contains("T 约 30 条") && text.contains("没有重建"), "{text}");
        assert!(text.contains("修复后 70 条,至少少 20 条"), "{text}");
    }

    /// 无法判断有没有保存过的记录:不影响各级别的比较,不算丢失,但也不能说一致。
    #[test]
    fn unknown_rows_are_neither_lost_nor_whole() {
        let base = Snapshot { unknown: [("T".to_owned(), 17)].into(), ..damaged(100, 0, 100) };
        let copied = candidate(100, None);
        assert!(!copied.lacks_rows(&base) && base.hidden("T") == 0);
        let text = report(Status::Partial, &base, None, &copied, &[]);
        assert!(text.contains("表 T:原有 100 条,修复后 100 条;另有 17 条记录或修改无法判断是否保存过,没有放入新库\n"), "{text}");
        assert!(text.contains("记录数一致的表:0 个"), "{text}");
        // 引擎用到了那些编号,或者没能清点:可能已经进来了。
        let maybe = ";另有 17 条记录或修改无法判断是否保存过,其中一部分可能已进入新库,请核对\n";
        let reached = Candidate { last: 500, ..candidate(104, None) };
        for (number, told) in [(499, true), (500, true), (501, false)] {
            let base = Snapshot { beyond: [("T".to_owned(), number)].into(), ..base.clone() };
            let text = report(Status::Partial, &base, None, &reached, &[]);
            assert!(text.contains(maybe) == told && text.contains("没有放入新库") != told, "{text}");
        }
        let text = report(Status::Partial, &Snapshot { unchecked: true, ..base.clone() }, None, &copied, &[]);
        assert!(text.contains(maybe), "{text}");
        let unreadable = Snapshot { rows: [("T".to_owned(), None)].into(), live: BTreeMap::new(), ..base.clone() };
        let text = report(Status::Partial, &unreadable, None, &candidate(0, None), &[]);
        assert!(text.contains("可能有丢失;另有 17 条") && !text.contains("至少少"), "{text}");
        let census = Census { unknown: [(128, 17)].into(), states_damaged: true, newest: 9, ..Default::default() };
        let note = |census: &Census, base: &Snapshot| states_note(census, base, &reached);
        assert!(note(&census, &base).unwrap().contains("文件头与各次保存的记录对不上,已在副本中调整,原文件没有改动") && note(&Census::default(), &base).is_none());
        assert!(note(&census, &base).unwrap().contains("没有放入新库"));
        let beyond = Snapshot { beyond: [("T".to_owned(), 500)].into(), ..base.clone() };
        assert!(note(&census, &beyond).unwrap().contains("有些记录无法判断是否保存过,其中一部分可能已进入新库,请核对"));
        let definitions = |n| note(&Census::default(), &Snapshot { definitions: Some(n), ..base.clone() });
        assert!(definitions(500).unwrap().contains("表的定义") && definitions(501).is_none());
        // 引擎不知道的表。
        let base = Snapshot { info: Some(json!({ "tables": ["A"], "ids": [129] })), ..Default::default() };
        assert!(note(&census, &base).unwrap().contains("另有 17 条记录所属的表找不到了"));
    }

    /// 记录数相同时,重建过目录的一份更好:前两级可能悄悄丢了 BLOB。除非它缺少别的内容。
    #[test]
    fn a_rebuilt_directory_wins_a_tie() {
        let base = damaged(100, 0, 100);
        let copied = candidate(100, None);
        assert!(!copied.lacks_rows(&base) && rebuilt(100).rescues_more_than(&copied, &base));
        let mut skipped = rebuilt(100);
        skipped.directories = Directories { skipped: [("T".to_owned(), "原因".to_owned())].into(), ..Default::default() };
        assert!(!skipped.rescues_more_than(&copied, &base));
        assert!(skipped.directory_notes(&base)[0].contains("T(原因)"));
    }

    #[test]
    fn guessed_generators_are_explained() {
        let list = |value: &str| -> BTreeMap<_, _> {
            KINDS.into_iter().map(|k| (k, Some(BTreeSet::from([if k == "生成器" { value.to_owned() } else { String::new() }])))).collect()
        };
        let base = Snapshot { objects: list("G = 5000"), ..candidate(1, None).snap };
        let salvage = Salvage { generators_guessed: vec!["G".into()], ..Default::default() };
        let mut best = candidate(1, Some(salvage));
        best.snap.objects = list("G = 4990");
        let text = report(Status::Partial, &base, None, &best, &[]);
        assert!(text.contains("  自动编号 G 的当前值,原来是 5000\n") && !text.contains("生成器"), "{text}");
    }

    #[test]
    fn unfinished_rows_are_mentioned_only_when_the_marks_are_doubtful() {
        let base = Snapshot { info: Some(json!({ "tables": ["A", "B"], "ids": [128, 129] })), ..Default::default() };
        let census = Census { pending: [(129, 7), (300, 1)].into(), ..Default::default() };
        let text = |errors| unfinished(errors, &base, &census);
        assert_eq!(text(Some(ErrCounts { page: 3, ..Default::default() })), None);
        for errors in [None, Some(ErrCounts { tip: 1, ..Default::default() }), Some(ErrCounts { record: 1, ..Default::default() })] {
            assert!(text(errors).unwrap().contains(":B 7 条。"));
        }
        assert_eq!(unfinished(None, &base, &Census::default()), None);
    }

    #[test]
    fn a_missing_check_is_reported() {
        assert_eq!(unchecked(&Census::default()), None);
        let text = unchecked(&Census { failed: Some("内存不足"), ..Default::default() }).unwrap();
        assert!(text.contains("没能直接从文件中核对记录数(内存不足)") && text.contains("重复的记录") && text.contains("别的表的记录"), "{text}");
    }

    #[test]
    fn hidden_rows_are_the_larger_of_both_counts() {
        let hidden = |seen, live, unlinked| {
            let of = |n| [("T".to_owned(), n)].into();
            Snapshot { rows: [("T".to_owned(), seen)].into(), live: of(live), unlinked: of(unlinked), ..Default::default() }.hidden("T")
        };
        assert_eq!([hidden(Some(100), 143, 0), hidden(Some(100), 100, 43), hidden(Some(100), 120, 43)], [43; 3]);
        assert_eq!([hidden(Some(100), 90, 0), hidden(None, 143, 43)], [0; 2]);
    }

    #[test]
    fn salvage_is_needed_when_rows_are_missing_or_unknown() {
        let base = |rows| Snapshot { info: Some(Json::Null), rows: [("T".to_owned(), rows)].into(), ..Default::default() };
        assert!(!candidate(100, None).lacks_rows(&base(Some(100))));
        assert!(candidate(99, None).lacks_rows(&base(Some(100))));
        assert!(candidate(99, None).lacks_rows(&base(None)));
        assert!(candidate(99, None).lacks_rows(&Snapshot::default()));
        // 引擎说有 100 条,文件中却有 120 条。
        let hidden = Snapshot { live: [("T".to_owned(), 120)].into(), ..base(Some(100)) };
        assert!(candidate(100, None).lacks_rows(&hidden) && !candidate(120, None).lacks_rows(&hidden));
    }

    #[test]
    fn incomplete_engine_log_counts_as_system_damage() {
        const USER: &str = "\tIndex 1 is corrupt (record 7 have missing entries) in table ORDERS (130)\n";
        const SYSTEM: &str = "\tIndex 1 is corrupt (record 7 have missing entries) in table RDB$FUNCTION_ARGUMENTS (15)\n";
        let damaged = |log: &str, index| system_index_damaged(log.as_bytes(), index, |_| ());
        assert!(!damaged("", 0));
        assert!(!damaged(USER, 1));
        assert!(damaged(SYSTEM, 1));
        assert!(damaged(&format!("{USER}{SYSTEM}"), 2));
        // 日志是空的,或者少了一行。
        assert!(damaged("", 1));
        assert!(damaged(USER, 2));
    }
}
