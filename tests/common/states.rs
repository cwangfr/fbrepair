//! 记录事务状态的地方(事务页、文件头)损坏,而且之前有一次写入没有完成就中断了。

use std::{fs, path::Path};

use fbrepair::fb::db::{create, sweep, Db, Transaction, Value};

use super::{corrupt::{damage_directory, Raw}, engine, open};

/// 往 T 写 20000 条。
pub const FILL: &str = "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < 20000) DO BEGIN \
                        INSERT INTO T VALUES (:I, LPAD('', 40, 'abcdefg')); I = I + 1; END END";

/// 引擎的缓存改小:没有提交的内容有许多会先写进文件,与大量写入时相同。
pub fn small_cache(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    bytes[68..72].copy_from_slice(&60u32.to_le_bytes());
    fs::write(path, bytes).unwrap();
}

pub const HEADER_TRANSACTIONS: [usize; 3] = [28, 32, 36];

pub fn long(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// 依次的各个事务页。
pub fn transaction_pages(raw: &Raw) -> Vec<u32> {
    let all = raw.of_type(3);
    let next = |p: u32| long(raw.page(p), 16);
    let mut page = *all.iter().find(|&&p| all.iter().all(|&q| next(q) != p)).unwrap();
    let mut list = vec![page];
    while next(page) != 0 {
        page = next(page);
        list.push(page);
    }
    list
}

/// 没有损坏的文件中,一个事务提交了没有。早于文件头中最早的未了结事务的,只要引擎还能找到它的记录,就提交了。
pub fn is_committed(raw: &Raw, tips: &[u32], transaction: u32) -> bool {
    let per_page = (raw.page_size as u32 - 20) * 4;
    let (tip, n) = ((transaction / per_page) as usize, transaction % per_page);
    transaction == 0 || tips.get(tip).is_some_and(|&p| raw.page(p)[20 + n as usize / 4] >> (n % 4 * 2) & 3 == 3)
}

/// 表 T 和 B 各插入几条,一次提交。
fn insert(db: &Db, rows: [u32; 2]) {
    let tx = db.begin().unwrap();
    for (table, rows) in ["T", "B"].into_iter().zip(rows) {
        let first = match tx.query(&format!("SELECT COALESCE(MAX(ID), 100000) FROM {table}"), &[]).unwrap()[0][0] {
            Value::Int(n) => n + 1,
            _ => panic!(),
        };
        tx.query(
            &format!(
                "EXECUTE BLOCK AS DECLARE I INTEGER = {first}; BEGIN WHILE (I < {}) DO BEGIN \
                 INSERT INTO {table} VALUES (:I, LPAD('', 60, 'good')); I = I + 1; END END",
                first + i64::from(rows)
            ),
            &[],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

fn current(tx: &Transaction) -> u32 {
    let Value::Int(n) = tx.query("SELECT CURRENT_TRANSACTION FROM RDB$DATABASE", &[]).unwrap()[0][0] else { panic!() };
    n as u32
}

/// 用掉事务编号,直到 `until`。
pub fn use_numbers(db: &Db, until: u32) {
    loop {
        let tx = db.begin().unwrap();
        let now = current(&tx);
        tx.commit().unwrap();
        for _ in now + 1..until {
            db.begin().unwrap().commit().unwrap();
        }
        if now >= until {
            return;
        }
    }
}

/// `RDB$PAGES` 中记着第 `page` 页的序号的字节在文件中的位置。
fn sequence_of(raw: &Raw, page: u32) -> usize {
    for data in raw.data_pages(0) {
        for record in raw.records_on(data, 0) {
            let range = raw.record_data(data, record);
            // 解压:各字节的内容和它在文件中的位置。4 字节空值标志、页号、表号、序号、页类型。
            let (mut at, end, mut row) = (range.start, range.end, Vec::new());
            while at < end {
                let bytes = &raw.page(data)[at..end];
                let n = bytes[0] as i8;
                let here = |i: usize| data as usize * raw.page_size + at + i;
                if n > 0 {
                    row.extend((1..=n as usize).map(|i| (bytes[i], here(i))));
                    at += n as usize + 1;
                } else if n < 0 {
                    row.extend((0..n.unsigned_abs()).map(|_| (bytes[1], here(1))));
                    at += 2;
                } else {
                    break;
                }
            }
            let field = |i: usize| row.get(i..i + 4).map(|b| u32::from_le_bytes([b[0].0, b[1].0, b[2].0, b[3].0]));
            if field(4) == Some(page) {
                return row[12].1;
            }
        }
    }
    panic!("RDB$PAGES 中没有第 {page} 页");
}

/// `state_哪里_页大小_中断的操作[_pointer]`:T 有 900 条、B 有 501 条已提交的记录,其中三分之一在每个事务页中。
///
/// 哪里:`zero0` 到 `zero2` 是第几个事务页清零,`old0` 到 `old2` 是换成较早的内容,`head1` 是文件头中最后的编号比中断的事务小一,`head80` 是小了 80,
/// `none` 是没有这一类损坏,`seq101` 是没有中断过,而 `RDB$PAGES` 中第二个事务页的序号由 1 变成了 101。中断的操作与损坏的事务页在一处;`pointer` 表示 T 的指针页又清零了。
pub fn states(kind: &str, dir: &Path) {
    let parts: Vec<&str> = kind.split('_').collect();
    let (what, page_size, change) = (parts[1], parts[2].parse::<u16>().unwrap(), parts[3]);
    let digits = what.trim_start_matches(char::is_alphabetic);
    let (how, n) = (&what[..what.len() - digits.len()], digits.parse::<u32>().unwrap_or(0));
    // 中断发生在第几个事务页。
    let at = if how == "head" { 2 } else { n };
    let per_page = (u32::from(page_size) - 20) * 4;
    let mut path = dir.join("DATA.FDB");
    let mut killed = 0;
    let old = dir.join("OLD.FDB");

    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", page_size, 3).unwrap();
    for sql in ["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE B (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)"] {
        db.exec(sql).unwrap();
    }
    db.close().unwrap();
    small_cache(&path);
    for tip in 0..3 {
        let mut db = open(path.to_str().unwrap());
        use_numbers(&db, tip * per_page + 3);
        insert(&db, [100, 50]);
        if tip == at {
            db.close().unwrap();
            fs::copy(&path, &old).unwrap();
            db = open(path.to_str().unwrap());
        }
        insert(&db, [100, 50]);
        if tip == at {
            let tx = db.begin().unwrap();
            let sql = match change {
                "insert" => FILL,
                "update" => "UPDATE T SET S = 'never committed'",
                "delete" => "DELETE FROM T",
                other => panic!("{other}"),
            };
            killed = current(&tx);
            tx.query(sql, &[]).unwrap();
            // 另一个事务提交时,前面的修改也写进文件。插入时不这样做,让写了的页没有登记。
            if change != "insert" {
                db.exec("INSERT INTO K VALUES (1)").unwrap();
            }
            // 复制文件,与程序中途断电的结果相同。之后继续使用这个副本。
            let cut = dir.join("CUT.FDB");
            fs::copy(&path, &cut).unwrap();
            std::mem::forget(tx);
            std::mem::forget(db);
            path = cut;
            // 文件头中最后的编号就是中断的那个事务,或者之后又用过。
            if what == "head1" {
                break;
            }
            if change == "insert" {
                sweep(&engine().1, path.to_str().unwrap()).unwrap();
            }
            db = open(path.to_str().unwrap());
        }
        insert(&db, [100, 67]);
        if how == "head" {
            // 每条一个事务。
            (0..20).for_each(|i| db.exec(&format!("INSERT INTO K VALUES ({i})")).unwrap());
        }
        db.close().unwrap();
    }
    // 引擎不再需要中间的事务页。否则它清零之后什么也读不出来,与 `zero2` 一样。
    if what == "zero1" || how == "seq" {
        sweep(&engine().1, path.to_str().unwrap()).unwrap();
    }
    fs::copy(&path, dir.join("good.fdb")).unwrap();

    let raw = Raw::read(&path);
    let tips = transaction_pages(&raw);
    let numbers = HEADER_TRANSACTIONS.map(|at| long(&raw.bytes, at));
    println!("事务页 {tips:?},文件头中的事务 {numbers:?},中断的事务 {killed}");
    let mut bytes = raw.bytes.clone();
    match how {
        "zero" | "old" => {
            let content = if how == "zero" { vec![0; raw.page_size] } else { Raw::read(&old).page(tips[n as usize]).to_vec() };
            bytes[tips[n as usize] as usize * raw.page_size..][..raw.page_size].copy_from_slice(&content);
        }
        "seq" => {
            let at = sequence_of(&raw, tips[1]);
            assert_eq!(bytes[at], 1);
            bytes[at] = n as u8;
        }
        "head" => {
            let last = if what == "head1" { killed - 1 } else { numbers[2] - n };
            HEADER_TRANSACTIONS.into_iter().zip(numbers).for_each(|(at, n)| bytes[at..at + 4].copy_from_slice(&n.min(last).to_le_bytes()));
        }
        _ => {}
    }
    fs::write(&path, bytes).unwrap();
    if parts.contains(&"pointer") {
        damage_directory(&path, 128, 129, "zeroed0");
    }
}

/// `edge_文件头_第一页_第二页_中断的编号_操作[_pointer|_rows]`:页大小 4096,T 有 1200 条已提交的记录,都很早;之后编号跨过了第一个
/// 事务页(到 16303 为止),然后一次写入中断了。
///
/// 文件头中最后的编号换成较小的。第一个事务页:`cur` 完好,`old` 是较早的内容,那时还没有下一页。
/// 第二个:`ok` 完好,`zero` 清零,`old` 是中断之前的内容,`lost` 是 `RDB$PAGES` 中它的序号变成了 101。
/// `rows`:第一个事务页快用完时提交过一条记录,所以看得出文件头是旧的。
pub fn edge(kind: &str, dir: &Path) {
    let parts: Vec<&str> = kind.split('_').collect();
    let (header, killed) = (parts[1].parse::<u32>().unwrap(), parts[4].parse::<u32>().unwrap());
    let path = dir.join("DATA.FDB");
    let text = path.to_str().unwrap();
    let db = create(&engine().1, text, "SYSDBA", 4096, 3).unwrap();
    for sql in ["CREATE TABLE T (ID INTEGER, S VARCHAR(80))", "CREATE TABLE K (ID INTEGER)", &FILL.replace("20000", "1200")] {
        db.exec(sql).unwrap();
    }
    // 读一遍这张表,缓存中没有提交的内容就都写进文件。
    db.exec("CREATE TABLE Z (ID INTEGER, S VARCHAR(80))").unwrap();
    db.exec(&FILL.replace("20000", "9000").replace("INTO T", "INTO Z")).unwrap();
    db.close().unwrap();
    small_cache(&path);
    let copy = |name: &str| {
        let to = dir.join(name);
        fs::copy(&path, &to).unwrap();
        to
    };
    let db = open(text);
    use_numbers(&db, header.min(16_240) - 40);
    db.close().unwrap();
    let first = copy("FIRST.FDB");
    let db = open(text);
    if parts.contains(&"rows") {
        use_numbers(&db, 16_301);
        db.exec("INSERT INTO K VALUES (0)").unwrap();
    }
    use_numbers(&db, 16_306);
    db.close().unwrap();
    let second = copy("SECOND.FDB");
    let db = open(text);
    use_numbers(&db, killed - 1);
    let tx = db.begin().unwrap();
    assert_eq!(current(&tx), killed);
    let sql = match parts[5] {
        "insert" => FILL,
        "update" => "UPDATE T SET S = 'never committed'",
        "delete" => "DELETE FROM T",
        // 只有系统表中有没有提交的内容。
        "create" => "CREATE TABLE NEVER (ID INTEGER)",
        other => panic!("{other}"),
    };
    tx.query(sql, &[]).unwrap();
    if parts[5] != "insert" {
        db.exec("INSERT INTO K VALUES (1)").unwrap();
        db.query("SELECT COUNT(*) FROM Z", &[]).unwrap();
    }
    let cut = copy("CUT.FDB");
    copy("good.fdb");
    std::mem::forget(tx);
    std::mem::forget(db);

    let raw = Raw::read(&cut);
    let tips = transaction_pages(&raw);
    println!("事务页 {tips:?},文件头中的事务 {:?}", HEADER_TRANSACTIONS.map(|at| long(&raw.bytes, at)));
    assert_eq!(tips.len(), 2);
    let mut bytes = raw.bytes.clone();
    let mut put = |page: u32, content: &[u8]| bytes[page as usize * raw.page_size..][..raw.page_size].copy_from_slice(content);
    if parts[2] == "old" {
        let old = Raw::read(&first);
        assert_eq!(long(old.page(tips[0]), 16), 0);
        put(tips[0], old.page(tips[0]));
    }
    match parts[3] {
        "ok" => {}
        "zero" => put(tips[1], &vec![0; raw.page_size]),
        "old" => put(tips[1], Raw::read(&second).page(tips[1])),
        "lost" => {
            let at = sequence_of(&raw, tips[1]);
            assert_eq!(bytes[at], 1);
            bytes[at] = 101;
        }
        other => panic!("{other}"),
    }
    for at in HEADER_TRANSACTIONS {
        let n = long(&raw.bytes, at).min(header);
        bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    fs::write(&cut, bytes).unwrap();
    if parts.contains(&"pointer") {
        damage_directory(&cut, 128, 128, "zeroed0");
    }
}
