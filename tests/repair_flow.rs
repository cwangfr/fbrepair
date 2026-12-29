//! 完整的修复流程:损坏样本 → 命令行程序修复并替换 → 与损坏前的数据比较。
//!
//! 本进程不加载引擎:造样本、比较、占用引擎都在子进程中进行。
#![cfg(windows)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    os::windows::fs::OpenOptionsExt,
    process::{Child, Command, Stdio},
    sync::{Mutex, PoisonError},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{
    corrupt::{inflict, Damage, Raw},
    engine,
    fixture::{build, tables, FixtureOpts},
    open, Dir, SYSDBA,
};
use fbrepair::{
    fb::db::{attach, create, AttachOpts, Db, Value},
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
        let new: BTreeSet<_> = new.get(table).into_iter().flatten().map(|r| r.1).collect();
        println!("ROWS {table} {}", rows.iter().filter(|r| !new.contains(&r.1)).count());
    }
}

fn put(path: &Path, raw: &Raw, page: u32, content: &[u8]) {
    let mut bytes = fs::read(path).unwrap();
    let at = page as usize * raw.page_size;
    bytes[at..at + raw.page_size].copy_from_slice(content);
    fs::write(path, bytes).unwrap();
}

/// 真实数据库中常见的各种定义,以及删过表、改过字段的历史。
const RICH: &[&str] = &[
    "CREATE DOMAIN D_NAME AS VARCHAR(20) DEFAULT 'x' NOT NULL CHECK (VALUE <> 'bad')",
    "CREATE DOMAIN D_NUM AS NUMERIC(15,2) DEFAULT 0",
    "CREATE EXCEPTION E_STOP 'stop'",
    "CREATE ROLE R_CASH", "CREATE ROLE R_BOSS",
    "CREATE GENERATOR G1", "SET GENERATOR G1 TO 123456", "CREATE GENERATOR G2", "SET GENERATOR G2 TO -5",
    "CREATE TABLE GONE (ID INTEGER NOT NULL PRIMARY KEY, V INTEGER CHECK (V > 0))",
    "CREATE TABLE A (ID INTEGER NOT NULL PRIMARY KEY, N D_NAME, M D_NUM, U INTEGER NOT NULL UNIQUE, C INTEGER CHECK (C > 0), C2 INTEGER DEFAULT 7 NOT NULL CHECK (C2 < 100), ARR INTEGER [1:5], B BLOB SUB_TYPE 1, X COMPUTED BY (ID * 2))",
    "CREATE TABLE B (ID INTEGER NOT NULL PRIMARY KEY, A_ID INTEGER REFERENCES A ON DELETE CASCADE ON UPDATE CASCADE, A2 INTEGER, CONSTRAINT FK2 FOREIGN KEY (A2) REFERENCES A ON DELETE SET NULL)",
    "CREATE TABLE NOKEY (S VARCHAR(10), T VARCHAR(10))",
    "CREATE GLOBAL TEMPORARY TABLE TMP1 (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(5) DEFAULT 'q') ON COMMIT DELETE ROWS",
    "CREATE INDEX IX_EXPR ON A COMPUTED BY (UPPER(N))",
    "CREATE UNIQUE DESCENDING INDEX IX_UD ON A (U, C)",
    "CREATE INDEX IX_OFF ON B (A2)", "ALTER INDEX IX_OFF INACTIVE",
    "CREATE VIEW V1 (K, NN) AS SELECT ID, N FROM A WHERE C > 5 WITH CHECK OPTION",
    "CREATE VIEW V2 AS SELECT K FROM V1",
    "CREATE PROCEDURE P1 (I INTEGER, J INTEGER = 5) RETURNS (R INTEGER) AS BEGIN R = I + J; SUSPEND; END",
    "CREATE PROCEDURE P2 AS DECLARE Z INTEGER; BEGIN SELECT R FROM P1(1) INTO :Z; IF (Z > 1000) THEN EXCEPTION E_STOP; END",
    "CREATE TRIGGER T_A FOR A BEFORE INSERT OR UPDATE POSITION 3 AS BEGIN IF (NEW.ID IS NULL) THEN NEW.ID = GEN_ID(G1, 1); END",
    "CREATE TRIGGER T_OFF FOR A INACTIVE AFTER DELETE AS BEGIN END",
    "CREATE TRIGGER T_DB ON CONNECT AS BEGIN IF (1 = 0) THEN EXCEPTION E_STOP; END",
    "DECLARE EXTERNAL FUNCTION LOWER2 CSTRING(80) RETURNS CSTRING(80) FREE_IT ENTRY_POINT 'IB_UDF_lower' MODULE_NAME 'ib_udf'",
    "DECLARE EXTERNAL FUNCTION LPAD2 CSTRING(80), INTEGER, CSTRING(1) RETURNS CSTRING(80) FREE_IT ENTRY_POINT 'IB_UDF_lpad' MODULE_NAME 'ib_udf'",
    "GRANT SELECT ON A TO PUBLIC",
    "GRANT SELECT, INSERT, UPDATE (N, M) ON A TO CASHIER WITH GRANT OPTION",
    "GRANT ALL ON B TO ROLE R_CASH", "GRANT R_CASH TO CASHIER WITH ADMIN OPTION", "GRANT EXECUTE ON PROCEDURE P1 TO PROCEDURE P2",
    "GRANT EXECUTE ON PROCEDURE P1 TO CASHIER", "GRANT SELECT ON A TO VIEW V1", "GRANT INSERT ON B TO TRIGGER T_A", "GRANT SELECT ON V1 TO PUBLIC",
    "GRANT REFERENCES (ID) ON A TO CASHIER", "GRANT SELECT ON GONE TO CASHIER",
    "COMMENT ON TABLE A IS 'table a'",
    "INSERT INTO A (ID, N, U, C) VALUES (1, 'one', 1, 6)", "INSERT INTO A (ID, N, U, C) VALUES (2, 'two', 2, 7)",
    "INSERT INTO B VALUES (1, 1, 2)", "INSERT INTO NOKEY VALUES ('a', 'b')", "INSERT INTO NOKEY VALUES ('c', 'd')",
    "DROP TABLE GONE",
    "ALTER TABLE NOKEY ADD LATER INTEGER DEFAULT 3 NOT NULL", "ALTER TABLE B ADD D2 D_NAME", "ALTER TABLE NOKEY ALTER LATER TO LATER2",
    "ALTER TABLE NOKEY DROP T", "INSERT INTO NOKEY VALUES ('e', 9)",
];

fn rich(dialect: u8, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let path = path.to_str().unwrap();
    let run = |db: Db, statements: &[&str]| {
        for sql in statements {
            db.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        db.close().unwrap();
    };
    run(create(&engine().1, path, "SYSDBA", 4096, dialect).unwrap(), RICH);
    // 另一个用户的表和过程。
    let bob = AttachOpts { user: "BOB", ..SYSDBA };
    let own = [
        "CREATE TABLE BOBS (ID INTEGER NOT NULL PRIMARY KEY, V INTEGER DEFAULT 1)",
        "GRANT SELECT ON BOBS TO ALICE",
        "CREATE PROCEDURE BP AS BEGIN END",
        "GRANT EXECUTE ON PROCEDURE BP TO ALICE",
    ];
    run(attach(&engine().1, path, &bob).unwrap(), &own);
}

fn make(kind: &str, dir: &Path) {
    match kind {
        "rich1" => return rich(1, dir),
        "rich3" => return rich(3, dir),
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
        // 记录的旧版本指向它自己:引擎读到这里会一直循环。
        "loop" => {
            let db = open(text);
            let id = tables(&db).into_iter().find(|t| t.name == "ORDERS").unwrap().id;
            db.close().unwrap();
            let raw = Raw::read(&path);
            let page = raw.middle_data_page(id);
            let start = raw.record_data(page, raw.records_on(page, id)[0]).start - 13;
            let line = (0..usize::from(raw.word(page, 22)))
                .find(|i| usize::from(raw.word(page, 24 + 4 * i)) == start)
                .unwrap() as u16;
            let mut content = raw.page(page).to_vec();
            content[start..start + 4].copy_from_slice(&0x00ff_ffffu32.to_le_bytes());
            content[start + 4..start + 8].copy_from_slice(&page.to_le_bytes());
            content[start + 8..start + 10].copy_from_slice(&line.to_le_bytes());
            return put(&path, &raw, page, &content);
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
    for left in ["engine.fdb", "work.fdb", "level1.fbk", "level2.fbk"] {
        assert!(!files.iter().any(|p| p.join(left).exists()), "留下了 {left}");
    }
    let lost = backup.map(|_| {
        let rows = child("compare", &dir.0);
        rows.lines()
            .filter(|l| l.contains("ROWS "))
            .map(|l| l.rsplit(' ').next().unwrap().parse::<usize>().unwrap())
            .sum()
    });
    println!("丢失或改变的行: {lost:?}");
    Run { code, text, lost, log, elapsed }
}

fn case(kind: &str, status: &str, mentions: &[&str]) -> Run {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new(&format!("flow-{kind}"));
    child(kind, &dir.0);
    let shadow = fs::read(dir.0.join("DATA.SHD")).ok();
    let run = repair(&dir, if kind == "shadow_moved" { "MOVED.FDB" } else { "DATA.FDB" });
    assert!(fs::read(dir.0.join("DATA.SHD")).ok() == shadow, "影子文件被改动");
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
    assert!((1..60).contains(&lost), "{lost}");
    assert_eq!(case("row_bad", "Partial", &["表 ORDERS:原有 2000 条,修复后 1999 条,少 1 条"]).lost, Some(1));
}

#[test]
fn truncated_file_keeps_the_rest() {
    let lost = case("truncated", "Partial", &["表 ORDERS", "表 Order Line"]).lost.unwrap();
    assert!((1..2500).contains(&lost), "{lost}");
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
    for kind in ["pointer", "tip", "system"] {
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
    let run = case("loop", "Partial", &["表 ORDERS"]);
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
