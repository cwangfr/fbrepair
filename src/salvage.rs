//! 级别 3:逐表抢救。只取结构建一个空库,再把能读出的记录一条一条复制过去。
//!
//! 直接扫描文件得到每张表可能存在的记录号,按 `RDB$DB_KEY` 逐条读取,所以坏掉的一条不影响其他的。
//! 引擎崩溃或停住时换新进程继续:复制到哪里,与复制的记录在同一个事务中写进新库,既不会重复,也不会遗漏。
//!
//! 只能用于没有经过修补的副本:修补会删掉读不懂的记录。

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};
use windows_sys::Win32::Globalization::CP_ACP;

use crate::{
    census::{Fate, Older, View},
    fb::{
        consts::*,
        db::{attach, copy_blob, AttachOpts, Column, CopyError, Db, Statement, Transaction, Value},
        from_code_page, svc, Fb, FbError,
    },
    header::Header,
    pointer::Directory,
    rawpage::{data_pages, db_key, max_records_per_page, PageRef},
    repair::{die, quoted, say, say_item, text, Ctx, IDLE_LIMIT, READ, SALVAGING, STALLED, USER_TABLES},
};

/// 每处理这么多条提交一次。
const BATCH: u32 = 1000;
/// 一张表崩溃超过这么多次后,每次崩溃跳过整页。
const CRASHES_BEFORE_PAGES: u32 = 100;
/// 测试时可以减小。
fn crashes_before_pages() -> u32 {
    let set = if cfg!(feature = "test-hooks") { std::env::var("FBREPAIR_CRASHES_BEFORE_PAGES").ok() } else { None };
    set.and_then(|v| v.parse().ok()).unwrap_or(CRASHES_BEFORE_PAGES)
}

/// 连续跳过这么多页,放弃这张表。
const PAGES_BEFORE_GIVING_UP: u32 = 20;
/// 在这么多条不同的记录上停住,放弃这张表:每次停住都要等很久才能确定。
const MAX_STALLS: u32 = 3;
/// 好页和坏页交替出现时,上面的限制不起作用,所以还有一个总数。
const MAX_CRASHES: u32 = 1000;
/// 连续这么多次什么都没做就崩溃,放弃逐表抢救。
const MAX_IDLE_CRASHES: u32 = 3;
const REPORT_EVERY: Duration = Duration::from_secs(2);
/// 每个进程最多写这么多条读取错误到日志:一张大表可能有几百万条。
const LOGGED_ERRORS: u32 = 20;
/// 写进 rejected.csv 的 BLOB 最多这么长。
const CSV_BLOB: usize = 1 << 20;

pub(crate) const REJECTED: &str = "rejected.csv";

/// 一张表抢救的结果。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TableSalvage {
    pub table: String,
    pub copied: u64,
    /// 引擎报错或崩溃的记录。放弃一张表时,没有再读的也算在这里。
    pub unreadable: u64,
    /// 引擎说没有这条记录,而文件中的内容也说明它已经删除,或者插入没有提交。不算丢失。
    pub absent: u64,
    /// 引擎说没有这条记录,但按文件中的内容它是有效的:引擎找不到它所在的页,或者弄错了事务的状态。
    pub hidden: u64,
    /// 引擎没有给出这条记录,而从文件中看不出它有没有提交过。不算丢失。
    pub unknown: u64,
    /// `unknown` 中有多少条是引擎报错或崩溃的。
    pub unknown_unreadable: u64,
    /// 新库不接受,写进了 rejected.csv。
    pub rejected: u64,
    /// 读不出来、改成空值的 BLOB。
    pub blobs_lost: u64,
    /// 有数组内容没有复制。
    pub arrays_lost: bool,
    /// 有数组内容没有复制的记录数。
    pub array_rows: u64,
    /// 放进了新库、但有数组或 BLOB 留空的记录数。
    pub incomplete: u64,
    pub gave_up: bool,
}

impl TableSalvage {
    /// 引擎读这条记录时报错或崩溃。
    fn failed(&mut self, kept: Kept) {
        self.unknown_unreadable += u64::from(kept == Kept::Unknown);
        self.skip(kept);
    }

    /// 一条没有得到的记录。
    fn skip(&mut self, kept: Kept) {
        *match kept {
            Kept::Live => &mut self.unreadable,
            Kept::Unknown => &mut self.unknown,
            Kept::Gone => &mut self.absent,
        } += 1;
    }
}

/// 逐表抢救的结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Salvage {
    pub tables: Vec<TableSalvage>,
    /// 当前值读不出来,按主键的最大值推算的生成器。
    pub generators_guessed: Vec<String>,
    /// 当前值读不出来,也推算不了的生成器。
    pub generators_unknown: Vec<String>,
    /// 原来启用、现在没能重新启用的触发器。
    pub triggers_off: Vec<String>,
}

impl Salvage {
    pub(crate) fn rejected(&self) -> u64 {
        self.tables.iter().map(|t| t.rejected).sum()
    }

    /// 放进了新库、但有内容留空的记录数。
    pub(crate) fn incomplete(&self) -> u64 {
        self.tables.iter().map(|t| t.incomplete).sum()
    }

    pub(crate) fn array_rows(&self) -> u64 {
        self.tables.iter().map(|t| t.array_rows).sum()
    }

    /// 给操作人员看的说明:只要丢了东西就写明。
    pub(crate) fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for t in &self.tables {
            let mut parts = Vec::new();
            let mut add = |n: u64, text: &str| {
                if n > 0 {
                    parts.push(format!("有 {n} {text}"));
                }
            };
            add(t.unreadable, "条记录读不出来");
            add(t.unknown_unreadable, "条记录读不出来,也无法判断是否保存过");
            add(t.hidden, "条记录还在文件中,但因损坏找不到,没有救回");
            add(t.rejected, &format!("条记录不符合表的规则,没有放进新库,另存在工作目录的 {REJECTED} 中(很长的内容只保留开头)"));
            add(t.blobs_lost, "处长文本或图片读不出来,已留空");
            add(t.array_rows, "条记录的数组内容没有救回,已留空");
            if t.gave_up {
                parts.push("损坏太重,没有全部读完,没有读的都算作读不出来".into());
            }
            if !parts.is_empty() {
                notes.push(format!("表 {}:{}。", t.table, parts.join(";")));
            }
        }
        if notes.is_empty() {
            notes.push("逐表抢救时没有发现读不出来的记录。".into());
        }
        notes.push("整页损坏或丢失的记录无法逐条计数,是否有丢失请看各表的记录数。".into());
        let mut list = |names: &[String], text: &str| {
            if !names.is_empty() {
                notes.push(format!("{text}:{}", names.join("、")));
            }
        };
        list(&self.generators_guessed, "以下自动编号的当前值读不出来,已按表中最大的编号推算,请技术人员核对");
        list(&self.generators_unknown, "以下自动编号的当前值读不出来,也无法推算,新单据的编号可能重复,请技术人员设置");
        list(&self.triggers_off, "以下触发器没能重新启用,软件可能因此出错");
        notes
    }
}

// ---- 子进程一侧 ----

/// 写新库。不执行数据库触发器。
const WRITE: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: false, no_db_triggers: true };

pub(crate) fn job(fb: &Fb, args: &[&str]) -> Result<Json, FbError> {
    match *args {
        ["salvage-prepare", work, new, index] => prepare(fb, work, new, index),
        ["salvage-done", new] => {
            Ok(json!(load(&attach(fb, new, &WRITE)?.use_dialect_3())?.iter().all(|p| p.done)))
        }
        ["salvage-copy", work, new, index, csv, plan] => {
            let plan = serde_json::from_str(plan).map_err(|e| io::Error::other(e.to_string()))?;
            copy(fb, work, new, index, csv, &plan)
        }
        ["salvage-generators", work, new, skip] => generators(fb, work, new, skip.parse().unwrap_or(0)),
        ["salvage-finish", new] => finish(fb, new),
        _ => Err(io::Error::other(format!("未知的任务: {args:?}")).into()),
    }
}

/// 新库中临时用的表,记录进度。`KIND`:见下面三个常量。
const STATE: &str = "CREATE TABLE FBREPAIR$STATE (KIND INTEGER, NUM INTEGER, \
                     NAME CHAR(31) CHARACTER SET UNICODE_FSS, STATE VARCHAR(8000) CHARACTER SET NONE)";
/// 每张表一行,`STATE` 是 [`Progress`]。
const TABLE: i64 = 0;
/// 原来启用的触发器。
const TRIGGER: i64 = 1;
/// 生成器,`STATE` 是它的值,读不出来时为空。
const GENERATOR: i64 = 2;

/// 用户建在表上的触发器。CHECK 约束也由触发器实现,但它们的系统标志不为 0,保持启用。
const USER_TRIGGERS: &str = "COALESCE(RDB$SYSTEM_FLAG, 0) = 0 AND RDB$RELATION_NAME IS NOT NULL";

/// 一张表复制到哪里。
#[derive(Clone, Default, Serialize, Deserialize)]
struct Progress {
    counts: TableSalvage,
    relation: u16,
    /// 最后处理的记录号。
    last: Option<u64>,
    done: bool,
    /// 连续跳过的页数。
    skipped_pages: u32,
    /// 此时 rejected.csv 的长度。续跑时截到这里,这个文件也不会有重复。
    csv: u64,
}

impl Progress {
    #[cfg(feature = "test-hooks")]
    fn handled(&self) -> u64 {
        let c = &self.counts;
        c.copied + c.unreadable + c.absent + c.hidden + c.unknown + c.rejected
    }
}

/// 扫描文件,在新库中建立进度表,停用触发器。
fn prepare(fb: &Fb, work: &str, new: &str, index: &str) -> Result<Json, FbError> {
    // 已经联机时引擎可能报错;没有联机的话,下面会连接不上。
    let _ = svc::bring_online(fb, new);
    let source = attach(fb, work, &READ)?.use_dialect_3();
    let mut tables: Vec<Progress> = Vec::new();
    let sql = format!("SELECT RDB$RELATION_NAME, RDB$RELATION_ID {USER_TABLES}");
    for row in source.query(&sql, &[])? {
        let relation = integer(row.get(1)).and_then(|id| u16::try_from(id).ok());
        let table = text(row.first());
        let relation = relation.ok_or_else(|| io::Error::other(format!("表 {table} 没有编号")))?;
        tables.push(Progress { counts: TableSalvage { table, ..Default::default() }, relation, ..Default::default() });
    }
    tables.sort_by(|a, b| a.counts.table.cmp(&b.counts.table));
    let generators = generator_names(&source)?;
    source.close()?;
    // 不在表清单中的数据页:多半属于删除了的表,但也可能是表的定义丢了。
    for (relation, (pages, released)) in Index::open(index, work)?.summary()? {
        // 编号小于 128 的是系统表。
        if relation >= 128 && !tables.iter().any(|t| t.relation == relation) {
            say(json!({ "log": format!("编号为 {relation} 的表不在清单中,文件中有它的 {pages} 个数据页,其中 {released} 个已释放") }));
        }
    }

    let target = attach(fb, new, &WRITE)?.use_dialect_3();
    target.exec(STATE)?;
    let tx = target.begin()?;
    let mut insert = tx.prepare("INSERT INTO FBREPAIR$STATE VALUES (?, ?, ?, ?)")?;
    for (i, table) in tables.iter().enumerate() {
        insert.execute(&tx, &[Value::Int(TABLE), Value::Int(i as i64), Value::Null, encode(table)])?;
    }
    for (i, name) in generators.iter().enumerate() {
        insert.execute(&tx, &[Value::Int(GENERATOR), Value::Int(i as i64), Value::Bytes(name.clone().into()), Value::Null])?;
    }
    tx.query(
        &format!(
            "INSERT INTO FBREPAIR$STATE (KIND, NAME) SELECT {TRIGGER}, RDB$TRIGGER_NAME FROM RDB$TRIGGERS \
             WHERE {USER_TRIGGERS} AND COALESCE(RDB$TRIGGER_INACTIVE, 0) = 0"
        ),
        &[],
    )?;
    // 一条语句全部停用:逐个 ALTER TRIGGER 每次都会给表增加一个格式版本,而版本数有上限。
    tx.query(&format!("UPDATE RDB$TRIGGERS SET RDB$TRIGGER_INACTIVE = 1 WHERE {USER_TRIGGERS}"), &[])?;
    drop(insert);
    tx.commit()?;
    target.close()?;
    Ok(json!({ "tables": tables.len(), "generators": generators.len() }))
}

fn encode(p: &Progress) -> Value {
    Value::Bytes(serde_json::to_vec(p).expect("进度可以序列化"))
}

fn integer(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

fn load(target: &Db) -> Result<Vec<Progress>, FbError> {
    let mut rows = target.query(&format!("SELECT NUM, STATE FROM FBREPAIR$STATE WHERE KIND = {TABLE}"), &[])?;
    rows.sort_by_key(|r| integer(r.first()));
    let parse = |r: &Vec<Value>| match r.get(1) {
        Some(Value::Bytes(b)) => serde_json::from_slice(b).map_err(|e| io::Error::other(e.to_string()).into()),
        _ => Err(io::Error::other("进度表不完整").into()),
    };
    rows.iter().map(parse).collect()
}

/// 用户的生成器。系统标志不为 0 的是引擎自己的计数器。
fn generator_names(db: &Db) -> Result<Vec<String>, FbError> {
    let sql = "SELECT RDB$GENERATOR_NAME FROM RDB$GENERATORS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 \
               PLAN (RDB$GENERATORS NATURAL)";
    let mut names: Vec<_> = db.query(sql, &[])?.iter().map(|r| text(r.first())).collect();
    names.sort();
    Ok(names)
}

/// 接下来怎么做,由主程序根据上几次崩溃的位置决定。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Plan {
    /// 先逐条提交这么多条,每条读之前先报告,这样能知道是哪一条使引擎崩溃。
    careful: u32,
    bad: Option<Bad>,
}

/// 使引擎崩溃或停住的位置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Bad {
    table: usize,
    /// None 表示还没有开始读记录。
    record: Option<u64>,
    how: How,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum How {
    /// 原样再试一次:也许与这一条无关。
    Again,
    /// 再试一次,不读 BLOB。
    NoBlobs,
    Skip,
    /// 跳过这一页从这条开始的全部记录。
    SkipPage,
    /// 放弃这张表的其余部分。
    Abandon,
}

/// 源库的引擎已不可用:立即结束,由主程序换新进程继续。不能断开连接,那样可能停住。
fn crash(e: &FbError) -> ! {
    say(json!({ "log": format!("引擎内部错误: {e}") }));
    die(3)
}

/// 新库不能再写。先说明原因,再直接结束:清理时要用到损坏的库,可能停住。
fn refuse(e: &FbError) -> ! {
    say(json!({ "error": e.to_string() }));
    die(1)
}

/// 测试用:处理到指定位置时假装崩溃。格式是 `时机|表|第几条`,时机为 `from` 时从这一条起每条都崩溃;
/// 或者 `random|种子`,在各个时机随机崩溃。
#[cfg(feature = "test-hooks")]
fn crash_hook(when: &str, table: &str, n: u64) {
    use sha2::{Digest, Sha256};
    let Ok(hook) = std::env::var("FBREPAIR_SALVAGE_CRASH") else { return };
    if let Some(seed) = hook.strip_prefix("random|") {
        // 每次运行的随机数不同,否则会一直在同一处崩溃。
        static RUN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let run = *RUN.get_or_init(|| {
            let path = std::env::var("FBREPAIR_SALVAGE_RUNS").expect("要指定记录次数的文件");
            let run = fs::read_to_string(&path).ok().and_then(|n| n.parse().ok()).unwrap_or(0);
            fs::write(path, (run + 1).to_string()).unwrap();
            run
        });
        let hash = Sha256::digest(format!("{seed}|{run}|{when}|{table}|{n}"));
        // 成批提交的时机少,所以多崩溃一些。
        let one_in = if when.starts_with("bulk") { 3 } else { 2500 };
        if u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]) % one_in == 0 {
            say(json!({ "log": format!("假装崩溃: {when} {table} {n}") }));
            die(3);
        }
        return;
    }
    let from = hook.strip_prefix(&format!("from|{table}|")).and_then(|v| v.parse::<u64>().ok());
    if hook == format!("{when}|{table}|{n}") || (when == "read" && from.is_some_and(|first| n >= first)) {
        die(3);
    }
}

struct Copier<'d> {
    source: Transaction<'d>,
    target: &'d Db<'d>,
    /// 这一批的事务。只在提交的过程中为 None。
    tx: Option<Transaction<'d>>,
    save: Statement<'d>,
    csv: Rejects,
    /// 还要逐条提交多少条。
    careful: u32,
    /// 这一批已经处理的条数。
    pending: u32,
    logged: u32,
    reported: Instant,
}

fn copy(fb: &Fb, work: &str, new: &str, index: &str, csv: &str, plan: &Plan) -> Result<Json, FbError> {
    let target = attach(fb, new, &WRITE)?.use_dialect_3();
    let mut tables = load(&target)?;
    // 上次复制完之后才崩溃的,不必再打开损坏的库。
    if tables.iter().all(|p| p.done) {
        target.close()?;
        return Ok(Json::Null);
    }
    let source = attach(fb, work, &READ)?.use_dialect_3();
    copy_tables(&source, &target, &mut tables, index, work, csv, plan)?;
    if let Err(e) = target.close() {
        refuse(&e);
    }
    #[cfg(feature = "test-hooks")]
    crash_hook("disconnect", "", 0);
    // 不断开损坏的库:引擎可能在那时崩溃或停住。
    say(json!({ "done": null }));
    die(0)
}

/// 出错时:还没有读损坏的库就返回错误,之后则直接结束进程。
fn copy_tables<'d>(
    source: &'d Db<'d>,
    target: &'d Db<'d>,
    tables: &mut [Progress],
    index: &str,
    work: &str,
    csv: &str,
    plan: &Plan,
) -> Result<(), FbError> {
    let mut index = Index::open(index, work)?;
    let csv = Rejects::open(csv, tables.iter().map(|t| t.csv).max().unwrap_or(0))?;
    let tx = target.begin()?;
    let save = tx.prepare(&format!("UPDATE FBREPAIR$STATE SET STATE = ? WHERE KIND = {TABLE} AND NUM = ?"))?;
    let mut copier = Copier {
        source: source.begin_read()?,
        target,
        tx: Some(tx),
        save,
        csv,
        careful: plan.careful,
        pending: 0,
        logged: 0,
        reported: Instant::now(),
    };
    let count = tables.len();
    for (i, p) in tables.iter_mut().enumerate().filter(|(_, p)| !p.done) {
        let bad = plan.bad.as_ref().filter(|b| b.table == i);
        copier.report(i, count, p);
        copier.table(i, count, p, &mut index, bad);
    }
    // 只清理新库的部分,否则断不开。损坏的库中的事务不去结束它。
    let Copier { source, .. } = copier;
    std::mem::forget(source);
    Ok(())
}

/// 一张表的查询和插入语句,列的顺序相同。
struct Statements<'d> {
    select: Statement<'d>,
    insert: Statement<'d>,
    names: Vec<String>,
    columns: Vec<Column>,
}

impl<'d> Copier<'d> {
    fn tx(&self) -> &Transaction<'d> {
        self.tx.as_ref().expect("上一批提交后已开始新的事务")
    }

    fn report(&mut self, i: usize, count: usize, p: &Progress) {
        self.reported = Instant::now();
        say(json!({ "salvage": { "at": i, "count": count, "table": p.counts.table, "copied": p.counts.copied } }));
    }

    fn table(&mut self, i: usize, count: usize, p: &mut Progress, index: &mut Index, bad: Option<&Bad>) {
        if self.careful > 0 {
            say(json!({ "trying": [i, null] }));
        }
        let statements = match bad {
            Some(Bad { how: How::Abandon, .. }) => Ok(None),
            _ => self.open(&p.counts.table),
        };
        // 说明原因之前不能清理这些语句,所以错误不从这里传出去。
        match statements {
            Ok(mut statements) => {
                if let Err(e) = self.rows(i, count, p, index, bad, statements.as_mut()) {
                    refuse(&e);
                }
            }
            Err(e) => refuse(&e),
        }
    }

    /// 逐条复制。没有 `statements` 时放弃这张表。
    fn rows(
        &mut self,
        i: usize,
        count: usize,
        p: &mut Progress,
        index: &mut Index,
        bad: Option<&Bad>,
        statements: Option<&mut Statements>,
    ) -> Result<(), FbError> {
        let mut abandon = statements.is_none();
        if let Some(statements) = statements {
            let mut pages = index.records(p.relation, p.last)?;
            'pages: while let Some(records) = pages.next()? {
                for (n, &(record, kept)) in records.iter().enumerate() {
                    let how = bad.filter(|b| b.record == Some(record)).map(|b| b.how);
                    if how == Some(How::SkipPage) {
                        records[n..].iter().for_each(|r| p.counts.skip(r.1));
                        p.last = records.last().map(|r| r.0);
                        p.skipped_pages += 1;
                        self.commit(i, p)?;
                        if p.skipped_pages >= PAGES_BEFORE_GIVING_UP {
                            abandon = true;
                            break 'pages;
                        }
                        break;
                    }
                    if self.careful > 0 {
                        say(json!({ "trying": [i, record] }));
                    }
                    #[cfg(feature = "test-hooks")]
                    if how != Some(How::Skip) {
                        crash_hook("read", &p.counts.table, p.handled() + 1);
                    }
                    if how == Some(How::Skip) {
                        p.counts.failed(kept);
                    } else {
                        self.record(i, p, statements, (record, kept), how == Some(How::NoBlobs))?;
                    }
                    p.last = Some(record);
                    #[cfg(feature = "test-hooks")]
                    crash_hook("row", &p.counts.table, p.handled());
                    self.pending += 1;
                    if self.careful > 0 || self.pending >= BATCH {
                        self.commit(i, p)?;
                    }
                    if self.careful > 0 {
                        self.careful -= 1;
                        if self.careful == 0 {
                            say(json!({ "trying": null }));
                        }
                    }
                    if self.reported.elapsed() >= REPORT_EVERY {
                        self.report(i, count, p);
                    }
                }
            }
        }
        if abandon {
            let mut pages = index.records(p.relation, p.last)?;
            while let Some(records) = pages.next()? {
                records.iter().for_each(|r| p.counts.skip(r.1));
                p.last = records.last().map(|r| r.0);
            }
            p.counts.gave_up = true;
        }
        p.done = true;
        self.commit(i, p)
    }

    /// 编译一张表的语句。做不到时返回 None:这张表救不了。
    fn open(&mut self, table: &str) -> Result<Option<Statements<'d>>, FbError> {
        // 以新库的列为准:它来自原库的结构,又没有损坏。计算列不复制。
        let columns = "SELECT R.RDB$FIELD_NAME FROM RDB$RELATION_FIELDS R \
                       JOIN RDB$FIELDS F ON F.RDB$FIELD_NAME = R.RDB$FIELD_SOURCE \
                       WHERE R.RDB$RELATION_NAME = ? AND F.RDB$COMPUTED_BLR IS NULL ORDER BY R.RDB$FIELD_POSITION, 1";
        let names: Vec<_> = self.tx().query(columns, &[Value::Bytes(table.into())])?.iter().map(|r| text(r.first())).collect();
        if names.is_empty() {
            say(json!({ "log": format!("新库中没有表 {table}") }));
            return Ok(None);
        }
        let list: Vec<_> = names.iter().map(|n| quoted(n)).collect();
        let (list, marks, ident) = (list.join(", "), vec!["?"; names.len()].join(", "), quoted(table));
        let mut select = match self.source.prepare(&format!("SELECT {list} FROM {ident} WHERE RDB$DB_KEY = ?")) {
            Ok(select) => select,
            Err(e) => {
                self.source_error(table, None, &e);
                return Ok(None);
            }
        };
        let insert = match self.tx().prepare(&format!("INSERT INTO {ident} ({list}) VALUES ({marks})")) {
            Ok(insert) => insert,
            Err(e) if fatal(&e) => return Err(e),
            Err(e) => {
                say(json!({ "log": format!("表 {table} 无法写入: {e}") }));
                return Ok(None);
            }
        };
        let columns = select.columns();
        Ok(Some(Statements { select, insert, names, columns }))
    }

    /// 从源库读取时出错。引擎已不可用时换新进程,否则记入日志后继续。
    fn source_error(&mut self, table: &str, record: Option<u64>, e: &FbError) {
        // 有的错误不是 bugcheck,却也使整个连接失效。不检查的话,后面好的记录会全部算作读不出来。
        if e.is_bugcheck() || self.source.query("SELECT 1 FROM RDB$DATABASE", &[]).is_err() {
            crash(e);
        }
        self.logged += 1;
        if self.logged <= LOGGED_ERRORS {
            let record = record.map_or(String::new(), |r| format!(" 记录 {r}"));
            say(json!({ "log": format!("表 {table}{record}: {e}") }));
        } else if self.logged == LOGGED_ERRORS + 1 {
            say(json!({ "log": "其余的读取错误不再逐条记录" }));
        }
    }

    /// 复制一条记录,计入相应的个数。返回错误表示新库不能再写,逐表抢救只能中止。
    /// `kept` 是文件中的内容说明了什么。
    fn record(
        &mut self,
        i: usize,
        p: &mut Progress,
        s: &mut Statements,
        (record, kept): (u64, Kept),
        no_blobs: bool,
    ) -> Result<(), FbError> {
        let key = Value::Bytes(db_key(p.relation, record).to_vec());
        let row = s.select.execute(&self.source, &[key]).and_then(|()| s.select.fetch());
        // 查询出错时游标可能没有打开,关闭它的错误没有意义。
        let _ = s.select.close_cursor();
        let row = match row {
            Ok(Some(row)) => row,
            Ok(None) => {
                match kept {
                    Kept::Live => p.counts.hidden += 1,
                    _ => p.counts.skip(kept),
                }
                return Ok(());
            }
            Err(e) => {
                self.source_error(&p.counts.table, Some(record), &e);
                p.counts.failed(kept);
                return Ok(());
            }
        };

        let is_blob = |(c, v): (&Column, &Value)| c.sqltype == SQL_BLOB && *v != Value::Null;
        if self.careful > 0 && !no_blobs && s.columns.iter().zip(&row).any(is_blob) {
            say(json!({ "trying": [i, record, "blob"] }));
        }
        #[cfg(feature = "test-hooks")]
        if !no_blobs && s.columns.iter().zip(&row).any(is_blob) {
            crash_hook("blob", &p.counts.table, p.handled() + 1);
        }
        let blobs_lost = p.counts.blobs_lost;
        let (mut values, mut array, mut reason) = (row.clone(), false, None);
        for (value, column) in values.iter_mut().zip(&s.columns) {
            let Value::Int(id) = *value else { continue };
            match column.sqltype {
                // 数组的内容存放在标识所指的地方,标识在新库中没有意义。
                SQL_ARRAY => {
                    *value = Value::Null;
                    array = true;
                }
                SQL_BLOB if no_blobs => {
                    *value = Value::Null;
                    p.counts.blobs_lost += 1;
                }
                SQL_BLOB => match copy_blob(&self.source, id, self.tx()) {
                    Ok(new) => *value = Value::Int(new),
                    Err(CopyError::Read(e)) => {
                        self.source_error(&p.counts.table, Some(record), &e);
                        *value = Value::Null;
                        p.counts.blobs_lost += 1;
                    }
                    Err(CopyError::Write(e)) if fatal(&e) => return Err(e),
                    Err(CopyError::Write(e)) => reason = Some(e),
                },
                _ => {}
            }
        }
        if array {
            p.counts.arrays_lost = true;
            p.counts.array_rows += 1;
        }
        if reason.is_none() {
            match s.insert.execute(self.tx(), &values) {
                Ok(()) => {
                    p.counts.copied += 1;
                    p.counts.incomplete += u64::from(array || p.counts.blobs_lost > blobs_lost);
                    p.skipped_pages = 0;
                    return Ok(());
                }
                Err(e) if fatal(&e) => return Err(e),
                Err(e) => reason = Some(e),
            }
        }
        // 新库不接受这条记录(违反约束、内容不合法):另存。
        let mut cells = Vec::new();
        for ((old, new), column) in row.iter().zip(&values).zip(&s.columns) {
            cells.push(match old {
                Value::Int(id) if matches!(column.sqltype, SQL_BLOB | SQL_ARRAY) => match new {
                    Value::Null => "(读不出来)".to_owned(),
                    _ => self.blob_cell(&p.counts.table, record, *id, column),
                },
                old => cell(old, column),
            });
        }
        if p.counts.rejected == 0 {
            self.csv.line(["表", "原因"].into_iter().chain(s.names.iter().map(String::as_str)))?;
        }
        let reason = reason.map_or(String::new(), |e| e.text.replace('\n', " "));
        self.csv.line([&p.counts.table[..], &reason].into_iter().chain(cells.iter().map(String::as_str)))?;
        p.counts.rejected += 1;
        Ok(())
    }

    fn blob_cell(&mut self, table: &str, record: u64, id: i64, column: &Column) -> String {
        match self.source.read_blob(id, CSV_BLOB) {
            Ok((content, more)) => {
                let shown = if column.subtype == 1 { decode(&content, column.scale) } else { hex(&content) };
                shown + if more { "(太长,后面的没有保存)" } else { "" }
            }
            Err(e) => {
                self.source_error(table, Some(record), &e);
                "(读不出来)".into()
            }
        }
    }

    /// 提交这一批记录和进度。rejected.csv 先写到磁盘,它的长度随进度一起提交。
    fn commit(&mut self, i: usize, p: &mut Progress) -> Result<(), FbError> {
        #[cfg(feature = "test-hooks")]
        let one_by_one = self.careful > 0;
        #[cfg(feature = "test-hooks")]
        let hook = |bulk: &str, careful: &str, p: &Progress| {
            crash_hook(if one_by_one { careful } else { bulk }, &p.counts.table, p.handled())
        };
        #[cfg(feature = "test-hooks")]
        hook("bulk-sync", "sync", p);
        p.csv = self.csv.sync()?;
        #[cfg(feature = "test-hooks")]
        hook("bulk-synced", "synced", p);
        let tx = self.tx.take().expect("上一批提交后已开始新的事务");
        self.save.execute(&tx, &[encode(p), Value::Int(i as i64)])?;
        #[cfg(feature = "test-hooks")]
        hook("bulk-saved", "saved", p);
        tx.commit()?;
        #[cfg(feature = "test-hooks")]
        hook("bulk-commit", "committed", p);
        // 必须在提交之后开始:事务看不到在它开始之后提交的进度,再更新就会冲突。
        self.tx = Some(self.target.begin()?);
        self.pending = 0;
        #[cfg(feature = "test-hooks")]
        if self.careful == 0 {
            crash_hook("commit", &p.counts.table, p.handled());
        }
        Ok(())
    }
}

/// 写新库时的错误与这一条记录无关,继续下去也写不进:磁盘写满、读写错误、内存不足、引擎内部错误。
fn fatal(e: &FbError) -> bool {
    e.is_bugcheck() || e.gds.iter().any(|code| [ISC_IO_ERROR, ISC_DB_CORRUPT, ISC_VIRMEMEXH].contains(code))
}

/// 新库不接受的记录。
struct Rejects {
    path: String,
    file: Option<File>,
    len: u64,
    /// 还没有写到磁盘。
    dirty: bool,
}

impl Rejects {
    /// `len` 是最后一次提交时的长度,之后的内容会重新写。
    fn open(path: &str, len: u64) -> io::Result<Rejects> {
        let file = if len > 0 {
            let mut file = OpenOptions::new().write(true).open(path)?;
            file.set_len(len)?;
            file.seek(SeekFrom::End(0))?;
            Some(file)
        } else {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => None,
            }
        };
        Ok(Rejects { path: path.into(), file, len, dirty: false })
    }

    fn line<'a>(&mut self, cells: impl Iterator<Item = &'a str>) -> io::Result<()> {
        let mut out = csv::WriterBuilder::new().terminator(csv::Terminator::CRLF).from_writer(Vec::new());
        out.write_record(cells)?;
        let line = out.into_inner().map_err(|e| io::Error::other(e.to_string()))?;
        let file = match &mut self.file {
            Some(file) => file,
            None => {
                let mut file = File::create(&self.path)?;
                file.write_all("\u{feff}".as_bytes())?;
                self.len = 3;
                self.file.insert(file)
            }
        };
        file.write_all(&line)?;
        self.len += line.len() as u64;
        self.dirty = true;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<u64> {
        if let Some(file) = self.file.as_ref().filter(|_| self.dirty) {
            file.sync_data()?;
            self.dirty = false;
        }
        Ok(self.len)
    }
}

/// `charset` 是字符集(低 8 位)和排序规则。
fn decode(bytes: &[u8], charset: i16) -> String {
    match code_page(charset & 0xff) {
        CP_ACP => match std::str::from_utf8(bytes) {
            Ok(s) => s.to_owned(),
            // 只是末尾的一个字没有取完(太长的文本),前面的已经看得出是 UTF-8。
            Err(e) if e.error_len().is_none() && !bytes[..e.valid_up_to()].is_ascii() => {
                String::from_utf8_lossy(bytes).into_owned()
            }
            Err(_) => from_code_page(bytes, CP_ACP),
        },
        declared => from_code_page(bytes, declared),
    }
}

/// Firebird 的字符集(`RDB$CHARACTER_SETS` 中的编号)对应的 Windows 代码页。
/// 没有说明实际编码的(NONE、ASCII)、应为 UTF-8 的和 Windows 没有的返回 `CP_ACP`:先看是不是 UTF-8,再按系统的代码页。
fn code_page(charset: i16) -> u32 {
    match charset {
        5 | 68 => 932, // SJIS_0208、CP943C
        6 => 20932,    // EUCJ_0208
        9 => 737,
        10 => 437,
        11 => 850,
        12 => 865,
        13 => 860,
        14 => 863,
        15 => 775,
        16 => 858,
        17 => 862,
        18 => 864,
        21 => 1252, // ISO8859_1:实际存的多半是 Windows-1252,两者只差控制字符
        22 => 28592,
        23 => 28593,
        34..=39 => 28594 + (charset - 34) as u32, // ISO8859_4 到 ISO8859_9
        40 => 28603,                             // ISO8859_13
        44 => 949,                               // KSC_5601
        45 => 852,
        46 => 857,
        47 => 861,
        48 => 866,
        49 => 869,
        51..=55 => 1250 + (charset - 51) as u32, // WIN1250 到 WIN1254
        56 => 950,                               // BIG_5
        57 | 67 => 936,                          // GB_2312、GBK
        58..=60 => 1255 + (charset - 58) as u32, // WIN1255 到 WIN1257
        63 => 20866,                             // KOI8R
        64 => 21866,                             // KOI8U
        65 => 1258,
        66 => 874,   // TIS620
        69 => 54936, // GB18030
        _ => CP_ACP,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold("0x".to_owned(), |s, b| s + &format!("{b:02x}"))
}

/// 一个值写成便于阅读的文本。
fn cell(value: &Value, column: &Column) -> String {
    /// 字符集 OCTETS:不是文本。
    const OCTETS: i16 = 1;
    match value {
        Value::Null => "NULL".into(),
        Value::Double(f) => f.to_string(),
        Value::Bytes(b) if column.subtype & 0xff == OCTETS => hex(b),
        Value::Bytes(b) if column.sqltype == SQL_TEXT => decode(b, column.subtype).trim_end_matches(' ').to_owned(),
        Value::Bytes(b) => decode(b, column.subtype),
        Value::Int(n) => match column.sqltype {
            SQL_TYPE_DATE => date(*n),
            SQL_TYPE_TIME => time(*n),
            SQL_TIMESTAMP => format!("{} {}", date(n >> 32), time(n & 0xffff_ffff)),
            _ => decimal(*n, column.scale),
        },
    }
}

fn decimal(n: i64, scale: i16) -> String {
    let places = usize::from(scale.min(0).unsigned_abs());
    if places == 0 {
        return n.to_string();
    }
    let digits = format!("{:0width$}", n.unsigned_abs(), width = places + 1);
    let (whole, part) = digits.split_at(digits.len() - places);
    format!("{}{whole}.{part}", if n < 0 { "-" } else { "" })
}

/// `n` 是距 1858-11-17 的天数。
fn date(n: i64) -> String {
    // 从 0000-03-01 起按 400 年一个周期计算,二月放在一年的最后。
    let z = n + 678_881;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let m = (5 * day_of_year + 2) / 153;
    let (day, month) = (day_of_year - (153 * m + 2) / 5 + 1, if m < 10 { m + 3 } else { m - 9 });
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `n` 是万分之一秒数。
fn time(n: i64) -> String {
    let (s, part) = (n / 10_000, n % 10_000);
    let part = if part == 0 { String::new() } else { format!(".{part:04}") };
    format!("{:02}:{:02}:{:02}{part}", s / 3600, s / 60 % 60, s % 60)
}

/// 每个数据页在 level3.idx 中占 11 字节:表号、序号、页号、[`Page`]。
const ENTRY: usize = 11;

/// 一个数据页的情况。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    /// 没有登记在表的目录中,引擎找不到。
    Loose,
    /// 已经释放。
    Released,
    /// 正确登记了。
    Listed,
}

/// 从文件中看,一条记录怎么样。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kept {
    /// 已经删除,或者没有提交。
    Gone,
    /// 不知道有没有提交。
    Unknown,
    /// 有效。
    Live,
}

impl From<Fate> for Kept {
    fn from(fate: Fate) -> Kept {
        match fate {
            _ if fate.is_live() => Kept::Live,
            Fate::Unknown => Kept::Unknown,
            _ => Kept::Gone,
        }
    }
}

/// 扫描一次文件,把数据页的清单和各事务的状态存下来。之后每次续跑都读它,不再扫描。
/// 必须在引擎第一次打开 `work` 之前、改正指针页之后进行。
///
/// 返回 false 表示内存不足,没有存各事务的状态:引擎找不到的记录都无法判断有没有提交过。
pub(crate) fn write_index(work: &mut (impl Read + Seek), page_size: u16, index: &Path) -> io::Result<bool> {
    let view = match View::read(work, page_size) {
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => None,
        view => Some(view?),
    };
    let known = view.is_some();
    let view = view.unwrap_or_else(|| View::blind(page_size));
    let names = Directory::read(work, page_size, &view)?.1;
    let pages = data_pages(work, page_size, |_| Ok(()))?;
    let mut out = BufWriter::new(File::create(index)?);
    view.write_to(&mut out)?;
    for p in pages {
        out.write_all(&p.relation.to_le_bytes())?;
        out.write_all(&p.sequence.to_le_bytes())?;
        out.write_all(&p.page.to_le_bytes())?;
        let page = match () {
            _ if names.of(p.page).any(|s| s == p.into()) => Page::Listed,
            _ if names.released(p.relation, p.page) => Page::Released,
            _ => Page::Loose,
        };
        out.write_all(&[page as u8])?;
    }
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(known)
}

fn page_size(file: &mut File) -> io::Result<u16> {
    let mut head = Vec::new();
    file.take(1024).read_to_end(&mut head)?;
    file.rewind()?;
    let header = Header::parse(&head).map_err(|e| io::Error::other(format!("文件头不正确: {e:?}")))?;
    Ok(header.page_size)
}

struct Index {
    list: BufReader<File>,
    /// 清单从这里开始,之前是 `view`。
    start: u64,
    view: View,
    /// 表号 → 第一项的位置和项数。
    ranges: BTreeMap<u16, (u64, u64)>,
    work: File,
    page_size: u16,
}

impl Index {
    fn open(index: &str, work: &str) -> io::Result<Index> {
        let mut work = File::open(work)?;
        let page_size = page_size(&mut work)?;
        let mut list = BufReader::with_capacity(1 << 16, File::open(index)?);
        let view = View::read_from(&mut list)?;
        let start = list.stream_position()?;
        let mut index = Index { list, start, view, ranges: BTreeMap::new(), work, page_size };
        for i in 0..(index.list.get_ref().metadata()?.len() - start) / ENTRY as u64 {
            let relation = index.read()?.0.relation;
            index.ranges.entry(relation).or_insert((i, 0)).1 += 1;
        }
        Ok(index)
    }

    fn read(&mut self) -> io::Result<(PageRef, Page)> {
        let mut b = [0; ENTRY];
        self.list.read_exact(&mut b)?;
        let page = PageRef {
            relation: u16::from_le_bytes([b[0], b[1]]),
            sequence: u32::from_le_bytes([b[2], b[3], b[4], b[5]]),
            page: u32::from_le_bytes([b[6], b[7], b[8], b[9]]),
        };
        let kind = [Page::Loose, Page::Released, Page::Listed].into_iter().find(|&p| p as u8 == b[10]);
        Ok((page, kind.unwrap_or(Page::Loose)))
    }

    /// 各表的数据页数,以及其中已经释放的。
    fn summary(&mut self) -> io::Result<BTreeMap<u16, (u64, u64)>> {
        self.list.seek(SeekFrom::Start(self.start))?;
        let mut found = BTreeMap::new();
        for _ in 0..self.ranges.values().map(|r| r.1).sum() {
            let (page, kind) = self.read()?;
            let counts: &mut (u64, u64) = found.entry(page.relation).or_default();
            counts.0 += 1;
            counts.1 += u64::from(kind == Page::Released);
        }
        Ok(found)
    }

    /// 一张表在 `after` 之后的候选记录号,逐页给出。
    fn records(&mut self, relation: u16, after: Option<u64>) -> io::Result<Records<'_>> {
        let (first, left) = self.ranges.get(&relation).copied().unwrap_or((0, 0));
        self.list.seek(SeekFrom::Start(self.start + first * ENTRY as u64))?;
        Ok(Records { index: self, left, ahead: None, after })
    }
}

struct Records<'a> {
    index: &'a mut Index,
    /// 还没有读的项数。
    left: u64,
    /// 已经读出、属于下一个序号的一项。
    ahead: Option<(PageRef, Page)>,
    after: Option<u64>,
}

impl Records<'_> {
    /// 下一个有候选记录的页,记录号升序,并说明按文件中的内容怎么样。
    /// 序号相同的页(其中有废弃的旧页)合在一起,同一条记录只处理一次。
    fn next(&mut self) -> io::Result<Option<Vec<(u64, Kept)>>> {
        let page_size = self.index.page_size;
        let mut found: Vec<(u64, Kept)> = Vec::new();
        let mut olds = Vec::new();
        let mut sequence = None;
        loop {
            let entry = match self.ahead.take() {
                Some(entry) => entry,
                None if self.left > 0 => {
                    self.left -= 1;
                    self.index.read()?
                }
                None => break,
            };
            let (at, kind) = entry;
            if sequence != Some(at.sequence) && !found.is_empty() {
                self.ahead = Some(entry);
                break;
            }
            sequence = Some(at.sequence);
            let end = (u64::from(at.sequence) + 1) * max_records_per_page(page_size);
            if self.after.is_some_and(|after| after + 1 >= end) {
                continue;
            }
            let mut page = vec![0; page_size.into()];
            self.index.work.seek(SeekFrom::Start(u64::from(at.page) * u64::from(page_size)))?;
            self.index.work.read_exact(&mut page)?;
            let (after, listed) = (self.after, kind == Page::Listed);
            self.index.view.records_on(&page, at.relation, kind == Page::Released, listed, |record, fate| {
                if after.map_or(true, |a| record > a) {
                    if let Fate::Older(page, line) = fate {
                        olds.push(Older { page, line, relation: at.relation, listed, from: found.len() as u32 });
                    }
                    found.push((record, fate.into()));
                }
            });
        }
        let Index { view, work, .. } = &mut *self.index;
        view.resolve(work, &mut olds, |old, fate, _| found[old.from as usize].1 = fate.into())?;
        // 同一条记录在几页上都有时,有一处有效就算有效。
        found.sort_unstable_by_key(|&(record, kept)| (record, Reverse(kept)));
        found.dedup_by_key(|r| r.0);
        Ok((!found.is_empty()).then_some(found))
    }
}

/// 读出各生成器的当前值,记在新库中。
fn generators(fb: &Fb, work: &str, new: &str, skip: usize) -> Result<Json, FbError> {
    let source = attach(fb, work, &READ)?.use_dialect_3();
    let target = attach(fb, new, &WRITE)?.use_dialect_3();
    for (i, name) in generator_names(&source)?.iter().enumerate().skip(skip) {
        let value = source.query(&format!("SELECT GEN_ID({}, 0) FROM RDB$DATABASE", quoted(name)), &[]);
        let value = value.map(|rows| rows.first().and_then(|r| integer(r.first())));
        if let Ok(Some(value)) = value {
            let sql = format!("UPDATE FBREPAIR$STATE SET STATE = ? WHERE KIND = {GENERATOR} AND NUM = ?");
            target.query(&sql, &[Value::Bytes(value.to_string().into()), Value::Int(i as i64)])?;
        }
        say_item(i, value.map(|v| json!(v)));
    }
    Ok(Json::Null)
}

/// 设置生成器,恢复触发器的状态,删除进度表。返回 [`Salvage`]。
fn finish(fb: &Fb, new: &str) -> Result<Json, FbError> {
    let db = attach(fb, new, &WRITE)?.use_dialect_3();
    let mut result = Salvage { tables: load(&db)?.into_iter().map(|p| p.counts).collect(), ..Default::default() };

    let list = format!("SELECT NAME, STATE FROM FBREPAIR$STATE WHERE KIND = {GENERATOR} ORDER BY NUM");
    for row in db.query(&list, &[])? {
        let name = text(row.first());
        let known: Option<i64> = text(row.get(1)).parse().ok();
        let guessed = if known.is_none() { guess(&db, &name)? } else { None };
        let set = known.or(guessed).is_some_and(|value| {
            let ident = quoted(&name);
            let read = || db.query(&format!("SELECT GEN_ID({ident}, 0) FROM RDB$DATABASE"), &[]);
            let done = db.exec(&format!("SET GENERATOR {ident} TO {value}")).and_then(|()| read());
            done.is_ok_and(|rows| rows.first().and_then(|r| integer(r.first())) == Some(value))
        });
        if !set {
            result.generators_unknown.push(name);
        } else if guessed.is_some() {
            result.generators_guessed.push(name);
        }
    }

    let names = format!("SELECT NAME FROM FBREPAIR$STATE WHERE KIND = {TRIGGER}");
    let on = |filter: &str| {
        db.exec(&format!("UPDATE RDB$TRIGGERS SET RDB$TRIGGER_INACTIVE = 0 WHERE RDB$TRIGGER_NAME IN ({names}){filter}"))
    };
    if let Err(e) = on("") {
        say(json!({ "log": format!("恢复触发器: {e}") }));
        // 其中有一个不行,就逐个启用。
        for row in db.query(&names, &[])? {
            let name = text(row.first()).replace('\'', "''");
            if let Err(e) = on(&format!(" AND RDB$TRIGGER_NAME = '{name}'")) {
                say(json!({ "log": format!("触发器 {name}: {e}") }));
            }
        }
    }
    let off = format!(
        "{names} AND NOT EXISTS (SELECT 1 FROM RDB$TRIGGERS T WHERE T.RDB$TRIGGER_NAME = NAME \
         AND COALESCE(T.RDB$TRIGGER_INACTIVE, 0) = 0)"
    );
    result.triggers_off = db.query(&off, &[])?.iter().map(|r| text(r.first())).collect();

    db.exec("DROP TABLE FBREPAIR$STATE")?;
    db.close()?;
    Ok(serde_json::to_value(result).expect("结果可以序列化"))
}

/// 推算生成器的当前值:找到使用它的触发器所在的表,取整数主键的最大值。
fn guess(db: &Db, generator: &str) -> Result<Option<i64>, FbError> {
    // 依赖关系中,2 是触发器,14 是生成器。
    let tables = "SELECT DISTINCT T.RDB$RELATION_NAME FROM RDB$DEPENDENCIES D \
                  JOIN RDB$TRIGGERS T ON T.RDB$TRIGGER_NAME = D.RDB$DEPENDENT_NAME \
                  WHERE D.RDB$DEPENDENT_TYPE = 2 AND D.RDB$DEPENDED_ON_TYPE = 14 AND D.RDB$DEPENDED_ON_NAME = ? \
                  AND T.RDB$RELATION_NAME IS NOT NULL";
    let key = "SELECT S.RDB$FIELD_NAME, F.RDB$FIELD_TYPE, COALESCE(F.RDB$FIELD_SCALE, 0) \
               FROM RDB$RELATION_CONSTRAINTS C \
               JOIN RDB$INDEX_SEGMENTS S ON S.RDB$INDEX_NAME = C.RDB$INDEX_NAME \
               JOIN RDB$RELATION_FIELDS R ON R.RDB$RELATION_NAME = C.RDB$RELATION_NAME AND R.RDB$FIELD_NAME = S.RDB$FIELD_NAME \
               JOIN RDB$FIELDS F ON F.RDB$FIELD_NAME = R.RDB$FIELD_SOURCE \
               WHERE C.RDB$RELATION_NAME = ? AND C.RDB$CONSTRAINT_TYPE = 'PRIMARY KEY'";
    let mut best = None;
    for row in db.query(tables, &[Value::Bytes(generator.into())])? {
        let table = text(row.first());
        let columns = db.query(key, &[Value::Bytes(table.clone().into())])?;
        // SMALLINT、INTEGER、BIGINT。
        let [column] = &columns[..] else { continue };
        if !matches!(column[1..], [Value::Int(7 | 8 | 16), Value::Int(0)]) {
            continue;
        }
        let (column, table) = (quoted(&text(column.first())), quoted(&table));
        let max = db.query(&format!("SELECT MAX({column}) FROM {table}"), &[])?;
        // 表是空的时不推算:很可能是整张表都丢了。
        best = best.max(max.first().and_then(|r| integer(r.first())));
    }
    Ok(best)
}

// ---- 主程序一侧 ----

/// 一次复制中得到的消息。
#[derive(Default)]
struct Seen {
    /// 正在复制第几张表。
    table: Option<usize>,
    /// 逐条提交时:正在读哪张表的哪条记录,以及是否已经读到它的 BLOB。
    trying: Option<(usize, Option<u64>, bool)>,
    /// 逐条提交了多少条,包括正在读的。
    tried: u32,
    /// 子进程说明了原因:不是崩溃,再试也没有用。
    refused: bool,
}

impl Seen {
    fn hear(&mut self, v: &Json) {
        if let Some(at) = v["salvage"]["at"].as_u64() {
            self.table = Some(at as usize);
        }
        match v.get("trying") {
            Some(Json::Array(t)) => {
                let at = t.first().and_then(Json::as_u64).unwrap_or(0) as usize;
                let record = t.get(1).and_then(Json::as_u64);
                let blob = t.len() > 2;
                self.tried += u32::from(record.is_some() && !blob);
                self.trying = Some((at, record, blob));
            }
            Some(_) => self.trying = None,
            None => {}
        }
        self.refused |= v["error"].is_string();
    }
}

/// 放弃一张表之后,仍然在它那里崩溃时,最多再试这么多次。
const TRIES_AFTER_ABANDON: u32 = 2;

/// 根据崩溃的位置决定下一次怎么做。
#[derive(Default)]
struct Retry {
    plan: Plan,
    /// 最近一次崩溃时在复制哪张表,以及这张表崩溃、停住的次数。
    table: Option<usize>,
    crashes: u32,
    stalls: u32,
    idle: u32,
    /// 放弃这张表之后又崩溃的次数。
    abandoned: u32,
}

impl Retry {
    /// 返回 false 表示不必再试。
    fn failed(&mut self, stalled: bool, seen: &Seen) -> bool {
        let Some(table) = seen.trying.map(|t| t.0).or(seen.table) else {
            self.idle += 1;
            return self.idle < MAX_IDLE_CRASHES;
        };
        if self.table != Some(table) {
            *self = Retry { plan: std::mem::take(&mut self.plan), table: Some(table), ..Default::default() };
        }
        // 放弃这张表时不再读它,仍然崩溃多半与它无关:再试几次,不要因此丢掉其他表。
        if self.plan.bad.as_ref().is_some_and(|b| b.table == table && b.how == How::Abandon) {
            self.abandoned += 1;
            return self.abandoned <= TRIES_AFTER_ABANDON;
        }
        self.idle = 0;
        self.crashes += 1;
        let Some((_, record, in_blob)) = seen.trying else {
            // 不知道是哪一条:从上次提交的地方起,逐条再来一遍。
            self.plan.careful = BATCH;
            if self.crashes >= MAX_CRASHES {
                self.plan.bad = Some(Bad { table, record: None, how: How::Abandon });
            }
            return true;
        };
        // 正在读的这一条还要再处理一次。
        self.plan.careful = self.plan.careful.saturating_sub(seen.tried) + 1;
        // 上次也在这一条上崩溃时,那次是怎么做的。
        let last = self.plan.bad.as_ref().filter(|b| (b.table, b.record) == (table, record)).map(|b| b.how);
        self.stalls += u32::from(stalled);
        let how = if self.stalls >= MAX_STALLS || self.crashes >= MAX_CRASHES {
            How::Abandon
        } else if record.is_none() {
            if stalled || last.is_some() { How::Abandon } else { How::Again }
        } else if self.crashes > crashes_before_pages() {
            How::SkipPage
        } else if last == Some(How::NoBlobs) || (stalled && !in_blob) {
            // 停住时还没有读到 BLOB,不读 BLOB 再试也一样,而每次都要等很久。
            How::Skip
        } else if last == Some(How::Again) || stalled {
            How::NoBlobs
        } else {
            How::Again
        };
        self.plan.bad = Some(Bad { table, record, how });
        true
    }
}

/// 从没有修补过的副本 `work` 抢救出 `new`,`owner` 成为所有者。内层的 None 表示做不到。
///
/// 索引还没有建,由调用者接着做。`dir` 是工作目录。
pub(crate) fn salvage(ctx: &mut Ctx, dir: &Path, work: &str, new: &str, owner: &str) -> Result<Option<Salvage>, String> {
    let file = |name: &str| dir.join(name).to_str().map(str::to_owned).ok_or("路径中有无法识别的字符".to_owned());
    let (fbk, index, csv) = (file("level3.fbk")?, file("level3.idx")?, file(REJECTED)?);
    ctx.step("前面的方法没有救全,正在取出表的结构,准备逐表抢救…");
    let structure = ctx.call(&["backup", work, &fbk, "metadata"])?.is_ok()
        && ctx.call(&["restore-metadata", &fbk, new, owner])?.is_ok();
    let _ = fs::remove_file(&fbk);
    let prepared = if structure { ctx.call(&["salvage-prepare", work, new, &index])?.ok() } else { None };
    let Some(prepared) = prepared else {
        ctx.disk_full(new)?;
        return Ok(None);
    };

    let (mut retry, mut crashed) = (Retry::default(), false);
    loop {
        let plan = serde_json::to_string(&retry.plan).expect("计划可以序列化");
        let (mut seen, progress) = (Seen::default(), ctx.progress);
        let result = ctx.spawn(&["salvage-copy", work, new, &index, &csv, &plan], IDLE_LIMIT, &mut |v| {
            seen.hear(v);
            let s = &v["salvage"];
            if let (Some(at), Some(table)) = (s["at"].as_u64(), s["table"].as_str()) {
                progress(&format!("{SALVAGING}{table}(第 {} 张,共 {} 张):已复制 {} 条", at + 1, s["count"], s["copied"]));
            }
        })?;
        let Err(e) = result else { break };
        crashed = true;
        if seen.refused || !retry.failed(e == STALLED, &seen) {
            // 也许已经全部复制完,只是没有来得及说。
            if ctx.call(&["salvage-done", new])?.is_ok_and(|done| done == true) {
                break;
            }
            ctx.disk_full(new)?;
            return Ok(None);
        }
    }

    ctx.step("正在恢复自动编号和触发器…");
    let count = prepared["generators"].as_u64().unwrap_or(0) as usize;
    ctx.items(&["salvage-generators", work, new], count)?;
    let Ok(done) = ctx.call(&["salvage-finish", new])? else {
        ctx.disk_full(new)?;
        return Ok(None);
    };
    if crashed {
        ctx.call(&["reclaim", new])?.ok();
    }
    let result: Option<Salvage> = serde_json::from_value(done).ok();
    if let Some(result) = &result {
        result.tables.iter().for_each(|t| ctx.note(&format!("{t:?}")));
    }
    // 每张表都应该有结果,少了就不能采用。
    Ok(result.filter(|r| Some(r.tables.len() as u64) == prepared["tables"].as_u64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_readable() {
        let show = |n: i64, sqltype, scale| cell(&Value::Int(n), &Column { sqltype, scale, subtype: 0 });
        assert_eq!(show(-1205, SQL_LONG, -2), "-12.05");
        assert_eq!(show(5, SQL_SHORT, -2), "0.05");
        assert_eq!(show(i64::MIN, SQL_INT64, -4), "-922337203685477.5808");
        assert_eq!(show(7, SQL_LONG, 0), "7");
        for (n, text) in [(0, "1858-11-17"), (-1, "1858-11-16"), (40587, "1970-01-01"), (51603, "2000-02-29"),
            (51604, "2000-03-01"), (58849, "2020-01-01"), (-678575, "0001-01-01"), (2973483, "9999-12-31")]
        {
            assert_eq!(show(n, SQL_TYPE_DATE, 0), text);
        }
        assert_eq!(show(863_999_999, SQL_TYPE_TIME, 0), "23:59:59.9999");
        assert_eq!(show(-1 << 32 | 432_000_000, SQL_TIMESTAMP, 0), "1858-11-16 12:00:00");
        let bytes = |b: &[u8], sqltype, subtype| cell(&Value::Bytes(b.to_vec()), &Column { sqltype, scale: 0, subtype });
        assert_eq!(bytes(b"Ren\xe9  ", SQL_TEXT, 53), "Ren\u{e9}");
        assert_eq!(bytes("\u{6536} ".as_bytes(), SQL_VARYING, 4), "\u{6536} ");
        assert_eq!(bytes(b"\0\xff", SQL_TEXT, 1), "0x00ff");
    }

    /// GB18030 没有包括在内:Wine 没有这个代码页。
    #[test]
    fn text_is_decoded_by_its_character_set() {
        const COLLATION: i16 = 3 << 8;
        for (bytes, charset, text) in [
            (&b"Ren\xe9 \x80"[..], 53, "Ren\u{e9} \u{20ac}"),
            (b"Ren\xe9 \x80", 21 | COLLATION, "Ren\u{e9} \u{20ac}"),
            (b"\xd7\xe5\xea", 52, "\u{427}\u{435}\u{43a}"),
            (b"\xca\xd5\xd2\xf8", 57, "\u{6536}\u{94f6}"),
            (b"\xca\xd5\xd2\xf8", 67, "\u{6536}\u{94f6}"),
            // 看起来像 UTF-8 也按声明的字符集。
            (b"\xc3\xa9", 53, "\u{c3}\u{a9}"),
        ] {
            assert_eq!(decode(bytes, charset), text, "{charset}");
        }
        // 没有声明,或者声明为 UTF-8。
        for charset in [0, 2, 3, 4, 4 | COLLATION] {
            assert_eq!(decode("\u{6536}\u{e9}".as_bytes(), charset), "\u{6536}\u{e9}", "{charset}");
            assert_eq!(decode(b"\xe6\x94\xb6\xe6\x94", charset), "\u{6536}\u{fffd}", "{charset}");
            assert_eq!(decode(b"\xca\xd5\xd2\xf8", charset), from_code_page(b"\xca\xd5\xd2\xf8", CP_ACP), "{charset}");
        }
    }

    fn seen(messages: &[Json]) -> Seen {
        let mut seen = Seen::default();
        messages.iter().for_each(|v| seen.hear(v));
        seen
    }

    fn table(at: u64) -> Json {
        json!({ "salvage": { "at": at, "count": 9, "table": "T", "copied": 0 } })
    }

    #[test]
    fn one_bad_record_is_tried_four_times() {
        let mut r = Retry::default();
        // 批量时崩溃:只知道是哪张表。
        assert!(r.failed(false, &seen(&[table(1)])));
        assert_eq!(r.plan, Plan { careful: BATCH, bad: None });
        // 逐条来到第三条时崩溃。
        let tries = [table(1), json!({ "trying": [1, null] }), json!({ "trying": [1, 7] }), json!({ "trying": [1, 8] }),
            json!({ "trying": [1, 9] }), json!({ "trying": [1, 9, "blob"] })];
        let bad = |how| Some(Bad { table: 1, record: Some(9), how });
        r.failed(false, &seen(&tries));
        assert_eq!(r.plan, Plan { careful: BATCH - 2, bad: bad(How::Again) });
        r.failed(false, &seen(&[table(1), json!({ "trying": [1, null] }), json!({ "trying": [1, 9] })]));
        assert_eq!(r.plan, Plan { careful: BATCH - 2, bad: bad(How::NoBlobs) });
        r.failed(false, &seen(&[table(1), json!({ "trying": [1, null] }), json!({ "trying": [1, 9] })]));
        assert_eq!(r.plan, Plan { careful: BATCH - 2, bad: bad(How::Skip) });
    }

    #[test]
    fn stalls_are_not_repeated_in_vain() {
        let mut r = Retry::default();
        r.failed(true, &seen(&[table(0)]));
        let how = |r: &Retry| r.plan.bad.as_ref().unwrap().how;
        r.failed(true, &seen(&[table(0), json!({ "trying": [0, 5] })]));
        assert_eq!(how(&r), How::Skip);
        r.failed(true, &seen(&[table(0), json!({ "trying": [0, 6] }), json!({ "trying": [0, 6, "blob"] })]));
        assert_eq!(how(&r), How::NoBlobs);
        r.failed(true, &seen(&[table(0), json!({ "trying": [0, 7] })]));
        assert_eq!(how(&r), How::Abandon);
        // 下一张表重新计数。
        r.failed(true, &seen(&[table(1), json!({ "trying": [1, 7] })]));
        assert_eq!(how(&r), How::Skip);
    }

    #[test]
    fn many_crashes_skip_pages_and_end() {
        let mut r = Retry::default();
        let how = |r: &Retry| r.plan.bad.as_ref().unwrap().how;
        for n in 1..MAX_CRASHES as u64 {
            assert!(r.failed(false, &seen(&[table(0), json!({ "trying": [0, n] })])));
            let expected = if n > u64::from(CRASHES_BEFORE_PAGES) { How::SkipPage } else { How::Again };
            assert_eq!(how(&r), expected, "{n}");
        }
        r.failed(false, &seen(&[table(0), json!({ "trying": [0, 5000] })]));
        assert_eq!(how(&r), How::Abandon);
        // 放弃之后仍然崩溃,可能与这张表无关:再试两次。换了一张表则重新开始。
        for crash in [vec![table(0)], vec![table(0), json!({ "trying": [0, null] })]] {
            assert!(r.failed(false, &seen(&crash)));
            assert_eq!(how(&r), How::Abandon);
        }
        assert!(!r.failed(false, &seen(&[table(0)])));
        assert!(r.failed(false, &seen(&[table(1)])));
        // 批量时也有上限。
        let mut r = Retry::default();
        (0..MAX_CRASHES).for_each(|_| assert!(r.failed(false, &seen(&[table(0)]))));
        assert_eq!(how(&r), How::Abandon);
    }

    #[test]
    fn crashes_before_any_work_end_soon() {
        let mut r = Retry::default();
        assert!(r.failed(false, &seen(&[])) && r.failed(false, &seen(&[])) && !r.failed(false, &seen(&[])));
        // 打不开的表放弃,不影响其他表。
        let mut r = Retry::default();
        let opening = [table(2), json!({ "trying": [2, null] })];
        r.failed(false, &seen(&opening));
        r.failed(false, &seen(&opening));
        assert_eq!(r.plan.bad, Some(Bad { table: 2, record: None, how: How::Abandon }));
        // 离开逐条提交之后崩溃,位置未知。
        let mut r = Retry::default();
        r.failed(false, &seen(&[table(0), json!({ "trying": [0, 5] }), json!({ "trying": null })]));
        assert_eq!(r.plan, Plan { careful: BATCH, bad: None });
    }
}
