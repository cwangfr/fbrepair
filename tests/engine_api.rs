//! 引擎服务与 SQL 封装。
#![cfg(windows)]

use std::{
    env, fs,
    path::PathBuf,
    process,
    sync::OnceLock,
};

use fbrepair::{
    fb::{
        consts::*,
        db::{attach, create, AttachOpts, Db, ErrCounts, Value},
        loaded_modules,
        svc::{backup, bring_online, restore},
        Fb,
    },
    runtime::{cleanup_stale, Runtime},
};
use sha2::{Digest, Sha256};
use Value::{Bytes, Double, Int, Null};

/// 引擎加载后不能卸载,环境变量也属于整个进程,所以各测试共用一份。
/// 运行目录在进程结束后才能删除,由下次运行清理。
fn engine() -> &'static (Runtime, Fb) {
    static ENGINE: OnceLock<(Runtime, Fb)> = OnceLock::new();
    ENGINE.get_or_init(|| {
        cleanup_stale().unwrap();
        let rt = Runtime::extract().unwrap();
        let fb = Fb::load(&rt.dir).unwrap();
        (rt, fb)
    })
}

/// 一个测试专用的临时目录。
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = env::temp_dir().join(format!("fbrepair-api-{}-{name}", process::id()));
        // Wine 中进程号会重复,上次失败的运行可能留下同名目录。
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let result = fs::remove_dir_all(&self.0);
        // 文件仍被占用说明有句柄没有释放。
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}

const SYSDBA: AttachOpts = AttachOpts { user: "SYSDBA", verify: None, no_gc: false, no_db_triggers: false };

fn open(path: &str) -> Db<'static> {
    attach(&engine().1, path, &SYSDBA).unwrap()
}

fn new_db(path: &str) -> Db<'static> {
    create(&engine().1, path, "SYSDBA", 4096, 3).unwrap()
}

fn text(s: &str) -> Value {
    Bytes(s.as_bytes().to_vec())
}

/// 只有一行一列的查询。
fn scalar(db: &Db, sql: &str) -> Value {
    let mut rows = db.query(sql, &[]).unwrap();
    assert_eq!((rows.len(), rows[0].len()), (1, 1), "{sql}");
    rows.remove(0).remove(0)
}

fn sha256(path: &str) -> Vec<u8> {
    Sha256::digest(fs::read(path).unwrap()).to_vec()
}

#[test]
fn index_only_needs_all_others_zero() {
    let index = ErrCounts { index: 3, ..Default::default() };
    assert!(index.index_only());
    assert_eq!(index.total(), 3);
    for other in [
        ErrCounts { page: 1, ..index },
        ErrCounts { record: 1, ..index },
        ErrCounts { blob: 1, ..index },
        ErrCounts { data: 1, ..index },
        ErrCounts { pointer: 1, ..index },
        ErrCounts { tip: 1, ..index },
    ] {
        assert!(!other.index_only(), "{other:?}");
        assert_eq!(other.total(), 4);
    }
    assert!(!ErrCounts::default().index_only());
}

/// 设计中固定的数值(2.5.8 的 `consts_pub.h`)。
#[test]
fn option_values_match_the_plan() {
    assert_eq!((VERIFY_DIAGNOSE, VERIFY_MEND), (19, 99));
    assert_eq!((BACKUP_PLAIN, BACKUP_IGNORE_ERRORS, BACKUP_METADATA_ONLY), (0x8008, 0x800b, 0x800c));
    assert_eq!((RESTORE_FULL, RESTORE_METADATA_ONLY), (0x2200, 0x2304));
    assert_eq!(ISC_INFO_ERRORS, [54, 55, 56, 57, 58, 59, 60]);
}

#[test]
fn sql_roundtrip() {
    let dir = Dir::new("sql");
    let path = dir.file("a.fdb");
    let db = new_db(&path);
    db.exec(
        "CREATE TABLE T (ID INTEGER, S SMALLINT, B BIGINT, N NUMERIC(18,4), F FLOAT, D DOUBLE PRECISION, \
         C CHAR(5), V VARCHAR(20), DT DATE, TM TIME, TS TIMESTAMP, TXT BLOB SUB_TYPE TEXT)",
    )
    .unwrap();

    let insert = "INSERT INTO T (ID, S, B, N, F, D, C, V, DT, TM, TS) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
    let rows = [
        vec![
            Int(1),
            Int(-32768),
            Int(i64::MIN),
            Int(-123_456_789_012_345_678),
            Double(1.5),
            Double(0.1),
            Bytes(b"caf\xe9 ".to_vec()),
            // 末尾空格和 0 字节都不能丢。
            Bytes(b"\xca\xd5\xd2\xf8 \xe9\0  ".to_vec()),
            // 2000-02-29 距 1858-11-17 的天数。
            Int(51603),
            Int(863_999_999),
            Int((51603 << 32) | 863_999_999),
        ],
        [vec![Int(2)], vec![Null; 10]].concat(),
        [
            vec![Int(3), Int(32767), Int(i64::MAX), Int(0), Double(-0.25), Double(f64::MAX)],
            vec![text("     "), text(""), Int(-1), Int(0), Int(-1 << 32)],
        ]
        .concat(),
    ];
    for row in &rows {
        assert!(db.query(insert, row).unwrap().is_empty());
    }
    let select = "SELECT ID, S, B, N, F, D, C, V, DT, TM, TS FROM T ORDER BY ID";
    assert_eq!(db.query(select, &[]).unwrap(), rows);

    // 引擎对这些原始数值的解释。
    let shown = "SELECT CAST(N AS VARCHAR(30)), CAST(DT AS VARCHAR(10)), CAST(TM AS VARCHAR(13)), \
                 CAST(TS AS VARCHAR(24)) FROM T WHERE ID = 1";
    let expected = ["-12345678901234.5678", "2000-02-29", "23:59:59.9999", "2000-02-29 23:59:59.9999"];
    assert_eq!(db.query(shown, &[]).unwrap(), [expected.map(text).to_vec()]);

    // 参数用作条件;以 DB_KEY 逐条读取。
    let by_text = "SELECT ID FROM T WHERE V = ? AND DT = ?";
    assert_eq!(db.query(by_text, &[rows[0][7].clone(), text("2000-02-29")]).unwrap(), [[Int(1)]]);
    for row in db.query("SELECT RDB$DB_KEY, ID FROM T", &[]).unwrap() {
        assert!(matches!(&row[0], Bytes(key) if key.len() == 8), "{row:?}");
        assert_eq!(db.query("SELECT ID FROM T WHERE RDB$DB_KEY = ?", &row[..1]).unwrap(), [&row[1..]]);
    }

    // BLOB 读到的是标识,写入时可以直接给出内容。
    db.query("UPDATE T SET TXT = ? WHERE ID = 1", &[Bytes(b"\xe9t\xe9".to_vec())]).unwrap();
    let blobs = db.query("SELECT TXT, CAST(TXT AS VARCHAR(10)) FROM T WHERE ID < 3 ORDER BY ID", &[]).unwrap();
    assert!(matches!(blobs[0][0], Int(id) if id != 0), "{blobs:?}");
    assert_eq!(blobs[0][1], Bytes(b"\xe9t\xe9".to_vec()));
    assert_eq!(blobs[1], [Null, Null]);

    // 列数超过初次分配的描述区。
    let many: Vec<String> = (0..300).map(|i| i.to_string()).collect();
    let row = db.query(&format!("SELECT {} FROM RDB$DATABASE", many.join(",")), &[]).unwrap();
    assert_eq!(row, [(0..300).map(Int).collect::<Vec<_>>()]);

    // 已提交:重新连接后仍在。
    db.close().unwrap();
    assert_eq!(open(&path).query(select, &[]).unwrap(), rows);

    // 方言和页大小。MON$DATABASE 是另一条独立的来源。
    for (dialect, page_size, quoted_is_text) in [(1u8, 8192u16, true), (3, 4096, false)] {
        let path = dir.file(&format!("dialect{dialect}.fdb"));
        create(&engine().1, &path, "SYSDBA", page_size, dialect).unwrap().close().unwrap();
        let db = open(&path);
        assert_eq!(db.dialect().unwrap(), u16::from(dialect));
        let row = db.query("SELECT MON$SQL_DIALECT, MON$PAGE_SIZE FROM MON$DATABASE", &[]).unwrap();
        assert_eq!(row, [[Int(dialect.into()), Int(page_size.into())]]);
        // 方言 1 中双引号是字符串,方言 3 中是标识符。
        let quoted = db.query("SELECT \"abc\" FROM RDB$DATABASE", &[]);
        assert_eq!(quoted.is_ok(), quoted_is_text, "{quoted:?}");
    }
}

/// 方言 1 中 NUMERIC(15,2) 以浮点数存储,DATE 含时间。
#[test]
fn dialect1_roundtrip() {
    let dir = Dir::new("dialect1");
    let path = dir.file("a.fdb");
    create(&engine().1, &path, "SYSDBA", 4096, 1).unwrap().close().unwrap();
    let db = open(&path);
    db.exec("CREATE TABLE T (ID INTEGER, N9 NUMERIC(9,2), N15 NUMERIC(15,2), D DATE, V VARCHAR(10))").unwrap();
    let rows = [
        vec![Int(1), Int(-150), Double(1_234_567_890_123.45), Int((51603 << 32) | 863_999_999), Bytes(b"\xe9 ".to_vec())],
        [vec![Int(2)], vec![Null; 4]].concat(),
    ];
    for row in &rows {
        db.query("INSERT INTO T VALUES (?, ?, ?, ?, ?)", row).unwrap();
    }
    let select = "SELECT ID, N9, N15, D, V FROM T ORDER BY ID";
    assert_eq!(db.query(select, &[]).unwrap(), rows);
    // 读出的值写回后不变。
    db.query("UPDATE T SET N9 = ?, N15 = ?, D = ?, V = ? WHERE ID = 1", &rows[0][1..]).unwrap();
    assert_eq!(db.query(select, &[]).unwrap(), rows);

    // 引擎对这些数值的解释。
    let shown = "SELECT CAST(N9 AS VARCHAR(20)), N15 * 100, CAST(D AS VARCHAR(24)) FROM T WHERE ID = 1";
    let expected = [text("-1.50"), Double(123_456_789_012_345.0), text("29-FEB-2000 23:59:59.999")];
    assert_eq!(db.query(shown, &[]).unwrap(), [expected]);
    assert_eq!(db.query("SELECT ID FROM T WHERE N9 = ? AND D = ?", &[Int(-150), rows[0][3].clone()]).unwrap(), [[Int(1)]]);
}

#[test]
fn backup_restore_roundtrip() {
    let dir = Dir::new("backup");
    let (src, fbk, dst) = (dir.file("a.fdb"), dir.file("a.fbk"), dir.file("b.fdb"));
    let fb = &engine().1;
    let db = new_db(&src);
    db.exec("CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(20))").unwrap();
    for i in 0..100 {
        db.query("INSERT INTO T VALUES (?, ?)", &[Int(i), text(&format!("name {i}"))]).unwrap();
    }
    let rows = db.query("SELECT ID, NAME FROM T ORDER BY ID", &[]).unwrap();
    assert_eq!(rows.len(), 100);
    // 这个索引在恢复时无法重建(除以零),用来模拟索引重建失败。
    db.exec("CREATE TABLE CFG (X INTEGER)").unwrap();
    db.exec("INSERT INTO CFG VALUES (1)").unwrap();
    db.exec("CREATE INDEX BAD_IDX ON T COMPUTED BY (1 / (SELECT X FROM CFG))").unwrap();
    db.exec("UPDATE CFG SET X = 0").unwrap();
    db.close().unwrap();

    let mut lines = Vec::new();
    backup(fb, &src, &fbk, BACKUP_PLAIN, &mut |l| lines.push(l.to_owned())).unwrap();
    assert!(lines.iter().any(|l| l.contains("100 records written")), "{lines:#?}");
    // 服务结束时已读完全部输出。
    assert!(lines.last().unwrap().contains("closing file"), "{lines:#?}");

    lines.clear();
    // 索引重建失败时引擎仍报告成功,只在输出中说明。
    restore(fb, &fbk, &dst, "SYSDBA", RESTORE_FULL, &mut |l| lines.push(l.to_owned())).unwrap();
    assert!(lines.iter().any(|l| l.contains("cannot commit index BAD_IDX")), "{lines:#?}");
    assert!(lines.last().unwrap().contains("gfix -online"), "{lines:#?}");

    let db = open(&dst);
    let mode = "SELECT MON$SHUTDOWN_MODE FROM MON$DATABASE";
    assert_ne!(scalar(&db, mode), Int(0), "索引重建失败后,新库应处于离线状态");
    db.close().unwrap();
    bring_online(fb, &dst).unwrap();
    let db = open(&dst);
    assert_eq!(scalar(&db, mode), Int(0));
    assert_eq!(db.query("SELECT ID, NAME FROM T ORDER BY ID", &[]).unwrap(), rows);
}

#[test]
fn healthy_db_has_zero_errors() {
    let dir = Dir::new("healthy");
    let path = dir.file("a.fdb");
    let db = new_db(&path);
    db.exec("CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY)").unwrap();
    db.exec("INSERT INTO T VALUES (1)").unwrap();
    db.close().unwrap();

    // 引擎每次连接都把文件头中的两个计数加一,无法避免:页的修改次数(偏移 4)和连接编号(偏移 52)。
    // 除此之外不能有任何改动。
    let contents = || {
        let mut data = fs::read(&path).unwrap();
        data[4..8].fill(0);
        data[52..56].fill(0);
        Sha256::digest(data)
    };
    let before = contents();
    let verify = AttachOpts { verify: Some(VERIFY_DIAGNOSE), ..SYSDBA };
    let db = attach(&engine().1, &path, &verify).unwrap();
    let counts = db.err_counts().unwrap();
    db.close().unwrap();
    assert_eq!(counts.total(), 0, "{counts:?}");
    assert_eq!(contents(), before, "只读诊断改动了文件");

    // 没有要求校验的连接拿不到计数,不能把它当成"没有错误"。
    let err = open(&path).err_counts().unwrap_err();
    assert!(err.gds.is_empty() && err.text.contains("校验"), "{err:?}");

    // 同样的校验能发现损坏,否则上面的 0 没有意义。再插入一行,然后把索引页(类型 7,表号在偏移 28)
    // 换回插入之前的样子:页本身完全合法,只是缺一条。不能填入乱码,那会让引擎读到页外而崩溃。
    let old = fs::read(&path).unwrap();
    let db = open(&path);
    db.exec("INSERT INTO T VALUES (2)").unwrap();
    db.close().unwrap();
    let mut data = fs::read(&path).unwrap();
    let relation = |page: &[u8]| u16::from_le_bytes([page[28], page[29]]);
    let (at, page) =
        old.chunks(4096).enumerate().filter(|(_, p)| p[0] == 7).max_by_key(|(_, p)| relation(p)).unwrap();
    data[at * 4096..][..4096].copy_from_slice(page);
    fs::write(&path, data).unwrap();
    let counts = attach(&engine().1, &path, &verify).unwrap().err_counts().unwrap();
    assert!(counts.index_only(), "{counts:?}");
}

#[test]
fn restore_keeps_owner() {
    let dir = Dir::new("owner");
    let (src, fbk, dst) = (dir.file("a.fdb"), dir.file("a.fbk"), dir.file("b.fdb"));
    let fb = &engine().1;
    let owner = "SELECT TRIM(RDB$OWNER_NAME) FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'RDB$DATABASE'";
    let db = create(fb, &src, "APPUSER", 4096, 3).unwrap();
    assert_eq!(scalar(&db, owner), text("APPUSER"));
    db.close().unwrap();
    backup(fb, &src, &fbk, BACKUP_PLAIN, &mut |_| ()).unwrap();
    restore(fb, &fbk, &dst, "APPUSER", RESTORE_FULL, &mut |_| ()).unwrap();
    assert_eq!(scalar(&open(&dst), owner), text("APPUSER"));
}

#[test]
fn sql_error_is_reported() {
    let dir = Dir::new("errors");
    let path = dir.file("a.fdb");
    let fb = &engine().1;
    let db = new_db(&path);

    let err = db.exec("SELEC 1").unwrap_err();
    // isc_dsql_error
    assert_eq!(err.gds.first(), Some(&335544569), "{err:?}");
    assert!(err.text.contains("SELEC"), "{err:?}");
    assert!(!err.is_bugcheck());

    // 执行、读取、绑定参数、提交各阶段的失败。
    db.exec("CREATE TABLE T (ID INTEGER NOT NULL PRIMARY KEY)").unwrap();
    db.exec("INSERT INTO T VALUES (1)").unwrap();
    for (sql, params) in [
        ("INSERT INTO T VALUES (1)", vec![]),
        ("SELECT 1 / (ID - 1) FROM T", vec![]),
        ("DROP TABLE NO_SUCH_TABLE", vec![]),
        ("INSERT INTO T VALUES (?)", vec![Null]),
        ("INSERT INTO T VALUES (?)", vec![Int(1 << 40)]),
        ("INSERT INTO T VALUES (?)", vec![]),
        ("INSERT INTO T VALUES (?)", vec![Int(5), Int(6)]),
        ("INSERT INTO T VALUES (?)", vec![Bytes(vec![b'1'; 40000])]),
        ("INSERT INTO T VALUES (7) RETURNING ID", vec![]),
        ("", vec![]),
    ] {
        let err = db.query(sql, &params).err().unwrap_or_else(|| panic!("没有报错: {sql}"));
        assert!(!err.text.is_empty(), "{sql}");
    }
    // 出错的语句没有留下数据、事务或语句句柄(只剩正在执行的这一个)。
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM T"), Int(1));
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM MON$TRANSACTIONS"), Int(1));
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM MON$STATEMENTS"), Int(1));

    // 数据库触发器只在要求时跳过。
    db.exec("CREATE EXCEPTION E 'no entry'").unwrap();
    db.exec("CREATE TRIGGER TR ON CONNECT AS BEGIN EXCEPTION E; END").unwrap();
    db.close().unwrap();
    let err = attach(fb, &path, &SYSDBA).err().unwrap();
    assert!(err.text.contains("no entry"), "{err:?}");
    attach(fb, &path, &AttachOpts { no_db_triggers: true, no_gc: true, ..SYSDBA }).unwrap().close().unwrap();

    // 连接、新建和各项服务。
    let (junk, missing, out) = (dir.file("junk.fdb"), dir.file("missing.fdb"), dir.file("out"));
    fs::write(&junk, vec![b'x'; 65536]).unwrap();
    let hashes = [sha256(&path), sha256(&junk)];
    let mut ignore = |_: &str| ();
    let failures = [
        attach(fb, &junk, &SYSDBA).err(),
        attach(fb, &missing, &SYSDBA).err(),
        create(fb, &path, "SYSDBA", 4096, 3).err(),
        backup(fb, &junk, &out, BACKUP_PLAIN, &mut ignore).err(),
        backup(fb, &missing, &out, BACKUP_PLAIN, &mut ignore).err(),
        restore(fb, &junk, &out, "SYSDBA", RESTORE_FULL, &mut ignore).err(),
        restore(fb, &missing, &out, "SYSDBA", RESTORE_FULL, &mut ignore).err(),
        bring_online(fb, &junk).err(),
        bring_online(fb, &missing).err(),
    ];
    for (i, err) in failures.iter().enumerate() {
        let err = err.as_ref().unwrap_or_else(|| panic!("第 {i} 项没有报错"));
        assert!(!err.gds.is_empty() && !err.text.is_empty() && !err.is_bugcheck(), "{i}: {err:?}");
    }
    assert_eq!([sha256(&path), sha256(&junk)], hashes, "失败的操作改动了已有文件");

    // 恢复必须带 no_shadow,不得带 no_validity。
    let fbk = dir.file("a.fbk");
    fs::copy(&junk, &fbk).unwrap();
    for opts in [RESTORE_FULL & !ISC_SPB_RES_NO_SHADOW, RESTORE_FULL | ISC_SPB_RES_NO_VALIDITY, 0] {
        let err = restore(fb, &fbk, &out, "SYSDBA", opts, &mut ignore).unwrap_err();
        assert!(err.gds.is_empty() && err.text.contains("恢复选项"), "{opts:#x}: {err:?}");
    }
}

/// 引擎会把某些写法当成远程服务器去连接,这些都要在调用引擎之前拒绝。
#[test]
fn only_local_drive_paths_are_accepted() {
    let dir = Dir::new("paths");
    let path = dir.file("a.fdb");
    let fb = &engine().1;
    new_db(&path).close().unwrap();
    // 系统函数返回的 \\?\ 写法可以无损转换。
    let verbatim = format!(r"\\?\{path}");
    attach(fb, &verbatim, &SYSDBA).unwrap().close().unwrap();
    backup(fb, &verbatim, &format!(r"\\?\{}", dir.file("a.fbk")), BACKUP_PLAIN, &mut |_| ()).unwrap();
    assert!(fs::metadata(dir.file("a.fbk")).unwrap().len() > 0);

    let mut ignore = |_: &str| ();
    let long = format!(r"C:\{}\a.fdb", "x".repeat(300));
    for bad in [
        "",
        "a.fdb",
        "C:a.fdb",
        r"\a.fdb",
        r"localhost:C:\a.fdb",
        r"\\127.0.0.1\share\x.fdb",
        "//127.0.0.1/share/x.fdb",
        r"\\?\UNC\127.0.0.1\share\x.fdb",
        r"\\.\C:\a.fdb",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a.fdb",
        // 去掉前缀后会指向别的文件。
        r"\\?\C:\dir.\a.fdb",
        r"\\?\C:\a.fdb ",
        r"\\?\C:\dir\..\a.fdb",
        r"\\?\C:\dir/a.fdb",
        "C:\\a.fdb\0",
        &long,
    ] {
        for (i, err) in [
            attach(fb, bad, &SYSDBA).err(),
            create(fb, bad, "SYSDBA", 4096, 3).err(),
            backup(fb, bad, &path, BACKUP_PLAIN, &mut ignore).err(),
            backup(fb, &path, bad, BACKUP_PLAIN, &mut ignore).err(),
            restore(fb, bad, &dir.file("b.fdb"), "SYSDBA", RESTORE_FULL, &mut ignore).err(),
            restore(fb, &path, bad, "SYSDBA", RESTORE_FULL, &mut ignore).err(),
            bring_online(fb, bad).err(),
        ]
        .into_iter()
        .enumerate()
        {
            let err = err.unwrap_or_else(|| panic!("{i}: 接受了 {bad:?}"));
            assert!(err.gds.is_empty() && err.text.contains("路径"), "{i}: {bad:?}: {err:?}");
        }
    }
}

#[test]
fn win1252_column_uses_intl_module() {
    let dir = Dir::new("intl");
    let (rt, _) = engine();
    let db = new_db(&dir.file("a.fdb"));
    db.exec("CREATE TABLE T (V VARCHAR(20) CHARACTER SET WIN1252 COLLATE WIN_PTBR)").unwrap();
    let name = Bytes(b"Caf\xe9 \x80".to_vec());
    db.query("INSERT INTO T VALUES (?)", &[name.clone()]).unwrap();
    assert_eq!(scalar(&db, "SELECT V FROM T"), name);
    // WIN_PTBR 不分大小写和重音:查得到,说明排序规则的代码确实执行了。
    assert_eq!(db.query("SELECT V FROM T WHERE V = ?", &[Bytes(b"cAFE \x80".to_vec())]).unwrap(), [[name]]);

    let ours = rt.dir.join("intl").join("fbintl.dll");
    let same = |p: &PathBuf| p.as_os_str().eq_ignore_ascii_case(&ours);
    let modules = loaded_modules();
    assert!(modules.iter().any(same), "没有加载 {}: {modules:#?}", ours.display());
}
