//! 关卡 B:损坏样本符合预期;能以 DB_KEY 逐条读取,坏页只损失它自己的行。
//!
//! 会触发引擎内部错误(bugcheck)的读取都在子进程中进行:出错之后,同一进程中的后续操作可能永远不返回。
#![cfg(windows)]

mod common;

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::{self, Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{
    corrupt::{inflict, Damage, Lost, Raw},
    engine,
    fixture::{big_note, build, tables, Fixture, FixtureOpts, RowHash, Table},
    open, Dir, SYSDBA,
};
use fbrepair::{
    fb::{
        consts::VERIFY_DIAGNOSE,
        db::{attach, AttachOpts, Db, ErrCounts, Value},
        Fb, FbError,
    },
    rawpage::db_key,
};
use Value::{Bytes, Int};

/// 抢救时的连接方式。
const READ: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: true, no_db_triggers: true };

fn attach_as(path: &Path, opts: &AttachOpts) -> Result<Db<'static>, FbError> {
    attach(&engine().1, path.to_str().unwrap(), opts)
}

fn verify(path: &Path) -> Result<ErrCounts, FbError> {
    attach_as(path, &AttachOpts { verify: Some(VERIFY_DIAGNOSE), ..SYSDBA })?.err_counts()
}

fn table(path: &Path, name: &str) -> Table {
    tables(&open(path.to_str().unwrap())).into_iter().find(|t| t.name == name).unwrap()
}

fn scalar(db: &Db, sql: &str) -> Value {
    db.query(sql, &[]).unwrap().remove(0).remove(0)
}

fn small() -> FixtureOpts {
    FixtureOpts { rows: 1000, ..Default::default() }
}

// ---- 样本 ----

#[test]
fn fixture_is_healthy_and_deterministic() {
    for (dialect, page_size) in [(3, 4096), (3, 8192), (1, 4096)] {
        let dir = Dir::new(&format!("healthy{dialect}-{page_size}"));
        let make = |name: &str| {
            let dir = dir.0.join(name);
            fs::create_dir(&dir).unwrap();
            build(&dir, FixtureOpts { dialect, page_size, ..Default::default() })
        };
        let (a, b) = (make("a"), make("b"));
        assert!(a.expected == b.expected, "两次生成的内容不同");
        let counts: Vec<_> = a.expected.iter().map(|(t, rows)| (t.as_str(), rows.len())).collect();
        let order_line = if dialect == 1 { "ORDER_LINE" } else { "Order Line" };
        assert_eq!(
            counts,
            [("AUDIT_LOG", 300), ("CUSTOMERS", 1000), ("ORDERS", 5000), (order_line, 2500), ("PRODUCTS", 500)]
        );
        assert_eq!(verify(&a.path).unwrap(), ErrCounts::default());

        let db = open(a.path.to_str().unwrap());
        assert_eq!(scalar(&db, "SELECT MON$PAGE_SIZE FROM MON$DATABASE"), Int(page_size.into()));
        assert_eq!(scalar(&db, "SELECT MON$SQL_DIALECT FROM MON$DATABASE"), Int(dialect.into()));
        // 重音是 WIN1252 的单个字节;大 BLOB 超过一页,内容完整。
        let Bytes(name) = scalar(&db, "SELECT NAME FROM CUSTOMERS WHERE ID = 1") else { panic!() };
        assert!(name.starts_with(b"Ren\xe9e Lef\xe8vre 1"), "{name:?}");
        assert_eq!(scalar(&db, "SELECT CODE FROM PRODUCTS ORDER BY CODE DESC"), Bytes(b"K0A4B9C9".to_vec()));
        let big = big_note(page_size);
        assert!(big.len() > page_size.into());
        let notes = db.query("SELECT NOTES FROM ORDERS WHERE NOTES IS NOT NULL", &[]).unwrap();
        let is_big = |row: &&Vec<Value>| matches!(row[0], Int(id) if db.read_blob(id).unwrap() == big);
        assert_eq!(notes.iter().filter(is_big).count(), 1);
        // 300 行只有 8 种内容。
        assert_eq!(scalar(&db, "SELECT COUNT(DISTINCT EVENT) FROM AUDIT_LOG"), Int(8));
        assert_eq!(scalar(&db, "SELECT GEN_ID(GEN_ORDERS, 0) FROM RDB$DATABASE"), Int(5000));
        // 触发器生成主键,并留下可以观察到的记录;视图、存储过程和 CHECK 可用。
        let insert = "INSERT INTO ORDERS (CUSTOMER_ID, PRODUCT_CODE, QTY, PRICE) VALUES (1000, 'K0A4B9C9', ";
        db.exec(&format!("{insert} 1, 1)")).unwrap();
        assert!(db.exec(&format!("{insert} 0, 1)")).is_err());
        assert_eq!(scalar(&db, "SELECT MAX(ID) FROM ORDER_VIEW"), Int(5001));
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM AUDIT_LOG"), Int(301));
        assert_eq!(scalar(&db, "SELECT N FROM ORDER_COUNT(1000)"), Int(1));
    }
}

#[test]
fn fixture_options() {
    let dir = Dir::new("options");
    let opts = FixtureOpts { owner: "APPUSER".into(), shadow: true, forced_writes: false, ..small() };
    let f = build(&dir.0, opts);
    let db = open(f.path.to_str().unwrap());
    let owner = "SELECT TRIM(RDB$OWNER_NAME) FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = ";
    for name in ["RDB$DATABASE", "ORDERS"] {
        assert_eq!(scalar(&db, &format!("{owner} '{name}'")), Bytes(b"APPUSER".to_vec()));
    }
    assert_eq!(scalar(&db, "SELECT MON$FORCED_WRITES FROM MON$DATABASE"), Int(0));
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM RDB$FILES WHERE RDB$SHADOW_NUMBER > 0"), Int(1));
    assert!(fs::metadata(f.path.with_extension("SHD")).unwrap().len() > 100_000);
    db.close().unwrap();

    let plain = dir.0.join("plain");
    fs::create_dir(&plain).unwrap();
    let f = build(&plain, small());
    let db = open(f.path.to_str().unwrap());
    assert_eq!(scalar(&db, "SELECT MON$FORCED_WRITES FROM MON$DATABASE"), Int(1));
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM RDB$FILES"), Int(0));
}

/// 建好样本,损坏一张表。
fn damaged(dir: &Dir, opts: FixtureOpts, table: &str, damage: Damage) -> (Fixture, Lost) {
    let f = build(&dir.0, opts);
    let lost = inflict(&f.path, table, damage);
    (f, lost)
}

#[test]
fn index_garbage_is_index_only() {
    for name in ["CUSTOMERS", "PRODUCTS", "ORDERS", "Order Line"] {
        let dir = Dir::new(&format!("index-{}", name.replace(' ', "")));
        let (f, lost) = damaged(&dir, small(), name, Damage::IndexGarbage);
        let counts = verify(&f.path).unwrap();
        assert!(counts.index_only(), "{name}: {counts:?}");
        // 数据完好,包括索引中缺少的那一行。
        assert_eq!(lost.rows, Some(vec![]));
        assert!(read_naturally(&f.path, name).unwrap() == f.expected[name], "{name}");
    }
}

#[test]
fn data_damage_is_not_index_only() {
    for damage in [Damage::DataPageZeroed, Damage::PointerPageZeroed, Damage::TipZeroed] {
        let dir = Dir::new(&format!("data-{damage:?}"));
        let (f, _) = damaged(&dir, small(), "ORDERS", damage);
        // 打不开也算通过:不会被误认为只有索引损坏。
        match verify(&f.path) {
            Ok(counts) => assert!(counts.total() > 0 && !counts.index_only(), "{damage:?}: {counts:?}"),
            // isc_db_corrupt:文件损坏。
            Err(e) => assert!(e.gds.contains(&335544335), "{damage:?}: {e:?}"),
        }
    }
}

/// 结构合法、内容错误的损坏:校验发现不了,只有被改的那一行与原来不同。
#[test]
fn key_damage_changes_one_row() {
    for (name, damage) in [("PRODUCTS", Damage::DuplicateKey), ("ORDERS", Damage::OrphanForeignKey)] {
        let dir = Dir::new(&format!("key-{damage:?}"));
        let (f, lost) = damaged(&dir, small(), name, damage);
        assert_eq!(verify(&f.path).unwrap(), ErrCounts::default(), "{damage:?}");
        let table = table(&f.path, name);
        let rows = table.read(&open(f.path.to_str().unwrap())).unwrap();
        assert_eq!(rows.len(), f.expected[name].len());
        let changed: Vec<_> = rows.iter().filter(|(key, hash)| f.expected[name].get(key) != Some(hash)).collect();
        assert_eq!(changed.len(), 1, "{damage:?}");
        let lost = lost.rows.unwrap()[0];
        let original = f.expected[name][&lost];
        assert!(rows.iter().all(|(_, hash)| *hash != original), "{damage:?}");
        let db = open(f.path.to_str().unwrap());
        if damage == Damage::DuplicateKey {
            // 该行的主键现在与另一行相同。
            assert_eq!(rows.iter().filter(|row| row.0 == changed[0].0).count(), 2);
        } else {
            let orphans = "SELECT ID FROM ORDERS O WHERE NOT EXISTS (SELECT 1 FROM PRODUCTS P WHERE P.CODE = O.PRODUCT_CODE)";
            assert_eq!(db.query(orphans, &[]).unwrap(), [[Int(lost)]]);
        }
    }
}

#[test]
fn file_level_damage_is_visible() {
    for damage in [Damage::HeaderZeroed, Damage::SystemTableZeroed, Damage::Truncated] {
        let dir = Dir::new(&format!("file-{damage:?}"));
        let (f, _) = damaged(&dir, small(), "ORDERS", damage);
        let result = verify(&f.path);
        println!("{damage:?}: {result:?}");
        match damage {
            Damage::Truncated => assert!(result.unwrap().page > 0),
            _ => assert!(result.is_err()),
        }
        if damage == Damage::SystemTableZeroed {
            // 能连接,但读不出这张表的定义。
            assert!(attach_as(&f.path, &READ).unwrap().query("SELECT ID FROM ORDERS", &[]).is_err());
        }
    }
    // 这个样本只制造,不交给引擎:引擎可能崩溃。
    let dir = Dir::new("file-IndexCrash");
    let f = build(&dir.0, small());
    let before = fs::read(&f.path).unwrap();
    let page = inflict(&f.path, "ORDERS", Damage::IndexCrash).pages[0] as usize * 4096;
    let after = fs::read(&f.path).unwrap();
    assert!(after[page + 34..page + 4096].iter().all(|&b| b == 0xA5));
    // 除此之外一个字节也没有变:造损坏时引擎只打开副本。
    assert!(after[..page + 34] == before[..page + 34] && after[page + 4096..] == before[page + 4096..]);
}

// ---- 以 DB_KEY 读取 ----

/// 以 DB_KEY 逐条读取的结果。
#[derive(Default)]
struct Reading {
    /// 记录号、主键(没有时为 `None`)、行哈希。
    rows: Vec<(u64, Option<i64>, RowHash)>,
    /// 行能读出,但它的 BLOB 读不出。
    blob_failed: Vec<i64>,
    /// 引擎说没有这一行。
    absent: Vec<u64>,
    failed: Vec<(u64, FbError)>,
}

/// 逐条读取 `records`,每次出错后重新连接。不能用于会触发 bugcheck 的损坏。
fn read_each(path: &Path, table: &Table, records: &[u64]) -> Reading {
    let mut out = Reading::default();
    let mut db = attach_as(path, &READ).unwrap();
    for &record in records {
        let error = match table.read_by_db_key(&db, db_key(table.id, record)) {
            Ok(None) => {
                out.absent.push(record);
                continue;
            }
            Ok(Some(row)) => match table.hash(&db, &row) {
                Ok(hash) => {
                    out.rows.push((record, table.key(&row), hash));
                    continue;
                }
                Err(e) => {
                    out.blob_failed.push(table.key(&row).unwrap());
                    e
                }
            },
            Err(e) => {
                out.failed.push((record, e.clone()));
                e
            }
        };
        assert!(!error.is_bugcheck(), "{error}");
        db.close().unwrap();
        db = attach_as(path, &READ).unwrap();
    }
    out
}

fn read_naturally(path: &Path, name: &str) -> Result<BTreeMap<i64, RowHash>, FbError> {
    let table = table(path, name);
    let rows = table.read(&attach_as(path, &READ)?)?;
    Ok(rows.into_iter().collect())
}

fn sorted(hashes: impl Iterator<Item = RowHash>) -> Vec<RowHash> {
    let mut hashes: Vec<_> = hashes.collect();
    hashes.sort_unstable();
    hashes
}

/// 每张表:按候选记录号逐条读出的行(可重复的集合)必须等于顺序读取整张表。
fn assert_db_key_equals_scan(f: &Fixture, label: &str) {
    let raw = Raw::read(&f.path);
    let db = attach_as(&f.path, &READ).unwrap();
    let all = tables(&db);
    assert_eq!(all.len(), 5);
    for table in &all {
        let records = raw.records(table.id);
        let natural = table.read(&db).unwrap();
        let reading = read_each(&f.path, table, &records);
        println!(
            "{label} {}: 顺序 {} 行,候选 {},读出 {},没有行 {}",
            table.name,
            natural.len(),
            records.len(),
            reading.rows.len(),
            reading.absent.len()
        );
        assert!(reading.failed.is_empty() && reading.blob_failed.is_empty(), "{label} {}", table.name);
        let by_key = sorted(reading.rows.iter().map(|r| r.2));
        assert!(!by_key.is_empty() && by_key == sorted(natural.iter().map(|r| r.1)), "{label} {}", table.name);
    }
}

#[test]
fn db_key_reads_every_row() {
    for page_size in [4096, 8192] {
        let dir = Dir::new(&format!("every{page_size}"));
        let f = build(&dir.0, FixtureOpts { page_size, ..Default::default() });
        for (name, rows) in &f.expected {
            assert_eq!(Raw::read(&f.path).records(table(&f.path, name).id).len(), rows.len(), "{name}");
        }
        assert_db_key_equals_scan(&f, &format!("{page_size} 新库"));

        // 用过的库:删除、修改(变长后一行分成几段)、失败后撤销的插入。
        let db = open(f.path.to_str().unwrap());
        for sql in [
            "DELETE FROM ORDERS WHERE MOD(ID, 11) = 0",
            "UPDATE CUSTOMERS SET NAME = RPAD(NAME, 40, 'xyz'), CITY = RPAD('', 30, 'abc') WHERE MOD(ID, 3) = 0",
            "UPDATE \"Order Line\" SET REMARK = RPAD('', 60, 'pqr')",
            "UPDATE ORDERS SET NOTES = 'nouvelle' WHERE MOD(ID, 7) = 0",
            "DELETE FROM AUDIT_LOG WHERE EVENT LIKE 'lot%3'",
        ] {
            db.exec(sql).unwrap();
        }
        assert!(db.exec("INSERT INTO CUSTOMERS SELECT ID + 500, NAME, CITY, BALANCE, CREATED FROM CUSTOMERS").is_err());
        db.close().unwrap();
        assert_db_key_equals_scan(&f, &format!("{page_size} 用过"));
    }
}

/// 写入程序中途被强制结束或断电:没有提交的删除不算数,这些行仍然有效,抢救时不能漏掉。
#[test]
fn db_key_reads_rows_of_unfinished_delete() {
    let dir = Dir::new("unfinished");
    let f = build(&dir.0, FixtureOpts::default());
    let ready = dir.0.join("ready");
    let mut child = spawn("unfinished_writer", &[(DB, f.path.as_os_str()), (OUT, ready.as_os_str())]);
    wait_for(&mut child, |c| {
        assert!(c.try_wait().unwrap().is_none(), "子进程提前结束");
        ready.exists().then_some(())
    });
    child.kill().unwrap();
    child.wait().unwrap();

    for (name, deleted) in [("AUDIT_LOG", 42), ("CUSTOMERS", 1)] {
        // 删除的标记确实已写入文件,而引擎仍能读出这些行。
        assert_eq!(Raw::read(&f.path).deleted(table(&f.path, name).id), deleted, "{name}");
        let db = attach_as(&f.path, &READ).unwrap();
        let count = scalar(&db, &format!("SELECT COUNT(*) FROM {name}"));
        assert_eq!(count, Int(f.expected[name].len() as i64), "{name}");
    }
    assert_db_key_equals_scan(&f, "未完成的删除");
}

/// 删除几行但不提交,另外提交同一些页上的改动,使这些页写入文件。然后等待父进程结束它。
#[test]
#[ignore = "由 db_key_reads_rows_of_unfinished_delete 在子进程中运行"]
fn unfinished_writer() {
    let Some(runtime) = env::var_os(RUNTIME) else { return };
    let [path, ready] = [DB, OUT].map(|name| env::var(name).unwrap());
    let fb = Fb::load(runtime.as_ref()).unwrap();
    let db = attach(&fb, &path, &SYSDBA).unwrap();
    db.exec_unfinished("DELETE FROM AUDIT_LOG WHERE EVENT LIKE 'lot%3'").unwrap();
    db.exec_unfinished("DELETE FROM CUSTOMERS WHERE ID = 1000").unwrap();
    db.exec("UPDATE AUDIT_LOG SET SOURCE = 'X' WHERE EVENT LIKE 'lot%4'").unwrap();
    db.exec("UPDATE CUSTOMERS SET CITY = 'Nice' WHERE ID BETWEEN 990 AND 999").unwrap();
    fs::write(ready, "").unwrap();
    sleep(Duration::from_secs(120));
}

/// `reading` 按 `Fixture::expected` 的方式整理:没有主键的表以损坏前的顺序号代替。
fn by_key(rows: &[(u64, Option<i64>, RowHash)], records: &[u64]) -> BTreeMap<i64, RowHash> {
    let key = |record, key: Option<i64>| key.unwrap_or_else(|| records.binary_search(&record).unwrap() as i64);
    let map: BTreeMap<_, _> = rows.iter().map(|&(record, k, hash)| (key(record, k), hash)).collect();
    assert_eq!(map.len(), rows.len(), "有重复的行");
    map
}

fn without(expected: &BTreeMap<i64, RowHash>, lost: &Lost) -> BTreeMap<i64, RowHash> {
    let gone = |key: &i64| lost.rows.as_ref().unwrap().contains(key) || lost.blobs.contains(key);
    expected.iter().filter(|(key, _)| !gone(key)).map(|(&key, &hash)| (key, hash)).collect()
}

#[test]
fn db_key_skips_bad_page() {
    for (name, damage, opts) in [
        ("ORDERS", Damage::DataPageZeroed, FixtureOpts::default()),
        ("ORDERS", Damage::DataPageZeroed, FixtureOpts { page_size: 8192, ..Default::default() }),
        ("AUDIT_LOG", Damage::DataPageZeroed, FixtureOpts::default()),
        ("ORDERS", Damage::Truncated, FixtureOpts::default()),
        // 引擎在使用一张表之前读入它的全部指针页,所以一行也读不出。
        ("AUDIT_LOG", Damage::PointerPageZeroed, FixtureOpts::default()),
    ] {
        let label = format!("{damage:?} {name} {}", opts.page_size);
        let dir = Dir::new(&label.replace(' ', "-"));
        let f = build(&dir.0, opts);
        let table = table(&f.path, name);
        // 损坏之前的全部记录号,包括坏页上的:每一条坏的都要经引擎出错,而不是事先跳过。
        let records = Raw::read(&f.path).records(table.id);
        let lost = inflict(&f.path, name, damage);
        let lost_rows = lost.rows.as_ref().unwrap();
        assert!(!lost_rows.is_empty());

        let reading = read_each(&f.path, &table, &records);
        println!(
            "{label}: {} 行,读出 {},读不出 {},只有 BLOB 读不出 {:?}",
            records.len(),
            reading.rows.len(),
            reading.failed.len(),
            reading.blob_failed
        );
        assert!(reading.absent.is_empty(), "{label}");
        assert_eq!(reading.failed.len(), lost_rows.len(), "{label}");
        assert_eq!(reading.blob_failed, lost.blobs, "{label}");
        assert!(by_key(&reading.rows, &records) == without(&f.expected[name], &lost), "{label}");

        // 实际抢救时只有损坏后的文件。坏页上的记录号从中得不到,其余的一个不少。
        let after = Raw::read(&f.path).records(table.id);
        let failed: Vec<u64> = reading.failed.iter().map(|(record, _)| *record).collect();
        if damage != Damage::PointerPageZeroed {
            let rest: Vec<u64> = records.iter().copied().filter(|r| !failed.contains(r)).collect();
            assert_eq!(after, rest, "{label}");
        } else {
            assert_eq!(after, records, "{label}");
        }
    }
}

/// 一条坏记录触发 bugcheck。换新进程从它之后继续,只损失这一条。
#[test]
fn db_key_skips_bad_row() {
    for name in ["ORDERS", "AUDIT_LOG"] {
        let dir = Dir::new(&format!("row-{name}"));
        let f = build(&dir.0, FixtureOpts::default());
        let records = Raw::read(&f.path).records(table(&f.path, name).id);
        let lost = inflict(&f.path, name, Damage::DataPageRowBad);
        let counts = verify(&f.path).unwrap();
        assert!(counts.record > 0 && !counts.index_only(), "{counts:?}");
        assert_eq!(Raw::read(&f.path).records(table(&f.path, name).id), records);

        let out = dir.0.join("rows.txt");
        let (mut rows, mut failed, mut start) = (Vec::new(), Vec::new(), 0);
        while start < records.len() {
            let _ = fs::remove_file(&out);
            run_reader(&f.path, name, start, &out);
            for line in fs::read_to_string(&out).unwrap().lines() {
                let (record, rest) = line.split_once(' ').unwrap();
                assert_eq!(record.parse(), Ok(records[start]));
                match rest.strip_prefix("bugcheck ") {
                    Some(text) => failed.push((records[start], text.to_owned())),
                    None => rows.push(parse_row(records[start], rest)),
                }
                start += 1;
            }
        }
        println!("{name}: {} 行,读出 {},{failed:?}", records.len(), rows.len());
        assert_eq!(failed.len(), 1);
        assert!(by_key(&rows, &records) == without(&f.expected[name], &lost), "{name}");
    }
}

// 传给子进程的环境变量。
const RUNTIME: &str = "FBREPAIR_TEST_RUNTIME";
const DB: &str = "FBREPAIR_TEST_DB";
const TABLE: &str = "FBREPAIR_TEST_TABLE";
const START: &str = "FBREPAIR_TEST_START";
const OUT: &str = "FBREPAIR_TEST_OUT";

/// 在子进程中只运行 `test` 这一个测试,与父进程共用运行目录。
fn spawn(test: &str, vars: &[(&str, &OsStr)]) -> Child {
    Command::new(env::current_exe().unwrap())
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(RUNTIME, &engine().0.dir)
        .envs(vars.iter().copied())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// 等到 `done` 返回 `Some`;超时则结束子进程并报错。
fn wait_for<T>(child: &mut Child, mut done: impl FnMut(&mut Child) -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(result) = done(child) {
            return result;
        }
        if started.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("子进程没有结束");
        }
        sleep(Duration::from_millis(20));
    }
}

/// 在子进程中运行 [`reader`]。读到坏记录后它就结束。
fn run_reader(db: &Path, table: &str, start: usize, out: &Path) {
    let start = start.to_string();
    let vars = [(DB, db.as_os_str()), (TABLE, table.as_ref()), (START, start.as_ref()), (OUT, out.as_os_str())];
    let mut child = spawn("reader", &vars);
    let status = wait_for(&mut child, |c| c.try_wait().unwrap());
    assert!(status.success(), "{status}");
}

/// 从第 `start` 个记录号起逐条读取,每条写一行到文件。
#[test]
#[ignore = "由 db_key_skips_bad_row 在子进程中运行"]
fn reader() {
    // 单独运行时没有要读的数据库。
    let Some(runtime) = env::var_os(RUNTIME) else { return };
    let [path, name, start, out] = [DB, TABLE, START, OUT].map(|name| env::var(name).unwrap());
    // 必须与父进程共用运行目录,见 Fb::load。
    let fb = Fb::load(runtime.as_ref()).unwrap();
    let db = attach(&fb, &path, &READ).unwrap();
    let table = tables(&db).into_iter().find(|t| t.name == name).unwrap();
    let mut out = OpenOptions::new().create_new(true).write(true).open(out).unwrap();
    for &record in &Raw::read(path.as_ref()).records(table.id)[start.parse().unwrap()..] {
        match table.read_by_db_key(&db, db_key(table.id, record)) {
            Ok(row) => {
                let row = row.unwrap();
                let hash: String = table.hash(&db, &row).unwrap().iter().map(|b| format!("{b:02x}")).collect();
                writeln!(out, "{record} {} {hash}", table.key(&row).map_or("-".into(), |k| k.to_string())).unwrap();
            }
            Err(e) => {
                assert!(e.is_bugcheck(), "{e}");
                writeln!(out, "{record} bugcheck {}", e.text.replace('\n', " | ")).unwrap();
                // 不断开连接,直接结束。出错的语句和事务在返回之前已经释放过,那也调用了引擎。
                process::exit(0);
            }
        }
    }
}

fn parse_row(record: u64, line: &str) -> (u64, Option<i64>, RowHash) {
    let (key, hash) = line.split_once(' ').unwrap();
    let bytes: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).unwrap()).collect();
    (record, key.parse().ok(), bytes.try_into().unwrap())
}
