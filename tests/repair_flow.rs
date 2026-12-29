//! 完整的修复流程:损坏样本 → 命令行程序修复并替换 → 与损坏前的数据比较。
//!
//! 本进程不加载引擎:造样本、比较、占用引擎都在子进程中进行。
#![cfg(windows)]

mod common;

use std::{
    collections::BTreeMap,
    env, fs,
    io::Cursor,
    path::Path,
    os::windows::fs::OpenOptionsExt,
    panic::{catch_unwind, AssertUnwindSafe},
    process::{Child, Command, Stdio},
    sync::{Mutex, PoisonError},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{
    corrupt::{damage_directory, endless_loop, hide_data_page, inflict, Damage, Raw},
    fixture::{self, build, directories, tables, FixtureOpts},
    engine, open,
    states::{edge, small_cache, states, FILL},
    Dir,
};
use fbrepair::{
    census::census,
    fb::db::{create, sweep, Db, Value},
    pointer::rebuild,
    rawpage::db_key,
};

// ---- 子进程 ----

/// 不是测试:由 `child` 启动。
#[test]
#[ignore]
fn child_process() {
    let Ok(job) = env::var("FBREPAIR_CHILD") else { return };
    let (kind, dir) = job.split_once('|').unwrap();
    let dir = Path::new(dir);
    match kind {
        "compare" => compare(dir),
        "hold" | "hold_session" => {
            if kind == "hold_session" {
                fbrepair::repair::choose_namespace().unwrap();
            }
            let f = build(dir, FixtureOpts { rows: 100, ..Default::default() });
            let _db = open(f.path.to_str().unwrap());
            fs::write(dir.join("ready"), "").unwrap();
            sleep(Duration::from_secs(300));
        }
        _ => make(kind, dir),
    }
}

fn compare(dir: &Path) {
    let rows = |name: &str| {
        let db = open(dir.join(name).to_str().unwrap());
        tables(&db).iter().map(|t| (t.name.clone(), t.read(&db).unwrap())).collect::<BTreeMap<_, _>>()
    };
    let (good, new) = (rows("good.fdb"), rows("DATA.FDB"));
    for (table, rows) in &good {
        let mut rest = BTreeMap::new();
        new.get(table).into_iter().flatten().for_each(|r| *rest.entry(r.1).or_insert(0) += 1);
        let mut take = |hash| rest.get_mut(hash).filter(|n| **n > 0).map(|n| *n -= 1).is_none();
        println!("ROWS {table} {}", rows.iter().filter(|r| take(&r.1)).count());
        // 内容变了的,或者同一条出现了几次。
        println!("EXTRA {table} {}", rest.values().sum::<usize>());
    }
}

fn put(path: &Path, raw: &Raw, page: u32, content: &[u8]) {
    let mut bytes = fs::read(path).unwrap();
    let at = page as usize * raw.page_size;
    bytes[at..at + raw.page_size].copy_from_slice(content);
    fs::write(path, bytes).unwrap();
}

/// 引擎找不到一页已提交的记录,同时另一个程序修改或删除这张表,还没有提交就中断。
fn masked(kind: &str, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let text = path.to_str().unwrap();
    let rows = if kind == "masked_part" { "20000" } else { "5000" };
    let db = create(&engine().1, text, "SYSDBA", 4096, 3).unwrap();
    for sql in ["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)", &FILL.replace("20000", rows)] {
        db.exec(sql).unwrap();
    }
    db.close().unwrap();
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    let later = kind == "masked_later";
    if !later {
        println!("HIDDEN {}", hide_data_page(&path, "T"));
    }
    let db = open(text);
    let tx = db.begin().unwrap();
    let change = match kind {
        "masked_part" => "UPDATE T SET S = 'changed' WHERE ID < 5000",
        "masked_all" | "masked_later" => "UPDATE T SET S = 'changed'",
        _ => "DELETE FROM T",
    };
    tx.query(change, &[]).unwrap();
    // 另一个事务提交时,前面的修改也写进文件。
    let commit = "INSERT INTO K VALUES (1)";
    db.exec(commit).unwrap();
    open(dir.join("good.fdb").to_str().unwrap()).exec(commit).unwrap();
    let cut = dir.join("CUT.FDB");
    fs::copy(&path, &cut).unwrap();
    std::mem::forget(tx);
    std::mem::forget(db);
    if later {
        println!("HIDDEN {}", hide_data_page(&cut, "T"));
    }
}

/// `dir_损坏_页大小_改动`:表 P(或 B)的指针页损坏,同时可以有没有提交的修改或删除。
fn directory(kind: &str, dir: &Path) {
    let parts: Vec<&str> = kind.split('_').collect();
    let path = dir.join("DATA.FDB");
    directories(&path, parts[2].parse().unwrap());
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    let (cut, change) = (dir.join("CUT.FDB"), parts.get(3).copied().unwrap_or_default());
    if !change.is_empty() {
        let db = open(path.to_str().unwrap());
        let tx = db.begin().unwrap();
        let sql = if change == "update" { "UPDATE P SET S = 'changed ' || ID" } else { "DELETE FROM P" };
        tx.query(sql, &[]).unwrap();
        tx.query(&sql.replace(" P", " B"), &[]).unwrap();
        db.exec("INSERT INTO K VALUES (1)").unwrap();
        fs::copy(&path, &cut).unwrap();
        // 没有提交的改动由引擎自己取消,得到应有的内容。
        fs::copy(&cut, dir.join("good.fdb")).unwrap();
        std::mem::forget(tx);
        std::mem::forget(db);
    }
    let damaged = if change.is_empty() { &path } else { &cut };
    let (hidden, repeated) = damage_directory(damaged, if parts[1] == "blob" { 130 } else { 128 }, 129, parts[1]);
    println!("HIDDEN {hidden}");
    println!("REPEATED {repeated}");
}

/// `data_and_损坏`:表 T 的指针页中登记项损坏,同一张表又有一个数据页清零。
fn entries_and_data(how: &str, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", 4096, 3).unwrap();
    for sql in ["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)", &FILL.replace("20000", "900")] {
        db.exec(sql).unwrap();
    }
    db.close().unwrap();
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    let raw = Raw::read(&path);
    damage_directory(&path, 128, 128, how);
    // 项数少了的时候,清零的一页就在少了的几项中,不是最后一项。
    let count = raw.word(raw.pointer_pages(128)[0], 24);
    let sequence = if how == "count" { u64::from(count) - 3 } else { 3 };
    let page = raw.data_pages(128).into_iter().find(|&p| raw.sequence(p) == sequence).unwrap();
    println!("HIDDEN {}", raw.records_on(page, 128).len());
    put(&path, &raw, page, &vec![0; raw.page_size]);
}

/// 表 T 的指针页中有许多项变成了空的。
fn empty_entries(data: bool, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", 4096, 3).unwrap();
    for sql in ["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)", &FILL.replace("20000", "9000")] {
        db.exec(sql).unwrap();
    }
    db.close().unwrap();
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    let raw = Raw::read(&path);
    let pointer = raw.pointer_pages(128)[0];
    let mut content = raw.page(pointer).to_vec();
    content[512..1024].fill(0);
    put(&path, &raw, pointer, &content);
    if data {
        // 第 512 字节是第 120 项。
        let page = raw.data_pages(128).into_iter().find(|&p| raw.sequence(p) == 150).unwrap();
        put(&path, &raw, page, &vec![0; raw.page_size]);
    }
}

/// 大量写入时中断,写了一半的页留在文件中,没有指针页指向它们。之后继续使用,清理也去不掉。
///
/// `killed_pointer`:之后这张表的指针页又损坏了。那些页中还有 BLOB,清理之后引擎不再看它们的事务有没有提交。
fn killed_insert(kind: &str, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", 4096, 3).unwrap();
    let damaged = kind == "killed_pointer";
    let blobs = FILL.replace("'abcdefg')", "'abcdefg'), CASE WHEN MOD(:I, 9) = 0 THEN 'note ' || :I END");
    db.exec(if damaged { "CREATE TABLE T (ID INTEGER, S VARCHAR(80), N BLOB SUB_TYPE TEXT)" } else { "CREATE TABLE T (ID INTEGER, S VARCHAR(80))" }).unwrap();
    db.exec("CREATE TABLE K (ID INTEGER)").unwrap();
    if damaged {
        db.exec(&blobs.replace("20000", "900")).unwrap();
    }
    db.close().unwrap();
    small_cache(&path);
    let db = open(path.to_str().unwrap());
    let tx = db.begin().unwrap();
    tx.query(if damaged { &blobs } else { FILL }, &[]).unwrap();
    let cut = dir.join("CUT.FDB");
    fs::copy(&path, &cut).unwrap();
    std::mem::forget(tx);
    std::mem::forget(db);

    let text = cut.to_str().unwrap();
    for _ in 0..3 {
        let db = open(text);
        for i in 0..50 {
            db.exec(&format!("INSERT INTO K VALUES ({i})")).unwrap();
        }
        db.close().unwrap();
        sweep(&engine().1, text).unwrap();
    }
    fs::copy(&cut, dir.join("good.fdb")).unwrap();
    let raw = Raw::read(&cut);
    let linked: Vec<u32> = raw.pointer_pages(128).iter().flat_map(|&p| (0..usize::from(raw.word(p, 24))).map(move |i| (p, i)))
        .map(|(p, i)| u32::from_le_bytes(raw.page(p)[32 + 4 * i..][..4].try_into().unwrap())).collect();
    let left: usize = raw.data_pages(128).into_iter().filter(|p| !linked.contains(p)).map(|p| raw.records_on(p, 128).len()).sum();
    println!("没有指针页指向的记录: {left}");
    assert!(left > 0);
    if damaged {
        damage_directory(&cut, 128, 129, "zeroed0");
    }
}

/// 没有损坏、但经历过各种删改的数据库。文件中留有许多不再有效的内容,不能误报为丢失。
fn used(kind: &str, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let text = path.to_str().unwrap();
    let run = |db: &Db, list: &[&str]| list.iter().for_each(|s| db.exec(s).unwrap_or_else(|e| panic!("{s}: {e}")));
    let db = create(&engine().1, text, "SYSDBA", 4096, 3).unwrap();
    run(&db, &["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)", "INSERT INTO K VALUES (1)", FILL]);
    db.close().unwrap();
    // 每次重新连接之后才会清理。
    let session = |list: &[&str]| {
        let db = open(text);
        run(&db, list);
        db.close().unwrap();
    };
    // 事务没有提交时复制文件,与程序中途断电的结果相同。
    let cut = |work: &dyn Fn(&Db)| {
        let db = open(text);
        work(&db);
        fs::copy(&path, dir.join("CUT.FDB")).unwrap();
        // 不断开连接:那样会撤销没有提交的内容,并等待事务结束。这个进程随后就退出。
        std::mem::forget(db);
    };
    let count = "SELECT COUNT(*) FROM T";
    match kind {
        "used_deleted" => session(&["DELETE FROM T WHERE MOD(ID, 3) = 0"]),
        "used_updated" => session(&["UPDATE T SET S = LPAD('', 70, 'xy') WHERE MOD(ID, 2) = 0", "UPDATE T SET S = 'q' WHERE MOD(ID, 5) = 0"]),
        "used_emptied" => session(&["DELETE FROM T WHERE ID > 100"]),
        "used_collected" => {
            session(&["DELETE FROM T WHERE ID > 100"]);
            session(&[count]);
            session(&["DELETE FROM T"]);
            session(&[count]);
            session(&["INSERT INTO T VALUES (1, 'x')"]);
        }
        "used_swept" => {
            session(&["DELETE FROM T WHERE ID > 100"]);
            sweep(&engine().1, text).unwrap();
        }
        "used_recreated" => {
            session(&["DROP TABLE T"]);
            session(&["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "INSERT INTO T VALUES (1, 'x')"]);
        }
        // 没有提交的事务编号正好是文件头中最后的一个。
        "used_uncommitted" => cut(&|db| {
            let tx = db.begin().unwrap();
            tx.query(&FILL.replace("20000", "60000"), &[]).unwrap();
            std::mem::forget(tx);
        }),
        "used_unfinished" => cut(&|db| {
            let tx = db.begin().unwrap();
            tx.query("DELETE FROM T WHERE ID < 5000", &[]).unwrap();
            tx.query("UPDATE T SET S = LPAD('', 60, 'y') WHERE ID > 15000", &[]).unwrap();
            tx.query(FILL, &[]).unwrap();
            db.exec("INSERT INTO T VALUES (-2, 'committed')").unwrap();
            std::mem::forget(tx);
        }),
        // 一个很早的事务一直没有结束,之后的事务用了多个事务页。
        "used_long" => cut(&|db| {
            let tx = db.begin().unwrap();
            tx.query("INSERT INTO T VALUES (-1, 'never')", &[]).unwrap();
            for i in 0..33_000 {
                db.exec(&format!("INSERT INTO K VALUES ({i})")).unwrap();
            }
            std::mem::forget(tx);
        }),
        _ => panic!("未知的样本 {kind}"),
    }
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    // 事务没有结束的,由 `case` 换成这一份。
    let cut = dir.join("CUT.FDB");
    let raw = Raw::read(if cut.exists() { &cut } else { &path });
    println!("事务页 {} 个", raw.of_type(3).len());
    assert!(kind != "used_long" || raw.of_type(3).len() > 2);
}

fn make(kind: &str, dir: &Path) {
    if kind.starts_with("used_") && kind != "used_nbackup" {
        return used(kind, dir);
    }
    match kind {
        "masked_part" | "masked_all" | "masked_delete" | "masked_later" => return masked(kind, dir),
        "killed_insert" | "killed_pointer" => return killed_insert(kind, dir),
        _ if kind.starts_with("dir_") => return directory(kind, dir),
        _ if kind.starts_with("data_and_") => return entries_and_data(&kind[9..], dir),
        _ if kind.starts_with("state_") => return states(kind, dir),
        _ if kind.starts_with("edge_") => return edge(kind, dir),
        // 一个扇区清零:指针页中的许多项都空了。`sector_and_data`:原来登记在那里的一个数据页也清零。
        "sector" | "sector_and_data" => return empty_entries(kind == "sector_and_data", dir),
        "rich1" => return fixture::rich(1, dir),
        "rich3" => return fixture::rich(3, dir),
        _ => {}
    }
    let shadow = matches!(kind, "shadow_manual" | "shadow_moved");
    let path = build(dir, FixtureOpts { rows: 2000, owner: "APPUSER".into(), shadow, ..Default::default() }).path;
    fs::copy(&path, dir.join("good.fdb")).unwrap();
    let text = path.to_str().unwrap();
    // 让系统表中的一条记录无法解压。
    let bad_row = |relation: u16, sql: &str| {
        let raw = Raw::read(&path);
        let db = open(text);
        let Value::Bytes(key) = db.query(sql, &[]).unwrap().remove(0).remove(0) else { panic!() };
        db.close().unwrap();
        for page in raw.data_pages(relation) {
            for record in raw.records_on(page, relation) {
                if db_key(relation, record)[..] == key[..] {
                    let mut content = raw.page(page).to_vec();
                    content[raw.record_data(page, record)].fill(0x80);
                    return put(&path, &raw, page, &content);
                }
            }
        }
        panic!("没有找到记录");
    };
    // 系统索引的一个叶页少一项:换成执行 `sql` 之后的内容。
    let stale_index = |relations: &[u16], sql: &str, touch: &[&str]| {
        let copy = dir.join("T.FDB");
        fs::copy(&path, &copy).unwrap();
        let raw = Raw::read(&path);
        let db = open(copy.to_str().unwrap());
        db.exec(sql).unwrap();
        db.close().unwrap();
        // 全表读取触发垃圾回收,索引项这时才真正去掉。
        let db = open(copy.to_str().unwrap());
        for table in touch {
            db.query(&format!("SELECT COUNT(*) FROM {table}"), &[]).unwrap();
        }
        db.close().unwrap();
        let new = Raw::read(&copy);
        fs::remove_file(&copy).unwrap();
        let mut changed = 0;
        for &relation in relations {
            for page in raw.of_table(7, 28, relation) {
                if raw.page(page)[33] == 0 && raw.page(page)[16..] != new.page(page)[16..] {
                    put(&path, &raw, page, new.page(page));
                    changed += 1;
                }
            }
        }
        assert!(changed > 0, "没有改动任何索引页");
    };
    let exec = |statements: &[&str]| {
        let db = open(text);
        for sql in statements {
            db.exec(sql).unwrap();
        }
        db.close().unwrap();
    };
    let shutdown = |flags: u16| {
        let mut bytes = fs::read(&path).unwrap();
        bytes[42] |= flags as u8;
        bytes[43] |= (flags >> 8) as u8;
        fs::write(&path, bytes).unwrap();
    };
    let damage = match kind {
        "used_nbackup" => return exec(&["ALTER DATABASE BEGIN BACKUP", "ALTER DATABASE END BACKUP"]),
        // 很长的 BLOB 分成多页存放,它的开头是页号,比事务编号大。
        "long_blobs" => {
            return exec(&[
                "CREATE TABLE L (ID INTEGER, B BLOB)",
                "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < 200) DO BEGIN \
                 INSERT INTO L VALUES (:I, LPAD('', 30000, 'picture ' || :I)); I = I + 1; END END",
            ])
        }
        "difference_file" => {
            return exec(&[&format!("ALTER DATABASE ADD DIFFERENCE FILE '{}'", dir.join("D.DLT").display())])
        }
        "dropped_shadow" | "cleared_shadow" => {
            let create = format!("CREATE SHADOW 1 '{}'", dir.join("S.SHD").display());
            exec(&[&create, "DROP SHADOW 1"]);
            exec(&["SELECT 1 FROM RDB$DATABASE"]);
            // 只有读过这张表,引擎才会清掉残留的旧记录。
            if kind == "cleared_shadow" {
                exec(&["SELECT COUNT(*) FROM RDB$FILES"]);
            }
            return;
        }
        // 引擎自身的限制:字段单独授过权,再改名,备份就无法恢复。
        "renamed_grant" => {
            return exec(&["GRANT UPDATE (CITY) ON CUSTOMERS TO CASHIER", "ALTER TABLE CUSTOMERS ALTER CITY TO TOWN"])
        }
        "offline_multi" => return shutdown(0x80),
        "offline_full" => return shutdown(0x1000),
        "lost_function" => {
            exec(&["DECLARE EXTERNAL FUNCTION LPAD2 CSTRING(80), INTEGER, CSTRING(1) RETURNS CSTRING(80) FREE_IT \
                    ENTRY_POINT 'IB_UDF_lpad' MODULE_NAME 'ib_udf'"]);
            let sql = "DELETE FROM RDB$FUNCTION_ARGUMENTS WHERE RDB$FUNCTION_NAME = 'LPAD2'";
            return stale_index(&[15], sql, &["RDB$FUNCTION_ARGUMENTS"]);
        }
        "lost_view_relation" => {
            let sql = "DELETE FROM RDB$VIEW_RELATIONS WHERE RDB$VIEW_NAME = 'ORDER_VIEW' AND RDB$RELATION_NAME = 'CUSTOMERS'";
            return stale_index(&[7], sql, &["RDB$VIEW_RELATIONS"]);
        }
        "healthy" | "shadow_manual" => return,
        "shadow_moved" => return fs::rename(&path, dir.join("MOVED.FDB")).unwrap(),
        "shadow_auto" => {
            let db = open(text);
            db.exec(&format!("CREATE SHADOW 1 '{}'", dir.join("DATA.SHD").display())).unwrap();
            return db.close().unwrap();
        }
        "trigger" => {
            return bad_row(12, "SELECT RDB$DB_KEY FROM RDB$TRIGGERS WHERE RDB$TRIGGER_NAME = 'ORDERS_BI'")
        }
        "procedure" => {
            return bad_row(26, "SELECT RDB$DB_KEY FROM RDB$PROCEDURES WHERE RDB$PROCEDURE_NAME = 'ORDER_COUNT'")
        }
        "lost_column" => {
            return stale_index(&[2], "ALTER TABLE CUSTOMERS DROP CITY", &["RDB$FIELDS", "RDB$RELATION_FIELDS"])
        }
        "lost_index" => {
            return stale_index(&[3, 4], "DROP INDEX IX_ORDERS_ORDERED", &["RDB$INDICES", "RDB$INDEX_SEGMENTS"])
        }
        "loop" => return endless_loop(&path, "ORDERS"),
        "hidden_page" => return println!("HIDDEN {}", hide_data_page(&path, "ORDERS")),
        "pointer_and_data" => {
            let db = open(text);
            let id = tables(&db).into_iter().find(|t| t.name == "ORDERS").unwrap().id;
            db.close().unwrap();
            let raw = Raw::read(&path);
            damage_directory(&path, id, id, "zeroed0");
            return put(&path, &raw, raw.middle_data_page(id), &vec![0; raw.page_size]);
        }
        "hidden_and_pointer" => {
            println!("HIDDEN {}", hide_data_page(&path, "CUSTOMERS"));
            Damage::PointerPageZeroed
        }
        // 每行一个事务,然后把文件头中最后的事务编号改小。
        "old_header" => {
            let db = open(text);
            db.exec("CREATE TABLE ENTRIES (ID INTEGER NOT NULL PRIMARY KEY)").unwrap();
            for i in 0..500 {
                db.exec(&format!("INSERT INTO ENTRIES VALUES ({i})")).unwrap();
            }
            db.close().unwrap();
            fs::copy(&path, dir.join("good.fdb")).unwrap();
            let mut bytes = fs::read(&path).unwrap();
            // 最早和最后的事务编号都是较早时的值。
            for at in [28, 32, 36] {
                let old = i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) - 200;
                bytes[at..at + 4].copy_from_slice(&old.to_le_bytes());
            }
            return fs::write(&path, bytes).unwrap();
        }
        "index" => Damage::IndexGarbage,
        "index_crash" => Damage::IndexCrash,
        "page_zeroed" => Damage::DataPageZeroed,
        "row_bad" => Damage::DataPageRowBad,
        "pointer" => Damage::PointerPageZeroed,
        "tip" => Damage::TipZeroed,
        "truncated" => Damage::Truncated,
        "dup_key" => Damage::DuplicateKey,
        "orphan" => Damage::OrphanForeignKey,
        "header" => Damage::HeaderZeroed,
        "system" => Damage::SystemTableZeroed,
        _ => panic!("未知的样本 {kind}"),
    };
    inflict(&path, if kind == "dup_key" { "PRODUCTS" } else { "ORDERS" }, damage);
}

fn child_command(job: &str, dir: &Path) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "child_process", "--nocapture"])
        .env("FBREPAIR_CHILD", format!("{job}|{}", dir.display()));
    command
}

fn child(job: &str, dir: &Path) -> String {
    let out = child_command(job, dir).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success() && text.contains("1 passed"), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    text
}

/// 占用着引擎的另一个程序,有自己的运行目录。Drop 时结束。
struct Holder(Child, Dir);

impl Holder {
    fn start(job: &str) -> Holder {
        let dir = Dir::new(job);
        let holder = Holder(child_command(job, &dir.0).stdout(Stdio::null()).spawn().unwrap(), dir);
        let started = Instant::now();
        while !holder.1 .0.join("ready").exists() {
            assert!(started.elapsed() < Duration::from_secs(30), "没有就绪");
            sleep(Duration::from_millis(100));
        }
        holder
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
        sleep(Duration::from_millis(300));
    }
}

// ---- 测试 ----

/// 工具只允许运行一个,所以各测试轮流进行。
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Run {
    code: i32,
    text: String,
    /// 丢失或改变的行数。没有替换时为 None。
    lost: Option<usize>,
    log: String,
    elapsed: Duration,
    /// 引擎找不到、但仍在文件中的记录数。
    hidden: usize,
    /// 引擎重复读出的,或者从别的表读出的记录数。
    repeated: usize,
    /// 修复后多出来的行:内容变了,或者重复。
    extra: usize,
    /// 各表丢失或改变的行数。
    tables: BTreeMap<String, usize>,
}

fn repair(dir: &Dir, name: &str) -> Run {
    let path = dir.0.join(name);
    let before = fs::read(&path).unwrap();
    // 在另一台机器上运行时,由环境变量指出程序的位置。
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    let started = Instant::now();
    let out = Command::new(exe)
        .args(["repair", path.to_str().unwrap(), "--apply"])
        .env("FBREPAIR_SPIN_SECS", "4")
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let code = out.status.code().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("######## {}: 退出码 {code}, {elapsed:?}\n{text}", dir.0.display());

    // 无论结果如何,损坏前的原文件都必须原样保留:没有替换时是它自己,替换后是备份。
    let files: Vec<_> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().path()).collect();
    let backup = files.iter().find(|p| p.to_str().unwrap().contains(".original-"));
    assert!(fs::read(backup.unwrap_or(&path)).unwrap() == before, "原库被改动");
    let log = files.iter().find_map(|p| fs::read_to_string(p.join("log.txt")).ok()).unwrap_or_default();
    for left in ["engine.fdb", "work.fdb", "level1.fbk", "level2.fbk", "level3.fbk", "level3.idx"] {
        assert!(!files.iter().any(|p| p.join(left).exists()), "留下了 {left}");
    }
    let compared = backup.map(|_| child("compare", &dir.0)).unwrap_or_default();
    let sum = |label: &str| {
        let lines = compared.lines().filter(|l| l.contains(label));
        lines.map(|l| l.rsplit(' ').next().unwrap().parse::<usize>().unwrap()).sum()
    };
    let (lost, extra) = (backup.map(|_| sum("ROWS ")), sum("EXTRA "));
    println!("丢失或改变的行: {lost:?},多出来的行: {extra}");
    let each = compared.lines().filter_map(|l| l.split_once("ROWS ")?.1.rsplit_once(' '));
    let tables = each.map(|(t, n)| (t.to_owned(), n.parse().unwrap())).collect();
    Run { code, text, lost, log, elapsed, hidden: 0, repeated: 0, extra, tables }
}

fn case(kind: &str, status: &str, mentions: &[&str]) -> Run {
    let run = make_and_repair(kind, status);
    let code = match status {
        "Healthy" | "Fixed" => 0,
        "Partial" => 1,
        _ => 2,
    };
    assert!(run.code == code && run.text.contains(status), "应为 {status}\n{}\n{}", run.text, run.log);
    for text in mentions {
        assert!(run.text.contains(text), "没有提到 {text}\n{}", run.text);
    }
    if status == "Fixed" {
        assert_eq!(run.lost, Some(0));
    }
    run
}

/// `status` 只用来决定要不要检查重建目录时没有改动。
fn make_and_repair(kind: &str, status: &str) -> Run {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new(&format!("flow-{kind}"));
    let made = child(kind, &dir.0);
    if dir.0.join("CUT.FDB").exists() {
        fs::rename(dir.0.join("CUT.FDB"), dir.0.join("DATA.FDB")).unwrap();
    }
    let shadow = fs::read(dir.0.join("DATA.SHD")).ok();
    // 没有损坏的数据库,不管经历过什么,重建目录时一个字节也不能改。
    if status == "Healthy" || kind.starts_with("used_") || kind == "killed_insert" {
        let bytes = fs::read(dir.0.join("DATA.FDB")).unwrap();
        let mut copy = Cursor::new(bytes.clone());
        let found = census(&mut copy, u16::from_le_bytes([bytes[16], bytes[17]])).unwrap();
        assert_eq!(rebuild(&mut copy, &found).unwrap(), (vec![], vec![]), "{kind}: {found:?}");
        assert!(copy.into_inner() == bytes, "{kind}");
    }
    let mut run = repair(&dir, if kind == "shadow_moved" { "MOVED.FDB" } else { "DATA.FDB" });
    assert!(fs::read(dir.0.join("DATA.SHD")).ok() == shadow, "影子文件被改动");
    let number = |label: &str| made.lines().find_map(|l| l.split_once(label)).map_or(0, |l| l.1.parse().unwrap());
    (run.hidden, run.repeated) = (number("HIDDEN "), number("REPEATED "));
    run
}

#[test]
fn healthy_database_is_not_replaced() {
    assert_eq!(case("healthy", "Healthy", &["没有发现损坏"]).lost, None);
}

#[test]
fn index_damage_is_fixed() {
    case("index", "Fixed", &["未发现数据丢失"]);
    case("index_crash", "Fixed", &["未发现数据丢失"]);
}

#[test]
fn data_damage_loses_only_what_is_reported() {
    // 坏页上的行,以及内容在坏页上的一个 BLOB。
    let lost = case("page_zeroed", "Partial", &["表 ORDERS", "长文本"]).lost.unwrap();
    assert!((1..=26).contains(&lost), "{lost}");
    assert_eq!(case("row_bad", "Partial", &["表 ORDERS:原有 2000 条,修复后 1999 条,少 1 条"]).lost, Some(1));
}

#[test]
fn truncated_file_keeps_the_rest() {
    let lost = case("truncated", "Partial", &["表 ORDERS", "表 Order Line"]).lost.unwrap();
    assert!((1..=2060).contains(&lost), "{lost}");
}

const FOUND: &str = "目录损坏,已重建,记录已找回";
/// 重建了整个指针页时,不知道有没有别的数据页也损坏了。
const REBUILT: &str = "目录损坏,已重建,文件中还能找到的记录都已救回;如果还有数据页损坏,其中的记录无法计数";

/// 全部找回,没有一条重复,而且说明了 `tables` 中各表的目录损坏过。
fn whole(kind: &str, tables: &[&str], others: usize) -> Run {
    let run = case(kind, "Partial", &["逐表抢救", &format!("记录数一致的表:{others} 个")]);
    assert_eq!((run.lost, run.extra), (Some(0), 0), "{kind}\n{}\n{}", run.text, run.log);
    for table in tables {
        // 引擎读得出来,说明指针页都在。
        let line = run.line(table);
        assert!(line.contains(if line.contains("引擎读不出来") { REBUILT } else { FOUND }), "{table}\n{}", run.text);
    }
    assert_eq!(run.text.matches("目录损坏,已重建").count(), tables.len(), "{}", run.text);
    for loss in ["至少少", "条记录读不出来", "可能有丢失", "仍有丢失", "没有重建", "有重复的记录"] {
        assert!(!run.text.contains(loss), "{loss}\n{}", run.text);
    }
    run
}

/// 一张表的指针页损坏时,前两级都失败;重建之后全部找回。
#[test]
fn zeroed_pointer_page_is_rebuilt() {
    whole("pointer", &["ORDERS"], 4);
}

/// 引擎找不到一页记录,也不报错,两边的记录数一样少。只有直接看文件才能发现。
#[test]
fn hidden_page_is_found_again() {
    let run = whole("hidden_page", &["ORDERS"], 4);
    let (hidden, seen) = (run.hidden, 2000 - run.hidden);
    assert!(hidden > 0 && run.text.contains(&format!("引擎读出 {seen} 条,另有至少 {hidden} 条在文件中却找不到")), "{}", run.text);
    whole("hidden_and_pointer", &["CUSTOMERS", "ORDERS"], 3);
}

/// 每张表有三个指针页,其中任何一个读不出来,引擎就读不出整张表。
#[test]
fn any_pointer_page_is_rebuilt() {
    for kind in ["dir_zeroed0_4096", "dir_zeroed1_8192", "dir_zeroed2_4096", "dir_data1_4096", "dir_pointer0_4096"] {
        whole(kind, &["P"], 3);
    }
}

#[test]
fn wrong_entries_are_corrected() {
    for kind in ["dir_empty_8192", "dir_foreign_4096", "dir_twice_4096", "dir_count_4096", "dir_swapped_4096"] {
        let run = whole(kind, &["P"], 3);
        // 重复读出的不能抵消找不到的。
        let (hidden, repeated) = (run.hidden, run.repeated);
        let repeats = if repeated > 0 { format!("(其中 {repeated} 条是重复的或者别的表的)") } else { String::new() };
        let expected = format!("条{repeats},另有至少 {hidden} 条在文件中却找不到");
        assert!(hidden == 0 || run.text.contains(&expected), "没有提到 {expected}\n{}", run.text);
    }
}

/// 引擎备份时不报错,只是把找不到的长文本变成空的,记录数也不少。
#[test]
fn hidden_blob_pages_are_found_again() {
    for kind in ["dir_blob_4096", "dir_blob_8192", "dir_blob_4096_update"] {
        whole(kind, &["B"], 3);
    }
}

#[test]
fn rows_with_unfinished_changes_keep_their_committed_content() {
    for kind in ["dir_zeroed0_4096_update", "dir_empty_4096_update", "dir_twice_8192_delete", "dir_zeroed2_4096_delete"] {
        whole(kind, &["P"], 3);
    }
}

/// 文件头是较早时的内容:引擎认为较新的记录都没有提交,还会把用过的编号再用一次。改正之后,已提交的全部读得出来。
#[test]
fn rows_hidden_by_an_old_header_are_found_again() {
    let run = case("old_header", "Partial", &["文件头与各次保存的记录对不上,已在副本中调整,原文件没有改动", "记录数一致的表:6 个"]);
    assert_eq!((run.lost, run.extra), (Some(0), 0), "{}", run.text);
}

/// 没有提交的修改和删除不能掩盖引擎找不到的记录。找回来的是修改之前的内容。
fn masked_rows_are_found(kind: &str, all: usize) {
    let run = whole(kind, &["T"], 1);
    let expected = format!("表 T:引擎读出 {} 条,另有至少 {} 条在文件中却找不到;修复后 {all} 条", all - run.hidden, run.hidden);
    assert!(run.hidden > 0 && run.text.contains(&expected), "没有提到 {expected}\n{}", run.text);
}

/// 修改时引擎把空出来的位置给了新的一页,原来那一页补不回去,只能说明。
fn replaced_rows_are_reported(kind: &str, all: usize) {
    let run = case(kind, "Partial", &["记录数一致的表:1 个"]);
    let (left, hidden) = (all - run.hidden, run.hidden);
    let expected = format!("表 T:引擎读出 {left} 条,另有至少 {hidden} 条在文件中却找不到;修复后 {left} 条,至少少 {hidden} 条");
    assert!(hidden > 0 && run.text.contains(&expected) && !run.text.contains(FOUND), "没有提到 {expected}\n{}", run.text);
    assert_eq!((run.lost, run.extra), (Some(hidden), 0), "{}", run.text);
    // 逐表抢救用同样的方法判断,得到同样的数目。
    assert!(run.log.contains(&format!("hidden: {hidden},")), "{}", run.log);
}

#[test]
fn unfinished_update_does_not_mask_hidden_rows() {
    replaced_rows_are_reported("masked_part", 20000);
}

#[test]
fn unfinished_update_of_all_does_not_mask_hidden_rows() {
    replaced_rows_are_reported("masked_all", 5000);
}

/// 找不到的页上,最新的版本也没有提交。
#[test]
fn hidden_rows_with_unfinished_changes_are_found() {
    masked_rows_are_found("masked_later", 5000);
}

#[test]
fn unfinished_delete_does_not_mask_hidden_rows() {
    masked_rows_are_found("masked_delete", 5000);
}

/// 中断的大量写入留下的记录从来没有提交过,无论过了多久都不能说成丢失。
#[test]
fn rows_of_a_killed_insert_are_not_reported() {
    let run = case("killed_insert", "Partial", &["记录数一致的表:2 个"]);
    assert!(!run.text.contains("找不到"), "{}", run.text);
    // 重建目录时也不能把它们带回来。
    whole("killed_pointer", &["T"], 1);
}

/// 文件中留有的旧内容不是丢失的数据。
#[test]
fn deleted_rows_are_not_reported() {
    for kind in ["used_deleted", "used_updated", "used_emptied", "used_collected", "used_swept", "used_recreated"] {
        case(kind, "Healthy", &["没有发现损坏"]);
    }
}

#[test]
fn unfinished_changes_are_not_reported() {
    for kind in ["used_unfinished", "used_long"] {
        case(kind, "Healthy", &["没有发现损坏"]);
    }
    // 引擎自己的校验认为有一处错误(分配了还没有用上的页),所以不会是完好,但没有丢失记录。
    let run = case("used_uncommitted", "Partial", &["共 1 处", "记录数一致的表:2 个"]);
    println!("{}", run.log);
    assert!(!run.text.contains("找不到") && !run.text.contains("没有保存完成"), "{}", run.text);
}

#[test]
fn broken_keys_are_reported() {
    assert_eq!(case("dup_key", "Partial", &["没有建成", "PK_PRODUCTS"]).lost, Some(1));
    assert_eq!(case("orphan", "Partial", &["没有建成", "FK_ORDERS_PRODUCT"]).lost, Some(1));
}

/// 正常的库不能误报:那样运维人员会习惯于忽略警告。
#[test]
fn rich_healthy_databases_are_healthy() {
    case("rich3", "Healthy", &["没有发现损坏"]);
    case("rich1", "Healthy", &["没有发现损坏"]);
}

/// `RDB$FILES` 中也有增量备份的记录,它们不是影子文件。
#[test]
fn databases_that_used_backup_files_are_accepted() {
    case("used_nbackup", "Healthy", &[]);
    case("difference_file", "Healthy", &[]);
}

#[test]
fn offline_databases_are_repaired() {
    case("offline_multi", "Healthy", &["离线"]);
    case("offline_full", "Healthy", &["离线"]);
}

/// 系统索引损坏时,核对清单未必能发现全部丢失,所以一律不能说修复完成。
#[test]
fn damaged_system_index_is_never_fixed() {
    case("lost_function", "Partial", &["系统索引"]);
    case("lost_view_relation", "Partial", &["系统索引"]);
}

/// 有程序占用文件、不允许改名时,替换失败,原库原样留在原处。
#[test]
fn failed_swap_leaves_the_original() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("flow-swap");
    child("index", &dir.0);
    let path = dir.0.join("DATA.FDB");
    let reader = fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
    let run = repair(&dir, "DATA.FDB");
    assert!(run.code == 2 && run.text.contains("替换失败") && run.text.contains("原数据库没有改动"), "{}", run.text);
    assert!(run.lost.is_none() && path.exists());
    drop(reader);
}

/// 取消后只剩原库。
#[test]
fn cancelling_leaves_nothing_behind() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("flow-cancel");
    child("index", &dir.0);
    let files = || fs::read_dir(&dir.0).unwrap().count();
    let before = (files(), fs::read(dir.0.join("DATA.FDB")).unwrap());
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    for step in ["检查运行环境", "复制数据库", "读取表和记录数", "检查损坏情况", "直接备份并恢复"] {
        let out = Command::new(&exe)
            .args(["repair", &dir.file("DATA.FDB"), "--apply"])
            .env("FBREPAIR_CANCEL_AT", step)
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.code() == Some(2) && text.contains("已取消") && text.contains(step), "{step}\n{text}");
        assert!((files(), fs::read(dir.0.join("DATA.FDB")).unwrap()) == before, "{step}");
    }
}

/// 引擎的备份经过系统索引查找字段,索引缺一项时会悄悄丢掉整个字段。
#[test]
fn objects_lost_through_system_indexes_are_reported() {
    case("lost_column", "Partial", &["CUSTOMERS.CITY"]);
    case("lost_index", "Partial", &["IX_ORDERS_ORDERED"]);
}

#[test]
fn objects_lost_by_mending_are_reported() {
    // 原库中的这一类也读不全,所以说不出具体的名字,只能说明无法核对。
    case("trigger", "Partial", &["无法核对", "触发器"]);
    case("procedure", "Partial", &["无法核对", "存储过程"]);
}

#[test]
fn hopeless_databases_fail_clearly() {
    for kind in ["tip", "system"] {
        assert_eq!(case(kind, "Failed", &["修复失败"]).lost, None);
    }
    case("header", "", &["不是 Firebird 数据库"]);
    case("renamed_grant", "Failed", &["校验没有发现损坏"]);
}

#[test]
fn shadow_files_are_never_touched() {
    for kind in ["shadow_manual", "shadow_auto", "shadow_moved"] {
        case(kind, "", &["影子文件"]);
    }
    // 影子文件删除后,旧记录可能还留在文件中,分不清是否仍然有效,所以照样拒绝,但要说明出路。
    case("dropped_shadow", "", &["曾经带有", "gbak"]);
    case("cleared_shadow", "Healthy", &[]);
}

/// 引擎陷入死循环时按没有读写来判断,不会一直等下去。
#[test]
fn endless_loop_is_stopped() {
    let run = case("loop", "Partial", &["可能有丢失;另有 1 条记录或修改无法判断是否保存过"]);
    assert!(run.lost.unwrap() <= 1, "{:?}", run.lost);
    assert!(run.elapsed < Duration::from_secs(60), "{:?}", run.elapsed);
    assert!(run.log.contains("引擎停住"), "{}", run.log);
}

/// 其他程序以写方式打开着数据库时拒绝修复,不留下任何文件。
#[test]
fn database_in_use_is_refused() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("flow-busy");
    child("healthy", &dir.0);
    let files = || fs::read_dir(&dir.0).unwrap().count();
    let before = files();
    let user = fs::OpenOptions::new().read(true).write(true).open(dir.0.join("DATA.FDB")).unwrap();
    // 不能用 repair():原库被占用时读不出来。
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    let out = Command::new(exe).args(["repair", &dir.file("DATA.FDB")]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("正在使用"));
    drop(user);
    assert_eq!(files(), before);
}

/// 真机上出现过:另一个引擎(如 Firebird 服务)正在运行时,工具一直停在第一次打开数据库。
#[test]
fn works_beside_another_engine() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("flow-beside");
    child("index", &dir.0);
    let session = in_session_zero();
    let holder = Holder::start("hold");
    let run = repair_only(&dir);
    drop(holder);
    // 会话 0 中两种名字相同,避不开,只能明确提示。
    assert!(if session { run.contains("另一个程序") } else { run.contains("Fixed") }, "{run}");
}

/// 两种名字都被占用时立即说明原因,而不是一直等待。
#[test]
fn refuses_when_both_names_are_taken() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("flow-both");
    child("index", &dir.0);
    let first = Holder::start("hold_session");
    let second = (!in_session_zero()).then(|| Holder::start("hold"));
    let started = Instant::now();
    let run = repair_only(&dir);
    assert!(run.contains("另一个程序") && started.elapsed() < Duration::from_secs(20), "{run}");
    drop((first, second));
}

fn repair_only(dir: &Dir) -> String {
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    let out = Command::new(exe).args(["repair", &dir.file("DATA.FDB")]).output().unwrap();
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn in_session_zero() -> bool {
    use windows_sys::Win32::System::{RemoteDesktop::ProcessIdToSessionId, Threading::GetCurrentProcessId};
    let mut session = 1;
    // SAFETY: session 是有效的输出变量。
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    session == 0
}

// ---- 不知道有没有提交的内容 ----

impl Run {
    /// 报告中一张表的那一行。
    fn line(&self, table: &str) -> &str {
        self.text.lines().find(|l| l.starts_with(&format!("表 {table}:"))).unwrap_or_default()
    }

    /// 报告说一张表少了多少条。
    fn fewer(&self, table: &str) -> usize {
        let rest = self.line(table).split_once(",至少少 ").or(self.line(table).split_once(",少 "));
        rest.map_or(0, |(_, rest)| rest.split_once(' ').unwrap().0.parse().unwrap())
    }

    /// 报告说一张表有多少条无法判断。
    fn unknown(&self, table: &str) -> usize {
        let count = self.line(table).split_once(UNKNOWN).and_then(|(before, _)| before.rsplit_once("另有 "));
        count.map_or(0, |(_, n)| n.trim_end_matches(" 条记录或修改").parse().unwrap())
    }
}

const UNKNOWN: &str = "无法判断是否保存过,没有放入新库";

/// 中断的写入有 20000 条,其中许多页留在文件中没有登记。无论怎样损坏,没有提交过的一条也不能回来。
#[test]
fn unsaved_rows_never_come_back() {
    for page_size in [4096, 8192] {
        // 最早的事务页清零:引擎不需要它,直接备份就是对的。
        let run = case(&format!("state_zero0_{page_size}_insert"), "Partial", &["记录数一致的表:2 个"]);
        assert_eq!((run.lost, run.extra), (Some(0), 0), "{}", run.text);
        assert!(run.line("T").starts_with("表 T:原有 900 条,修复后 900 条;另有 ") && run.unknown("T") > 5000, "{}", run.text);
        assert!(!run.text.contains("逐表抢救") && !run.text.contains("找不到"), "{}", run.text);

        // T 的指针页也清零:哪些页属于它,已经无法判断。
        let run = case(&format!("state_zero0_{page_size}_insert_pointer"), "Partial", &["记录数一致的表:2 个"]);
        assert_eq!((run.extra, run.lost), (0, Some(run.tables["T"])), "{}", run.text);
        assert!(run.unknown("T") > 5000 + run.tables["T"], "{}", run.text);

        // 文件头中最后的编号小了一:引擎会再次使用中断的那个编号,那些记录就变成已提交的了。
        let run = case(&format!("state_head1_{page_size}_insert"), "Partial", &["记录数一致的表:2 个", "文件头"]);
        assert_eq!((run.lost, run.extra), (Some(0), 0), "{}", run.text);
        assert!(run.line("T").starts_with("表 T:原有 800 条,修复后 800 条;另有 ") && run.unknown("T") > 5000, "{}", run.text);
        assert!(!run.text.contains("逐表抢救") && !run.text.contains("找不到"), "{}", run.text);
    }
}

/// 没有提交过的内容不会回来;少了记录一定说明;别的表不受影响,除非引擎自己就读不出来。
fn states_are_respected(what: &str, page_size: u16) {
    for change in ["insert", "update", "delete"] {
        for pointer in ["", "_pointer"] {
            let kind = format!("state_{what}_{page_size}_{change}{pointer}");
            let run = make_and_repair(&kind, "");
            // 引擎正在使用的事务页清零时,它什么也读不出来。
            if run.code == 2 {
                assert!(what == "zero2" && run.text.contains("修复失败"), "{kind}\n{}", run.text);
                continue;
            }
            assert_eq!(run.extra, 0, "{kind}\n{}", run.text);
            assert!(run.code == 1, "{kind} 不能说没有损坏\n{}", run.text);
            for (table, &lost) in &run.tables {
                let line = run.line(table);
                let told = run.unknown(table) + run.fewer(table) >= lost;
                assert!(told, "{kind}: 表 {table} 少了 {lost} 条\n{}\n{}", run.text, run.log);
                assert!(run.unknown(table) == 0 || !line.contains("已找回"), "{kind}\n{}", run.text);
                // 目录完好的表,引擎能读出的一条也不能少。
                assert!(table == "T" || line.is_empty() || line.contains(UNKNOWN), "{kind}\n{}", run.text);
            }
            println!("矩阵 {kind}: 少了 {:?},无法判断 T {} B {}", run.tables, run.unknown("T"), run.unknown("B"));
        }
    }
}

#[test]
fn oldest_transaction_page_is_unreadable() {
    states_are_respected("zero0", 4096);
}

#[test]
fn middle_transaction_page_is_unreadable() {
    states_are_respected("zero1", 4096);
}

#[test]
fn last_transaction_page_is_unreadable() {
    states_are_respected("zero2", 4096);
}

/// 表 B 的目录完好,不能因为重建 T 的目录而少了记录。
#[test]
fn oldest_transaction_page_is_old() {
    states_are_respected("old0", 4096);
}

#[test]
fn middle_transaction_page_is_old() {
    states_are_respected("old1", 4096);
}

#[test]
fn last_transaction_page_is_old() {
    states_are_respected("old2", 4096);
}

#[test]
fn header_is_a_little_old() {
    states_are_respected("head1", 4096);
}

#[test]
fn header_is_very_old() {
    states_are_respected("head80", 4096);
}

#[test]
#[ignore = "要运行很久"]
fn transaction_damage_at_8192() {
    let what = env::var("FBREPAIR_STATE").unwrap_or("zero0,zero1,zero2,old0,old1,old2,head1,head80".into());
    what.split(',').for_each(|what| states_are_respected(what, 8192));
}

/// 相邻的页常常一起损坏:指针页和一个数据页。那一页上有多少条记录,已经没有办法知道。
#[test]
fn rows_on_a_lost_data_page_are_not_called_recovered() {
    let run = case("pointer_and_data", "Partial", &["其中的记录无法计数"]);
    assert!(run.lost.unwrap() > 0 && run.extra <= 1, "{}", run.text);
    assert!(!run.text.contains("已找回") && run.line("ORDERS").contains("引擎读不出来,文件中至少有"), "{}", run.text);
}

/// 指针页还在,只有登记项损坏,同一张表的一个数据页也损坏了:那一项清空了,补不回来。
#[test]
fn cleared_entries_are_not_called_recovered() {
    for how in ["empty", "twice", "count"] {
        let run = case(&format!("data_and_{how}"), "Partial", &["其中的记录无法计数", "有些位置找不到数据页", "无法区分:T 1 处。"]);
        assert_eq!(run.lost, Some(run.hidden), "{how}\n{}", run.text);
        assert!(run.hidden > 0 && run.line("T").contains(REBUILT) && !run.text.contains(FOUND), "{how}\n{}", run.text);
    }
}

/// `RDB$PAGES` 中一个事务页的序号错了,引擎已经不需要那一页。它后面的编号不可信,文件头不能照着改,
/// 否则引擎再也打不开副本。
#[test]
fn numbers_behind_a_gap_do_not_change_the_header() {
    for kind in ["state_seq101_4096_insert", "state_seq3_4096_insert"] {
        let run = case(kind, "Partial", &[]);
        assert_eq!((run.lost, run.extra), (Some(0), 0), "{kind}\n{}", run.text);
        assert!(!run.text.contains("文件头"), "{kind}\n{}", run.text);
    }
}

/// 逐个检查,最后一起列出没有通过的。
fn each(kinds: &[&str], check: impl Fn(&str)) {
    let failed: Vec<_> = kinds.iter().filter(|k| catch_unwind(AssertUnwindSafe(|| check(k))).is_err()).collect();
    assert!(failed.is_empty(), "没有通过: {failed:?}");
}

const MAYBE: &str = "无法判断是否保存过,其中一部分可能已进入新库,请核对";

/// 文件头和第一个事务页都是旧的,编号刚好跨到第二页:第二页完好,接得上,所以没有提交的一条也不会回来。
#[test]
fn a_sound_page_behind_an_old_one_is_believed() {
    each(&["edge_16302_old_ok_16322_insert", "edge_16257_old_ok_16322_insert_rows", "edge_16302_old_old_16322_insert",
        "edge_12000_old_ok_16322_update", "edge_16302_old_ok_16322_delete"], |kind| {
        let run = case(kind, "Partial", &[]);
        // 旧的一页中,提交过的那条记录也无法判断。
        let unknown = usize::from(kind.ends_with("rows"));
        assert_eq!((run.lost, run.unknown("K"), run.extra), (Some(unknown), unknown, 0), "{kind}\n{}", run.text);
        assert!(!run.text.contains("可能已进入新库"), "{kind}\n{}", run.text);
    });
}

/// 第二个事务页读不出来,或者接不上,而引擎又用到了那里的编号:没有提交的内容可能进来了,必须说明。
#[test]
fn reused_numbers_are_told() {
    each(&["edge_16302_cur_zero_16322_insert", "edge_16302_old_zero_16322_insert", "edge_16257_cur_zero_16322_update",
        "edge_16302_cur_zero_16309_delete", "edge_12000_cur_zero_16322_insert"], |kind| {
        let run = make_and_repair(kind, "");
        assert!(run.code == 1 && run.line("T").contains(MAYBE), "{kind}\n{}", run.text);
        assert!(!run.text.contains("没有放入新库") && !run.text.contains("已找回"), "{kind}\n{}", run.text);
    });
}

/// 同上,但是引擎没有用到那些编号,没有提交的内容确实没有进来。
#[test]
fn numbers_not_reached_keep_rows_out() {
    each(&["edge_16302_cur_zero_17500_insert", "edge_12000_old_zero_16322_insert", "edge_16302_cur_zero_17500_update_pointer"], |kind| {
        let run = make_and_repair(kind, "");
        assert!(run.code == 1 && run.extra == 0 && run.line("T").contains(UNKNOWN), "{kind}\n{}", run.text);
        assert!(!run.text.contains(MAYBE), "{kind}\n{}", run.text);
    });
}

/// 不管编号怎样越过事务页的边界:没有提交的内容进来了,或者少了什么,一定说明。
#[test]
fn nothing_unsaved_comes_in_untold() {
    let kinds = env::var("FBREPAIR_EDGE").unwrap_or(
        "edge_16302_cur_lost_16322_insert,edge_16302_cur_zero_16322_insert_pointer,edge_16302_cur_zero_16312_delete".into(),
    );
    each(&kinds.split(',').collect::<Vec<_>>(), |kind| {
        let run = make_and_repair(kind, "");
        println!("边界 {kind}: 退出码 {},少了 {:?},多了 {},{}", run.code, run.tables, run.extra, run.line("T"));
        if run.code == 2 {
            return assert!(run.text.contains("修复失败"), "{kind}\n{}", run.text);
        }
        assert!(run.code == 1, "{kind}\n{}", run.text);
        assert!(run.extra == 0 || run.text.contains(MAYBE), "{kind}\n{}", run.text);
        for (table, &lost) in &run.tables {
            let told = run.line(table).contains(MAYBE) || run.unknown(table) + run.fewer(table) >= lost;
            assert!(told, "{kind}: 表 {table} 少了 {lost} 条\n{}", run.text);
        }
    });
}

/// 没有提交的只是表的定义:各表的记录都没有问题,也要说明。
#[test]
fn unknown_definitions_are_told() {
    each(&["edge_16302_cur_zero_16312_create", "edge_16302_cur_zero_17500_create"], |kind| {
        let run = make_and_repair(kind, "");
        let told = run.text.contains("有些表的定义等内容无法判断是否保存过,其中一部分可能已进入新库,请核对");
        assert!(run.code == 1 && told == kind.contains("16312"), "{kind}\n{}", run.text);
    });
}

/// 原来就是空的项,与它的数据页一起损坏的项,看上去一样。文件中有清零了的页时,就不能说全部找回。
#[test]
fn empty_entries_with_a_blank_page_are_not_called_recovered() {
    let run = case("sector", "Partial", &[]);
    assert!(run.lost == Some(0) && run.line("T").contains(FOUND), "{}", run.text);
    let run = case("sector_and_data", "Partial", &[]);
    assert!(run.lost > Some(0) && run.line("T").contains(REBUILT) && !run.text.contains(FOUND), "{}", run.text);
}

/// BLOB 的开头不是事务编号。
#[test]
fn long_blobs_do_not_change_the_header() {
    case("long_blobs", "Healthy", &["没有发现损坏"]);
}
