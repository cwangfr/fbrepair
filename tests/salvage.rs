//! 逐表抢救(级别 3):跳过级别 1、2,直接抢救,与损坏前的数据比较。
//!
//! 本进程不加载引擎:造样本和比较都在子进程中进行。
#![cfg(windows)]

mod common;

use std::{
    collections::BTreeMap,
    env, fs,
    path::Path,
    process::Command,
    sync::{Mutex, PoisonError},
};

use common::{
    corrupt::{endless_loop, inflict, Damage, Raw},
    engine,
    fixture::{build, rich, tables, FixtureOpts},
    open, Dir,
};
use fbrepair::fb::db::{create, Db, Value};
use Value::{Bytes, Int, Null};

// ---- 子进程 ----

/// 不是测试:由 `child` 启动。
#[test]
#[ignore]
fn child_process() {
    let Ok(job) = env::var("FBREPAIR_CHILD") else { return };
    let (kind, dir) = job.split_once('|').unwrap();
    let dir = Path::new(dir);
    if kind == "compare" { compare(dir) } else { make(kind, dir) }
}

/// 逐表比较损坏前的 good.fdb 和修复后的 DATA.FDB,并核对生成器、触发器和 BLOB 的类型。
fn compare(dir: &Path) {
    // 比较用的查询以方言 3 书写。
    if open(&dir.join("good.fdb").to_string_lossy()).dialect().unwrap() == 3 {
        set_dialect_3(&dir.join("DATA.FDB"), true);
    }
    let open_3 = |name: &str| open(&dir.join(name).to_string_lossy()).use_dialect_3();
    let (good, new) = (open_3("good.fdb"), open_3("DATA.FDB"));
    let new_tables = tables(&new);
    for t in tables(&good) {
        let old_rows = t.read(&good).unwrap();
        let new_rows = new_tables.iter().find(|n| n.name == t.name).expect("少了一张表").read(&new).unwrap();
        let count = new_rows.len();
        let mut rest = BTreeMap::new();
        for (key, hash) in new_rows {
            rest.entry(hash).or_insert_with(Vec::new).push(key);
        }
        let lost = old_rows.iter().filter(|(_, hash)| rest.get_mut(hash).and_then(Vec::pop).is_none());
        let lost: Vec<i64> = lost.map(|r| r.0).collect();
        // 内容变了的行仍在,只是与原来不同;多出来的行也算在这里。
        let extra: Vec<i64> = rest.into_values().flatten().collect();
        println!("TABLE {}|{}|{count}|{lost:?}|{extra:?}", t.name, old_rows.len());
        let blobs = |db: &Db, t: &common::fixture::Table| -> Vec<_> {
            let tx = db.begin().unwrap();
            let ids: Vec<i64> = t.read_raw(db).unwrap().iter().flat_map(|r| t.blob_ids(r)).collect();
            let mut shapes: Vec<_> = ids.iter().map(|&id| tx.blob_shape(id).unwrap()).collect();
            shapes.sort();
            shapes
        };
        if lost.is_empty() && t.has_blobs() {
            assert!(blobs(&good, &t) == blobs(&new, new_tables.iter().find(|n| n.name == t.name).unwrap()), "BLOB 的分段不同");
        }
    }
    for (label, sql) in [
        ("GENERATOR", "SELECT TRIM(RDB$GENERATOR_NAME) FROM RDB$GENERATORS WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 ORDER BY 1"),
        ("TRIGGER", "SELECT TRIM(RDB$TRIGGER_NAME) || ' ' || COALESCE(RDB$TRIGGER_INACTIVE, 0) FROM RDB$TRIGGERS \
                     WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 ORDER BY 1"),
        ("LEFTOVER", "SELECT TRIM(RDB$RELATION_NAME) FROM RDB$RELATIONS WHERE RDB$RELATION_NAME STARTING WITH 'FBREPAIR'"),
        ("OWNER", "SELECT TRIM(RDB$OWNER_NAME) FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'RDB$DATABASE'"),
    ] {
        let list = |db: &Db| -> Vec<String> {
            let rows = db.query(sql, &[]).unwrap();
            let names = rows.into_iter().map(|mut r| match r.remove(0) {
                Bytes(b) => String::from_utf8(b).unwrap(),
                other => panic!("{other:?}"),
            });
            names
                .map(|n| match label {
                    "GENERATOR" => format!("{n} = {:?}", db.query(&format!("SELECT GEN_ID(\"{n}\", 0) FROM RDB$DATABASE"), &[]).unwrap()[0][0]),
                    _ => n,
                })
                .collect()
        };
        println!("{label} {}|{}", list(&good).join(","), list(&new).join(","));
    }
}

/// 改写文件头中的方言,与 `gfix -sql_dialect` 的效果相同。
fn set_dialect_3(path: &Path, on: bool) {
    let mut bytes = fs::read(path).unwrap();
    bytes[43] = bytes[43] & !1 | u8::from(on);
    fs::write(path, bytes).unwrap();
}

fn run(db: &Db, statements: &[&str]) {
    for sql in statements {
        db.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn new_db(dir: &Path, dialect: u8, statements: &[&str]) -> Db<'static> {
    let db = create(&engine().1, dir.join("DATA.FDB").to_str().unwrap(), "SYSDBA", 4096, dialect).unwrap();
    run(&db, statements);
    db
}

const GBK: &[u8] = b"\xca\xd5\xd2\xf8\xcf\xb5\xcd\xb3";

fn text_types(dir: &Path) {
    let db = new_db(dir, 3, &[
        "CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY, W VARCHAR(20) CHARACTER SET WIN1252, N VARCHAR(40), \
         U VARCHAR(20) CHARACTER SET UTF8, UC CHAR(10) CHARACTER SET UTF8, O CHAR(6) CHARACTER SET OCTETS, \
         NC CHAR(12), UB BLOB SUB_TYPE TEXT CHARACTER SET UTF8, NB BLOB SUB_TYPE TEXT)",
        "CREATE TABLE V (ID INTEGER NOT NULL PRIMARY KEY, S SMALLINT, B BIGINT, N18 NUMERIC(18,4), N9 NUMERIC(9,2), \
         N4 DECIMAL(4,1), F FLOAT, D DOUBLE PRECISION, DA DATE, TI TIME, TS TIMESTAMP)",
        "CREATE TABLE \"a \"\"b\" (\"Select\" INTEGER, \"x y\" VARCHAR(5))",
        "INSERT INTO \"a \"\"b\" VALUES (1, 'x')",
        "CREATE GENERATOR \"Gen 1\"", "SET GENERATOR \"Gen 1\" TO 5000000000",
    ]);
    let utf8 = "\u{6536}\u{94f6}\u{e9}".as_bytes();
    let insert = "INSERT INTO T VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";
    let text = |b: &[u8]| Bytes(b.to_vec());
    let row = [Int(1), text(b"Ren\xe9 \x80"), text(GBK), text(utf8), text(utf8), text(b"\0\x01\xff\0\x20\0"), text(GBK), text(utf8), text(GBK)];
    db.query(insert, &row).unwrap();
    db.query(insert, &[Int(2), text(b""), text(b" x "), text(b""), text(b"0123456789"), text(b"\xff"), text(b""), text(b""), text(b"")]).unwrap();
    db.query(insert, &[Int(3), Null, Null, Null, Null, Null, Null, Null, Null]).unwrap();
    run(&db, &[
        "INSERT INTO V VALUES (1, -32768, -9223372036854775807, 922337203685477.5807, -1234567.89, 99.9, 1.1, 1e300, \
         '0001-01-01', '23:59:59.9999', '9999-12-31 23:59:59.9999')",
        "INSERT INTO V VALUES (2, 32767, 9007199254740993, -0.0001, 0.01, -0.1, -0.0, 0.1, '1858-11-16', '00:00', '1858-11-16 12:00')",
        "INSERT INTO V (ID) VALUES (3)",
    ]);
    db.close().unwrap();
}

fn blobs(dir: &Path) {
    let db = new_db(dir, 3, &["CREATE TABLE B (ID INTEGER NOT NULL PRIMARY KEY, B BLOB SUB_TYPE 0, C BLOB SUB_TYPE -7)"]);
    let big: Vec<u8> = (0..65535u32 * 3).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
    let pieces: Vec<&[u8]> = big.chunks(65535).collect();
    let odd: Vec<&[u8]> = vec![b"a", b"", &big[..40000], b"bc", &big[7..5000]];
    let tx = db.begin().unwrap();
    for (id, (segments, stream)) in [(&pieces, false), (&pieces, true), (&odd, false), (&odd, true), (&vec![], false), (&vec![], true)]
        .into_iter()
        .enumerate()
    {
        let column = if id % 2 == 0 { "B" } else { "C" };
        tx.insert_blob(&format!("INSERT INTO B (ID, {column}) VALUES ({id}, ?)"), segments, stream).unwrap();
    }
    tx.query("INSERT INTO B (ID) VALUES (100)", &[]).unwrap();
    tx.commit().unwrap();
    db.close().unwrap();
}

/// 有几行不符合后来加上的规则。两个文本列的字符集不同,所以无论系统是哪个代码页,都能看出有没有按字符集解释。
fn invalid(dir: &Path) {
    let db = new_db(dir, 3, &[
        "CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(20) CHARACTER SET WIN1252, PRICE NUMERIC(9,2), \
         DAY_ DATE, NOTE BLOB SUB_TYPE TEXT CHARACTER SET WIN1251, PIC BLOB SUB_TYPE 0)",
        "INSERT INTO T VALUES (1, 'ok', 1, '2020-02-29', 'n', NULL)",
        "INSERT INTO T VALUES (2, 'a\"b,c', -12.05, '2020-02-29', 'long; note', 'xy')",
        "INSERT INTO T VALUES (4, 'ok2', 0, NULL, NULL, NULL)",
    ]);
    db.query("INSERT INTO T VALUES (3, NULL, 5, NULL, ?, NULL)", &[Bytes(b"\xd7\xe5\xea".to_vec())]).unwrap();
    db.query("INSERT INTO T VALUES (5, ?, -1, NULL, NULL, NULL)", &[Bytes(b"Ren\xe9e".to_vec())]).unwrap();
    run(&db, &[
        "UPDATE RDB$RELATION_FIELDS SET RDB$NULL_FLAG = 1 WHERE RDB$RELATION_NAME = 'T' AND RDB$FIELD_NAME = 'NAME'",
        "ALTER TABLE T ADD CONSTRAINT CK CHECK (PRICE >= 0)",
    ]);
    db.close().unwrap();
}

fn make(kind: &str, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let copy_good = || fs::copy(&path, dir.join("good.fdb")).unwrap();
    match kind {
        "rich1" => rich(1, dir),
        "rich3" => rich(3, dir),
        "text" | "mixed" => text_types(dir),
        "blobs" => blobs(dir),
        "invalid" => invalid(dir),
        // 比引擎的缓存大得多:崩溃时没有提交的内容有一部分已经写进文件。
        "big_blobs" => {
            let db = new_db(dir, 3, &["CREATE TABLE B (ID INTEGER NOT NULL PRIMARY KEY, B BLOB SUB_TYPE 0)"]);
            let content: Vec<u8> = (0..100_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
            let pieces: Vec<&[u8]> = content.chunks(30_000).collect();
            let tx = db.begin().unwrap();
            for id in 0..300 {
                tx.insert_blob(&format!("INSERT INTO B VALUES ({id}, ?)"), &pieces, id % 2 == 0).unwrap();
            }
            tx.commit().unwrap();
            db.close().unwrap();
        }
        "required_blob" => {
            let db = new_db(dir, 3, &["CREATE TABLE R (ID INTEGER NOT NULL PRIMARY KEY, B BLOB SUB_TYPE TEXT NOT NULL)"]);
            run(&db, &["INSERT INTO R VALUES (1, 'a')", "INSERT INTO R VALUES (2, 'b')", "INSERT INTO R VALUES (3, 'c')"]);
            db.close().unwrap();
        }
        // 删除的表留下许多页,超出第一份空闲页清单的范围。
        "dropped" => {
            let db = new_db(dir, 3, &["CREATE TABLE GONE (ID INTEGER, S VARCHAR(4000))", "CREATE TABLE T (ID INTEGER)",
                "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < 40000) DO BEGIN \
                 INSERT INTO GONE VALUES (:I, LPAD('', 4000, 'abcdefg')); I = I + 1; END END"]);
            db.close().unwrap();
            let db = open(path.to_str().unwrap());
            run(&db, &["DROP TABLE GONE", "INSERT INTO T VALUES (1)"]);
            db.close().unwrap();
            // 第二份在它所管范围的前一页,与 census 中的算法相同。
            assert_eq!(Raw::read(&path).of_type(2), [1, (4096 - 20) * 8 - 1]);
        }
        // 编号、普通内容,以及一些不符合后来加上的规则的行。
        "mixed_rows" => {
            let db = new_db(dir, 3, &["CREATE TABLE M (ID INTEGER, V INTEGER, B BLOB SUB_TYPE TEXT)", "CREATE TABLE N (ID INTEGER)",
                "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < 3500) DO BEGIN \
                 INSERT INTO M VALUES (:I, MOD(:I, 50), 'note ' || :I); INSERT INTO N VALUES (:I); I = I + 1; END END",
                "ALTER TABLE M ADD CONSTRAINT CK CHECK (V <> 7)"]);
            db.close().unwrap();
        }
        "arrays" => {
            let db = new_db(dir, 3, &[
                "CREATE TABLE A (ID INTEGER NOT NULL PRIMARY KEY, ARR INTEGER [1:3])",
                "CREATE TABLE NOARR (ID INTEGER NOT NULL PRIMARY KEY, ARR INTEGER [1:3])",
                "INSERT INTO A (ID) VALUES (1)", "INSERT INTO NOARR (ID) VALUES (1)",
            ]);
            let tx = db.begin().unwrap();
            tx.insert_array("INSERT INTO A (ID, ARR) VALUES (2, ?)", "A", "ARR", &mut [7, 8, 9]).unwrap();
            tx.commit().unwrap();
            db.close().unwrap();
        }
        _ => {
            let dialect = if kind == "dialect1" { 1 } else { 3 };
            let rows = if kind == "large" { 200_000 } else { 2000 };
            drop(build(dir, FixtureOpts { rows, owner: "APPUSER".into(), dialect, ..Default::default() }));
            let db = open(path.to_str().unwrap());
            if dialect == 3 {
                run(&db, &[
                    "CREATE GENERATOR G_BIG", "SET GENERATOR G_BIG TO 5000000000",
                    "CREATE GENERATOR G_NEG", "SET GENERATOR G_NEG TO -5",
                    "CREATE TRIGGER T_OFF FOR CUSTOMERS INACTIVE BEFORE INSERT AS BEGIN NEW.CITY = 'x'; END",
                    "CREATE TRIGGER T_ON FOR CUSTOMERS BEFORE INSERT AS BEGIN NEW.CITY = 'y'; END",
                    "CREATE TRIGGER T_DB ON CONNECT AS BEGIN END",
                ]);
            }
            db.close().unwrap();
        }
    }
    copy_good();
    if kind == "mixed" {
        set_dialect_3(&path, false);
    }
    let show = |lost: common::corrupt::Lost| {
        let mut rows = lost.rows.unwrap();
        rows.sort();
        println!("LOST {rows:?}|{:?}", lost.blobs);
    };
    match kind {
        "page" => show(inflict(&path, "ORDERS", Damage::DataPageZeroed)),
        "row" => show(inflict(&path, "ORDERS", Damage::DataPageRowBad)),
        "loop" => endless_loop(&path, "ORDERS"),
        "generator_page" => {
            let raw = Raw::read(&path);
            let pages = raw.of_type(9);
            assert_eq!(pages.len(), 1);
            let mut bytes = fs::read(&path).unwrap();
            let at = pages[0] as usize * raw.page_size;
            bytes[at..at + raw.page_size].fill(0);
            fs::write(&path, bytes).unwrap();
        }
        _ => {}
    }
}

fn child(job: &str, dir: &Path) -> String {
    let out = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child_process", "--nocapture"])
        .env("FBREPAIR_CHILD", format!("{job}|{}", dir.display()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success() && text.contains("1 passed"), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    text
}

// ---- 测试 ----

/// 工具只允许运行一个,所以各测试轮流进行。
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[derive(Debug)]
struct TableDiff {
    good: usize,
    new: usize,
    /// 原有、现在没有(或内容变了)的行。
    lost: Vec<i64>,
    /// 原来没有的行。
    extra: Vec<i64>,
}

struct Run {
    text: String,
    log: String,
    tables: BTreeMap<String, TableDiff>,
    facts: BTreeMap<String, (String, String)>,
    /// 造样本时的输出中,`LOST` 之后的部分。
    lost: Option<(Vec<i64>, Vec<i64>)>,
    csv: Option<String>,
}

impl Run {
    /// 除了 `but` 以外的表都与原来完全相同。
    fn intact_except(&self, but: &[&str]) {
        for (name, d) in &self.tables {
            let same = d.lost.is_empty() && d.extra.is_empty() && d.good == d.new;
            assert!(same || but.contains(&&name[..]), "{name}: {d:?}\n{}\n{}", self.text, self.log);
        }
        assert!(self.facts["LEFTOVER"].1.is_empty(), "留下了进度表");
        assert!(!self.text.contains("没有建成") && !self.text.contains("校验没有通过"), "{}\n{}", self.text, self.log);
        assert_eq!(self.facts["OWNER"].0, self.facts["OWNER"].1);
        assert_eq!(self.facts["TRIGGER"].0, self.facts["TRIGGER"].1);
    }

    fn mentions(&self, texts: &[&str]) {
        for text in texts {
            assert!(self.text.contains(text), "没有提到 {text}\n{}\n{}", self.text, self.log);
        }
    }
}

fn numbers(list: &str) -> Vec<i64> {
    let list = list.trim().trim_matches(|c| c == '[' || c == ']');
    list.split(", ").filter(|s| !s.is_empty()).map(|s| s.parse().unwrap()).collect()
}

fn cli(dir: &Dir, forced: bool, envs: &[(&str, &str)]) -> (i32, String) {
    // 在另一台机器上运行时,由环境变量指出程序的位置。
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    let mut command = Command::new(exe);
    command.args(["repair", &dir.file("DATA.FDB"), "--apply"]).env("FBREPAIR_SPIN_SECS", "4").envs(envs.iter().copied());
    if forced {
        command.env("FBREPAIR_FORCE_SALVAGE", "1");
    }
    let out = command.output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap(), text)
}

fn salvage(kind: &str, envs: &[(&str, &str)]) -> Run {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new(&format!("salvage-{kind}"));
    let made = child(kind, &dir.0);
    let before = fs::read(dir.0.join("DATA.FDB")).unwrap();
    // 这两种样本,前两级本来就做不成。
    let (code, text) = cli(&dir, !["invalid", "generator_page"].contains(&kind), envs);
    println!("######## {kind} {envs:?}: 退出码 {code}\n{text}");
    let files: Vec<_> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().path()).collect();
    let log = files.iter().find_map(|p| fs::read_to_string(p.join("log.txt")).ok()).unwrap_or_default();
    // 抢救的结果绝不能说成完好或已修复。
    assert!(code == 1 && text.contains("Partial"), "{text}\n{log}");
    let backup = files.iter().find(|p| p.to_str().unwrap().contains(".original-")).unwrap();
    assert!(fs::read(backup).unwrap() == before, "原库被改动");
    for left in ["engine.fdb", "work.fdb", "level3.idx", "level3.fbk", "level3.fdb"] {
        assert!(!files.iter().any(|p| p.join(left).exists()), "留下了 {left}");
    }
    let csv = files.iter().find_map(|p| fs::read_to_string(p.join("rejected.csv")).ok());
    assert_eq!(csv.is_some(), text.contains("rejected.csv"), "{text}");
    let (mut tables, mut facts) = (BTreeMap::new(), BTreeMap::new());
    let compared = child("compare", &dir.0);
    for line in compared.lines() {
        if let Some(t) = line.split_once("TABLE ").map(|l| l.1.split('|').collect::<Vec<_>>()) {
            let diff = TableDiff { good: t[1].parse().unwrap(), new: t[2].parse().unwrap(), lost: numbers(t[3]), extra: numbers(t[4]) };
            println!("{} {diff:?}", t[0]);
            tables.insert(t[0].to_owned(), diff);
        }
        for label in ["GENERATOR", "TRIGGER", "LEFTOVER", "OWNER"] {
            if let Some((good, new)) = line.strip_prefix(label).and_then(|l| l.trim().split_once('|')) {
                facts.insert(label.to_owned(), (good.to_owned(), new.to_owned()));
            }
        }
    }
    let lost = made.lines().find_map(|l| l.split_once("LOST ")).map(|(_, l)| {
        let (rows, blobs) = l.split_once('|').unwrap();
        (numbers(rows), numbers(blobs))
    });
    Run { text, log, tables, facts, lost, csv }
}

#[test]
fn healthy_db_copies_everything() {
    let run = salvage("healthy", &[]);
    assert_eq!(run.tables.len(), 5);
    run.intact_except(&[]);
    assert_eq!(run.facts["GENERATOR"].0, run.facts["GENERATOR"].1);
    assert!(!run.text.contains("没有恢复出来") && !run.text.contains("无法核对"), "{}", run.text);
    // 每 2 秒报告一次,小库也至少报告一次。
    run.mentions(&["正在抢救表 ORDERS(第 3 张,共 5 张)", "没有发现读不出来"]);
}

#[test]
fn bad_page_loses_only_its_rows() {
    let run = salvage("page", &[]);
    run.intact_except(&["ORDERS"]);
    let (rows, blobs) = run.lost.clone().unwrap();
    assert!(!rows.is_empty() && !blobs.is_empty());
    let orders = &run.tables["ORDERS"];
    let mut changed = [&rows[..], &blobs[..]].concat();
    changed.sort();
    let mut lost = orders.lost.clone();
    lost.sort();
    // 只丢了 BLOB 的行仍在,只是这个字段为空。
    assert_eq!((lost, &orders.extra), (changed, &blobs));
    assert_eq!(orders.new, orders.good - rows.len());
    run.mentions(&["表 ORDERS:有 1 处长文本或图片读不出来"]);
}

#[test]
fn bugcheck_resumes_after_record() {
    let run = salvage("row", &[]);
    run.intact_except(&["ORDERS"]);
    assert_eq!(run.tables["ORDERS"].lost, run.lost.clone().unwrap().0);
    assert!(run.tables["ORDERS"].extra.is_empty());
    run.mentions(&["表 ORDERS:有 1 条记录读不出来"]);

    let run = salvage("healthy", &[("FBREPAIR_SALVAGE_CRASH", "read|ORDERS|1500")]);
    run.intact_except(&["ORDERS"]);
    assert_eq!(run.tables["ORDERS"].lost.len(), 1);
    assert!(run.tables["ORDERS"].extra.is_empty());
    run.mentions(&["表 ORDERS:有 1 条记录读不出来"]);
}

/// 坏记录太多时先整页跳过,再放弃这张表;没有读的全部计入,其他表不受影响。
#[test]
fn hopeless_table_is_given_up() {
    let envs = [("FBREPAIR_SALVAGE_CRASH", "from|ORDERS|1000"), ("FBREPAIR_CRASHES_BEFORE_PAGES", "4")];
    let run = salvage("healthy", &envs);
    run.intact_except(&["ORDERS"]);
    let orders = &run.tables["ORDERS"];
    assert_eq!((orders.new, orders.lost.len(), orders.extra.len()), (999, 1001, 0));
    run.mentions(&["表 ORDERS:有 1001 条记录读不出来;损坏太重"]);
}

#[test]
fn endless_loop_is_skipped() {
    let run = salvage("loop", &[]);
    run.intact_except(&["ORDERS"]);
    assert_eq!((run.tables["ORDERS"].lost.len(), run.tables["ORDERS"].extra.len()), (1, 0));
    assert!(run.log.contains("引擎停住"), "{}", run.log);
    // 这条记录的事务编号也是乱的。
    run.mentions(&["表 ORDERS:有 1 条记录读不出来,也无法判断是否保存过"]);
    assert!(!run.text.contains("没有发现读不出来"), "{}", run.text);
}

/// 各种字符集、数值和日期的边界值逐字节不变。
#[test]
fn accents_and_chinese_bytes_survive() {
    let run = salvage("text", &[]);
    run.intact_except(&[]);
    assert_eq!(run.tables["T"].new, 3);
    // 从方言 3 改成方言 1 的库:其中有方言 1 的语句无法使用的类型和名字。
    let run = salvage("mixed", &[]);
    run.intact_except(&[]);
    assert_eq!(run.facts["GENERATOR"].0, run.facts["GENERATOR"].1);
    assert!(!run.text.contains("无法核对") && !run.text.contains("无法统计"), "{}", run.text);
}

#[test]
fn dialect1_and_quoted_names() {
    let run = salvage("dialect1", &[]);
    run.intact_except(&[]);
    assert_eq!(run.tables["ORDER_LINE"].new, 1000);
    assert_eq!(run.facts["GENERATOR"].0, run.facts["GENERATOR"].1);
    // 方言 3 的 "Order Line"。
    assert_eq!(salvage("healthy", &[]).tables["Order Line"].new, 1000);
}

/// 真实数据库中的各种定义都能带过来,包括停用的索引和触发器、权限、临时表。
#[test]
fn rich_databases_keep_every_object() {
    for kind in ["rich3", "rich1"] {
        let run = salvage(kind, &[]);
        run.intact_except(&[]);
        assert!(!run.text.contains("没有恢复出来") && !run.text.contains("无法核对"), "{}", run.text);
    }
}

/// 内容由行哈希比较,分段和类型由 `compare` 比较。
#[test]
fn blobs_keep_content_and_type() {
    let run = salvage("blobs", &[]);
    run.intact_except(&[]);
    assert_eq!(run.tables["B"].new, 7);
}

/// 读 BLOB 使引擎崩溃时,保留这一行,只把 BLOB 留空。
#[test]
fn row_is_kept_when_its_blob_crashes_the_engine() {
    let run = salvage("blobs", &[("FBREPAIR_SALVAGE_CRASH", "blob|B|2")]);
    assert_eq!((&run.tables["B"].lost[..], &run.tables["B"].extra[..], run.tables["B"].new), (&[1][..], &[1][..], 7));
    run.mentions(&["表 B:有 1 处长文本或图片读不出来"]);
    // 不允许为空的列:这一行进不了新库,另存。
    let run = salvage("required_blob", &[("FBREPAIR_SALVAGE_CRASH", "blob|R|2")]);
    assert_eq!((&run.tables["R"].lost[..], run.tables["R"].new), (&[2][..], 2));
    run.mentions(&["表 R:有 1 条记录不符合表的规则"]);
    assert!(run.csv.as_ref().unwrap().contains(",2,(读不出来)"), "{:?}", run.csv);
}

#[test]
fn invalid_rows_go_to_csv() {
    let run = salvage("invalid", &[]);
    run.intact_except(&["T"]);
    let mut lost = run.tables["T"].lost.clone();
    lost.sort();
    assert_eq!((lost, run.tables["T"].new), (vec![2, 3, 5], 2));
    run.mentions(&["表 T:有 3 条记录不符合表的规则", "rejected.csv"]);
    let csv = run.csv.as_ref().unwrap();
    println!("{csv}");
    assert!(csv.starts_with('\u{feff}'));
    let rows: Vec<csv::StringRecord> = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(csv.trim_start_matches('\u{feff}').as_bytes())
        .records()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    let cells = |i: usize| rows[i].iter().enumerate().filter(|(n, _)| *n != 1).map(|c| c.1).collect::<Vec<_>>();
    assert_eq!(cells(0), ["表", "ID", "NAME", "PRICE", "DAY_", "NOTE", "PIC"]);
    assert_eq!(cells(1), ["T", "2", "a\"b,c", "-12.05", "2020-02-29", "long; note", "0x7879"]);
    assert_eq!(cells(2), ["T", "3", "NULL", "5.00", "NULL", "\u{427}\u{435}\u{43a}", "NULL"]);
    assert_eq!(&cells(3)[..4], ["T", "5", "Ren\u{e9}e", "-1.00"]);
}

#[test]
fn generators_and_triggers_restored() {
    let run = salvage("healthy", &[]);
    run.intact_except(&[]);
    assert_eq!(run.facts["GENERATOR"].0, "GEN_ORDERS = Int(2000),G_BIG = Int(5000000000),G_NEG = Int(-5)");
    assert_eq!(run.facts["GENERATOR"].1, run.facts["GENERATOR"].0);
    assert!(run.facts["TRIGGER"].1.contains("T_OFF 1,T_ON 0"), "{:?}", run.facts["TRIGGER"]);
    // 触发器在复制时如果执行了,这里会多出 2000 行。
    assert_eq!(run.tables["AUDIT_LOG"].new, 300);
}

/// 生成器的当前值读不出来时按主键推算;推算不了的要说明。
#[test]
fn unreadable_generators_are_guessed() {
    let run = salvage("generator_page", &[]);
    run.intact_except(&[]);
    assert!(run.facts["GENERATOR"].1.starts_with("GEN_ORDERS = Int(2000),"), "{:?}", run.facts["GENERATOR"]);
    run.mentions(&["按表中最大的编号推算", "GEN_ORDERS", "无法推算", "G_BIG、G_NEG"]);
}

#[test]
fn duplicate_rows_never_created() {
    for crash in ["commit|AUDIT_LOG|300", "read|AUDIT_LOG|150"] {
        let run = salvage("healthy", &[("FBREPAIR_SALVAGE_CRASH", crash)]);
        run.intact_except(&["AUDIT_LOG"]);
        assert!(run.log.contains("引擎崩溃"), "没有崩溃过\n{}", run.log);
        let log = &run.tables["AUDIT_LOG"];
        assert!(log.extra.is_empty(), "{log:?}");
        assert_eq!(log.lost.len(), usize::from(crash.starts_with("read")), "{log:?}");
    }
}

/// 在各种时机随机崩溃:没有重复,没有漏报,另存的行也不重复。
#[test]
fn random_crashes_never_repeat_or_hide_rows() {
    let (mut one_by_one, mut bulk) = (0, 0);
    for seed in 1..=3 {
        let runs = env::temp_dir().join(format!("fbrepair-runs-{seed}"));
        let _ = fs::remove_file(&runs);
        let run = salvage("mixed_rows", &[("FBREPAIR_SALVAGE_CRASH", &format!("random|{seed}")), ("FBREPAIR_SALVAGE_RUNS", runs.to_str().unwrap())]);
        fs::remove_file(&runs).unwrap();
        let crashes: Vec<_> = run.log.lines().filter_map(|l| l.strip_prefix("假装崩溃: ")).collect();
        println!("{seed}: {crashes:?}");
        assert!(!crashes.is_empty());
        bulk += crashes.iter().filter(|c| c.starts_with("bulk")).count();
        one_by_one += crashes.iter().filter(|c| c.starts_with("s") || c.starts_with("committed")).count();
        let number = |table: &str, field: &str| -> usize {
            let line = run.log.lines().find(|l| l.contains(&format!("TableSalvage {{ table: \"{table}\""))).unwrap();
            line.split_once(&format!(" {field}: ")).unwrap().1.split([',', ' ']).next().unwrap().parse().unwrap()
        };
        for table in ["M", "N"] {
            let d = &run.tables[table];
            let (unreadable, rejected, blobs) = (number(table, "unreadable"), number(table, "rejected"), number(table, "incomplete"));
            assert_eq!(d.extra.len(), blobs, "{table} 有重复的行 {d:?}");
            assert_eq!(d.lost.len(), unreadable + rejected + blobs, "{table} 有没有说明的行 {d:?}\n{}", run.text);
            assert_eq!((d.new, number(table, "absent"), number(table, "hidden")), (number(table, "copied"), 0, 0));
            assert!(unreadable + blobs < 5, "{table} 丢得太多 {d:?}");
        }
        let csv = run.csv.as_ref().unwrap();
        let mut ids: Vec<_> = csv.lines().skip(1).map(|l| l.rsplit(',').nth(2).unwrap().to_owned()).collect();
        assert_eq!(ids.len(), number("M", "rejected"));
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), number("M", "rejected"), "另存的行有重复");
    }
    assert!(bulk > 0 && one_by_one > 0, "{bulk} {one_by_one}");
}

/// 删除了的表留下的页写进日志。它们的指针页也已释放,`RDB$PAGES` 中不再有,所以都算已释放。
#[test]
fn pages_of_dropped_tables_are_logged() {
    let run = salvage("dropped", &[]);
    run.intact_except(&[]);
    let line = run.log.lines().find(|l| l.contains("的表不在清单中")).unwrap_or_else(|| panic!("{}", run.log));
    println!("{line}");
    let numbers: Vec<usize> = line.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
    assert!(numbers[1] > 33_000 && numbers[2] > 900, "{line}");
}

/// 全部复制完之后,断开损坏的原库时崩溃:结果不能作废。
#[test]
fn crash_while_disconnecting_keeps_the_result() {
    let run = salvage("healthy", &[("FBREPAIR_SALVAGE_CRASH", "disconnect||0")]);
    run.intact_except(&[]);
    assert!(run.log.contains("引擎崩溃"), "没有崩溃过\n{}", run.log);
}

#[test]
fn crash_leaves_no_damage_in_the_new_database() {
    let run = salvage("big_blobs", &[("FBREPAIR_SALVAGE_CRASH", "read|B|250")]);
    assert_eq!((run.tables["B"].lost.len(), run.tables["B"].extra.len()), (1, 0));
    assert!(!run.text.contains("校验没有通过"), "{}\n{}", run.text, run.log);
}

/// 数组无法复制,留空并说明;没有数组内容的表不提。
#[test]
fn lost_arrays_are_reported() {
    let run = salvage("arrays", &[]);
    run.mentions(&["表 A:有 1 条记录的数组"]);
    assert!(!run.text.contains("表 NOARR:"), "{}", run.text);
}

/// 在级别 3 中取消,同样只剩原库。
#[test]
fn cancelling_leaves_nothing_behind() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = Dir::new("salvage-cancel");
    child("healthy", &dir.0);
    let files = || fs::read_dir(&dir.0).unwrap().count();
    let before = (files(), fs::read(dir.0.join("DATA.FDB")).unwrap());
    for step in ["取出表的结构", "正在抢救表 ORDERS"] {
        let (code, text) = cli(&dir, true, &[("FBREPAIR_CANCEL_AT", step)]);
        assert!(code == 2 && text.contains("已取消") && text.contains(step), "{step}\n{text}");
        assert!((files(), fs::read(dir.0.join("DATA.FDB")).unwrap()) == before, "{step}");
    }
}

/// 不是必须通过的测试:测量一张较大的表的速度。
#[test]
#[ignore = "只用于测速"]
fn throughput() {
    let run = salvage("large", &[]);
    run.intact_except(&[]);
    println!("{}", run.log);
}
