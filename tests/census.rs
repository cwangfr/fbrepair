//! 直接从文件清点的记录数与引擎看到的一致,不管数据库经历过什么,包括在任何时候中断。
#![cfg(windows)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Cursor,
    path::Path,
    process::Command,
    sync::{Mutex, MutexGuard},
    thread::sleep,
    time::Duration,
};

use common::{
    corrupt::{damage_directory, Raw},
    engine,
    fixture::{directories, tables, RowHash, Table},
    states::{is_committed, long, transaction_pages, use_numbers, HEADER_TRANSACTIONS},
    open, validate, Dir, SYSDBA,
};
use fbrepair::{
    census::{census, renew_header},
    fb::db::{attach, create, sweep, AttachOpts, Db, ErrCounts, Transaction, Value},
    pointer::rebuild,
};

/// 可以重复的伪随机数(xorshift)。
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const TABLES: [&str; 3] = ["A", "B", "C"];

fn new_db(path: &Path, page_size: u16) {
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", page_size, 3).unwrap();
    for table in TABLES {
        db.exec(&format!("CREATE TABLE {table} (ID INTEGER, S VARCHAR(400), W INTEGER, N BLOB SUB_TYPE TEXT)")).unwrap();
    }
    db.close().unwrap();
    // 引擎的缓存改小,没有提交的内容有许多会先写进文件。
    let mut bytes = fs::read(path).unwrap();
    bytes[68..72].copy_from_slice(&60u32.to_le_bytes());
    fs::write(path, bytes).unwrap();
}

/// 随机的一步。每条记录的 W 是写它的事务。表可能刚被删除,所以失败不要紧。
fn step(tx: &Transaction, r: &mut Random) {
    let table = TABLES[r.below(3) as usize];
    let (k, n, m) = (r.below(9000), [3, 40, 900, 6000][r.below(4) as usize], 2 + r.below(6));
    let sql = match r.below(10) {
        0..=3 => format!(
            "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < {n}) DO BEGIN INSERT INTO {table} VALUES \
             (:I + {k}, LPAD('', MOD(:I * 7, 300), 'abcdef'), CURRENT_TRANSACTION, CASE WHEN MOD(:I, 9) = 0 THEN 'note ' || :I END); I = I + 1; END END"
        ),
        4 | 5 => format!("UPDATE {table} SET S = LPAD('', {}, 'xyz'), W = CURRENT_TRANSACTION WHERE MOD(ID, {m}) = 0", r.below(400)),
        6 => format!("UPDATE {table} SET S = S || '+', W = CURRENT_TRANSACTION WHERE ID < {k}"),
        7 => format!("DELETE FROM {table} WHERE MOD(ID, {m}) = 1"),
        8 => format!("DELETE FROM {table} WHERE ID > {k}"),
        _ => format!("SELECT COUNT(*) FROM {table}"),
    };
    let _ = tx.query(&sql, &[]);
}

fn work(db: &Db, r: &mut Random, steps: u64) {
    for _ in 0..steps {
        let table = TABLES[r.below(3) as usize];
        if r.below(12) == 0 {
            let _ = db.exec(&format!("DROP TABLE {table}"));
            let _ = db.exec(&format!("CREATE TABLE {table} (ID INTEGER, S VARCHAR(400), W INTEGER, N BLOB SUB_TYPE TEXT)"));
        }
        let tx = db.begin().unwrap();
        (0..1 + r.below(3)).for_each(|_| step(&tx, r));
        // 其余的撤销。
        if r.below(4) > 0 {
            tx.commit().unwrap();
        }
    }
}

/// 引擎打开之前清点,再与 `COUNT(*)` 比较。
fn check(path: &Path, page_size: u16, label: &str) {
    let bytes = fs::read(path).unwrap();
    println!("{label}: {} 字节", bytes.len());
    let census = census(&mut Cursor::new(&bytes), page_size).unwrap();
    assert_eq!(census.failed, None, "{label}");
    // 无论在什么时候中断,事务的状态都读得出来,文件头也不用改。
    assert!(!census.states_damaged && census.newest == 0 && census.unknown.is_empty() && census.beyond.is_empty(), "{label}: {census:?}");
    // 目录没有损坏时,一个字节也不能改。
    let mut copy = Cursor::new(bytes.clone());
    let (rebuilt, skipped) = rebuild(&mut copy, &census).unwrap();
    assert_eq!(rebuilt, [], "{label}: {census:?}");
    assert!(copy.into_inner() == bytes && census.repeated.is_empty() && census.blobs_lost.is_empty(), "{label}: {census:?}");
    let db = open(path.to_str().unwrap());
    let tables = db.query("SELECT TRIM(RDB$RELATION_NAME), RDB$RELATION_ID FROM RDB$RELATIONS WHERE RDB$SYSTEM_FLAG = 0", &[]).unwrap();
    // 已删除的表不看:删除时中断,它的页可能还没有释放,也没有指针页指向它们。
    let mut seen = BTreeMap::new();
    for row in &tables {
        let [Value::Bytes(name), Value::Int(id)] = &row[..] else { panic!("{row:?}") };
        let name = String::from_utf8(name.clone()).unwrap();
        let Value::Int(n) = db.query(&format!("SELECT COUNT(*) FROM {name}"), &[]).unwrap()[0][0] else { panic!() };
        let get = |counts: &BTreeMap<u16, u64>| counts.get(&(*id as u16)).copied().unwrap_or(0);
        assert!(skipped.iter().all(|s| i64::from(s.relation) != *id), "{label}: {skipped:?}");
        seen.insert(name, (*id, n as u64, get(&census.live), get(&census.unlinked), get(&census.broken)));
    }
    db.close().unwrap();
    println!("{label}: {seen:?}");
    let same = seen.values().all(|&(_, engine, file, unlinked, broken)| engine == file && unlinked == 0 && broken == 0);
    assert!(same, "{label}: (表号, 引擎, 文件, 没有指针, 没有旧版本) = {seen:?}\n{census:?}");
}

/// 各表的全部记录,包括 BLOB 的内容。
fn content(db: &Db, tables: &[Table]) -> Vec<Vec<RowHash>> {
    let read = |t: &Table| {
        let mut rows: Vec<_> = t.read(db).unwrap().into_iter().map(|r| r.1).collect();
        rows.sort();
        rows
    };
    tables.iter().map(read).collect()
}

/// 与逐表抢救时一样,不做垃圾回收。
fn open_as_salvage(path: &str) -> Db<'static> {
    attach(&engine().1, path, &AttachOpts { no_gc: true, ..SYSDBA }).unwrap()
}

/// 逐种损坏目录,重建之后引擎完整校验没有一处错误,内容与原来相同。
fn every_damage(page_size: u16) {
    let dir = Dir::new(&format!("directories-{page_size}"));
    let (path, damaged) = (dir.0.join("DATA.FDB"), dir.0.join("DAMAGED.FDB"));
    directories(&path, page_size);
    let text = damaged.to_str().unwrap();
    let db = open(path.to_str().unwrap());
    let list = tables(&db);
    let good = content(&db, &list);
    db.close().unwrap();
    assert_eq!(validate(path.to_str().unwrap()).total(), 0);
    let all = ["empty", "foreign", "twice", "swapped", "blob", "count", "zeroed0", "zeroed1", "zeroed2", "data1", "tip2", "pointer0"];
    for how in all {
        fs::copy(&path, &damaged).unwrap();
        let table = if how == "blob" { 130 } else { 128 };
        let (hidden, repeated) = damage_directory(&damaged, table, 129, how);
        let mut file = fs::File::options().read(true).write(true).open(&damaged).unwrap();
        let census = census(&mut file, page_size).unwrap();
        let (rebuilt, skipped) = rebuild(&mut file, &census).unwrap();
        drop(file);
        println!("{page_size} {how}: 找不到 {hidden} 重复 {repeated} {rebuilt:?}");
        assert!(rebuilt.len() == 1 && rebuilt[0].relation == table && skipped.is_empty(), "{how}: {rebuilt:?} {skipped:?}");
        assert_eq!(census.repeated.values().sum::<u64>(), repeated as u64, "{how}");
        assert_eq!(validate(text).total(), 0, "{how}");
        let db = open_as_salvage(text);
        assert!(content(&db, &list) == good, "{how}: 内容不同");
        db.close().unwrap();
    }
}

/// 随机损坏 `list` 中各表的指针页,一张表一处。返回各表怎样损坏了。
fn damage_directories(raw: &Raw, list: &[Table], bytes: &mut [u8], r: &mut Random) -> Vec<(String, u64)> {
    let mut done = Vec::new();
    for t in list {
        let pages = raw.pointer_pages(t.id);
        let page = pages[r.below(pages.len() as u64) as usize] as usize * raw.page_size;
        let count = u64::from(u16::from_le_bytes([bytes[page + 24], bytes[page + 25]]));
        let how = if count == 0 { 0 } else { r.below(6) };
        let first = raw.sequence((page / raw.page_size) as u32) * ((raw.page_size as u64 - 32) * 8 / 34);
        let mut slot = |r: &mut Random, value: u32| {
            let i = r.below(count.max(1));
            // 碰巧把中断的写入留下的页登记在它自称的位置:与正确的登记没有区别,看不出是损坏。
            if value != 0 && raw.word(value, 20) == t.id && raw.sequence(value) == first + i {
                return;
            }
            let at = page + 32 + 4 * i as usize;
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        match how {
            0 => bytes[page..page + raw.page_size].fill(0),
            1 => bytes[page..page + raw.page_size].copy_from_slice(raw.page(1)),
            2 => (0..3).for_each(|_| slot(r, 0)),
            // 自己的或别的表的数据页。
            3 | 4 => {
                let any = raw.of_type(5);
                (0..3).for_each(|_| { let page = any[r.below(any.len() as u64) as usize]; slot(r, page) });
            }
            _ => bytes[page + 24..page + 26].copy_from_slice(&(r.below(count) as u16).to_le_bytes()),
        }
        done.push((t.name.clone(), how));
    }
    done
}

fn writers(db: &Db, t: &Table) -> Vec<u32> {
    let rows = db.query(&format!("SELECT W FROM {}", t.ident), &[]).unwrap();
    rows.iter().map(|r| if let Value::Int(n) = r[0] { n as u32 } else { panic!("{r:?}") }).collect()
}

/// 随机损坏事务页或文件头,一半同时损坏目录。引擎读出的内容中不能有从来没有提交过的,少了的都要数出来。
///
/// `older` 是上一轮的文件:事务页换成那时的内容,与最后几次没有写进去相同。
fn damage_states(path: &Path, older: &Path, page_size: u16, r: &mut Random, label: &str) {
    let raw = Raw::read(path);
    let (whole, broken) = (path.with_extension("WHOLE"), path.with_extension("BROKEN"));
    fs::copy(path, &whole).unwrap();
    let db = open(whole.to_str().unwrap());
    let list = tables(&db);
    let read = |db: &Db| list.iter().map(|t| t.read_apart(db).unwrap()).collect::<Vec<_>>();
    let good = read(&db);
    db.close().unwrap();

    let mut bytes = raw.bytes.clone();
    let mut done = if r.below(2) == 0 { damage_directories(&raw, &list, &mut bytes, r) } else { Vec::new() };
    let tips = transaction_pages(&raw);
    let numbers = HEADER_TRANSACTIONS.map(|at| long(&raw.bytes, at));
    let how = r.below(4);
    let n = r.below(tips.len() as u64) as usize;
    let at = tips[n] as usize * raw.page_size;
    let before = Raw::read(older);
    match (how, transaction_pages(&before).get(n)) {
        (0, _) => bytes[at..at + raw.page_size].fill(0),
        (1, Some(&old)) => bytes[at..at + raw.page_size].copy_from_slice(before.page(old)),
        (3, _) => {
            let last = numbers[2] - 1 - r.below(u64::from(numbers[2] / 2).min(60)) as u32;
            let mut set = |at: usize, n: u32| bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
            HEADER_TRANSACTIONS.into_iter().zip(numbers).for_each(|(at, n)| set(at, n.min(last)));
        }
        _ => {}
    }
    done.push((format!("事务页 {n}/{}", tips.len()), how));
    let census = census(&mut Cursor::new(&bytes), page_size).unwrap();
    let mut file = Cursor::new(bytes);
    renew_header(&mut file, &census).unwrap();
    let (rebuilt, _) = rebuild(&mut file, &census).unwrap();
    fs::write(&broken, file.into_inner()).unwrap();
    // 引擎还要用到的事务页清零时,它什么也读不出来。表自己的定义有没有提交也不知道时,这张表不在了。
    let new = match attach(&engine().1, broken.to_str().unwrap(), &AttachOpts { no_gc: true, ..SYSDBA }) {
        Ok(db) => {
            let left: Vec<_> = tables(&db).iter().map(|t| t.id).collect();
            let read = |t: &Table| {
                left.contains(&t.id).then(|| (t.read_apart(&db).unwrap(), writers(&db, t)))
            };
            let new = list.iter().map(read).collect::<Vec<_>>();
            db.close().unwrap();
            new
        }
        Err(e) => {
            assert!(how == 0, "{label}: {done:?} {e}");
            println!("状态 {label}: {done:?} 打不开");
            return;
        }
    };
    let mut told = Vec::new();
    for ((t, good), new) in list.iter().zip(&good).zip(&new) {
        let get = |counts: &BTreeMap<u16, u64>| counts.get(&t.id).copied().unwrap_or(0);
        let Some((new, writers)) = new else {
            println!("状态 {label}: {done:?} 没有表 {}", t.name);
            assert!(how == 1 && census.states_damaged, "{label}: {done:?} {}", t.name);
            continue;
        };
        // 没有提交过的内容,一条也不能有。
        let never: Vec<_> = writers.iter().filter(|&&w| !is_committed(&raw, &tips, w)).collect();
        let mut rest = BTreeMap::<_, Vec<_>>::new();
        good.iter().for_each(|(row, all)| rest.entry(row).or_default().push(all));
        let (mut extra, mut changed) = (0u64, 0);
        for (row, all) in new {
            let Some(same) = rest.get_mut(row).filter(|s| !s.is_empty()) else { extra += 1; continue };
            let i = same.iter().position(|s| *s == all).unwrap_or_else(|| { changed += 1; 0 });
            same.remove(i);
        }
        let missing = rest.values().map(Vec::len).sum::<usize>() as u64;
        // 引擎给出的旧内容不在 `live` 中。
        let less = get(&census.live).saturating_sub(new.len() as u64 - extra);
        let (unknown, pending) = (get(&census.unknown), get(&census.pending));
        let state = format!("{label}: {done:?} {} 少 {missing} 多 {extra} BLOB {changed} 说明 {unknown}+{less} 没有提交 {pending} {rebuilt:?} {census:?}", t.name);
        assert!(never.is_empty(), "{never:?} {state}");
        // 修改或删除有没有提交已经无法判断时,引擎给出的是以前保存过的内容。
        assert!(extra == 0 || how == 1 && extra <= unknown, "{state}");
        // 事务页只旧了最后一两个事务时,与正在写入时中断没有区别,看不出来。
        let hidden = missing.saturating_sub(unknown + less);
        assert!(hidden == 0 || how == 1 && hidden <= pending && !census.states_damaged, "{state}");
        assert!(changed == 0 || census.blobs_lost.contains(&t.id) || rebuilt.iter().any(|b| b.relation == t.id && b.left > 0), "{state}");
        told.push((t.name.clone(), missing, unknown + less, hidden));
    }
    println!("状态 {label}: {done:?} {told:?} 发现 {} {}", census.states_damaged, census.newest);
    fs::remove_file(whole).unwrap();
    fs::remove_file(broken).unwrap();
}

/// 随机损坏各表的目录,重建之后引擎读出的内容与没有损坏时相同,校验的错误也不比原来多。
fn damage_and_rebuild(path: &Path, page_size: u16, r: &mut Random, label: &str) {
    let raw = Raw::read(path);
    let (whole, broken) = (path.with_extension("WHOLE"), path.with_extension("BROKEN"));
    fs::copy(path, &whole).unwrap();
    let (whole, broken) = (whole.to_str().unwrap(), broken.to_str().unwrap());
    let before = validate(whole);
    let db = open(whole);
    let list = tables(&db);
    let good = content(&db, &list);
    db.close().unwrap();

    let mut bytes = raw.bytes.clone();
    let done = damage_directories(&raw, &list, &mut bytes, r);
    let census = census(&mut Cursor::new(&bytes), page_size).unwrap();
    let mut file = Cursor::new(bytes);
    let (rebuilt, skipped) = rebuild(&mut file, &census).unwrap();
    let rebuilt_file = Raw { bytes: file.into_inner(), page_size: raw.page_size };
    fs::write(broken, &rebuilt_file.bytes).unwrap();
    println!("{label}: {done:?} {rebuilt:?} {skipped:?}");
    // 删除时中断的表不在清单中,它的页留着,但不知道目录在哪里。
    assert!(skipped.iter().all(|s| list.iter().all(|t| t.id != s.relation)), "{label}: {done:?} {skipped:?} {census:?}");
    let after = validate(broken);
    let db = open_as_salvage(broken);
    assert!(content(&db, &list) == good, "{label}: 内容不同 {done:?} {rebuilt:?} {census:?}");
    db.close().unwrap();
    // 每一项登记的都是这张表的这一页。没有有效内容的页可以不登记,校验时每页最多算一处错误。
    let entry = |p: u32, i: u16| u32::from_le_bytes(rebuilt_file.page(p)[32 + 4 * usize::from(i)..][..4].try_into().unwrap());
    let per_page = (u64::from(page_size) - 32) * 8 / 34;
    // 中断的插入还会留下已经分配、一个字也没有写的页。引擎校验原来的文件时不一定都报告。
    let mut unlisted = rebuilt_file.of_type(0).len() as u32;
    // 删除时中断的表的数据页也是。
    let others = rebuilt_file.of_type(5).into_iter().filter(|&p| { let id = rebuilt_file.word(p, 20); id >= 128 && list.iter().all(|t| t.id != id) });
    unlisted += others.count() as u32;
    for t in &list {
        let mut listed = BTreeSet::new();
        for p in rebuilt_file.pointer_pages(t.id) {
            for (i, page) in (0..rebuilt_file.word(p, 24)).map(|i| (i, entry(p, i))).filter(|e| e.1 != 0) {
                let expected = (5, t.id, rebuilt_file.sequence(p) * per_page + u64::from(i));
                let found = (rebuilt_file.page(page)[0], rebuilt_file.word(page, 20), rebuilt_file.sequence(page));
                assert_eq!(found, expected, "{label}: {done:?}");
                listed.insert(page);
            }
        }
        unlisted += rebuilt_file.data_pages(t.id).iter().filter(|p| !listed.contains(p)).count() as u32;
    }
    println!("{label}: 没有登记的 {unlisted} 页 {before:?} {after:?}");
    assert!(after.page + after.data <= before.page + before.data + unlisted, "{label}: {done:?}");
    // 已删除的记录所在的页没有登记时,它们的旧版本没有主人,每张表算一处错误。
    assert!(after.record <= before.record + list.len() as u32, "{label}: {done:?}");
    let others = |c: ErrCounts| c.blob + c.index + c.pointer + c.tip;
    assert!(others(after) <= others(before), "{label}: {done:?}");
    fs::remove_file(whole).unwrap();
    fs::remove_file(broken).unwrap();
}

/// 每一轮:随机改动,在事务没有结束时复制文件(与突然断电相同),下一轮从这个副本继续。
///
/// `long` 时先用掉许多事务编号,使后面的几轮用到第二个事务页。
fn history(page_size: u16, seed: u64, rounds: u32, long: bool) {
    let dir = Dir::new(&format!("history-{page_size}-{seed}"));
    let path = |n: u32| dir.0.join(format!("{n}.FDB"));
    new_db(&path(0), page_size);
    if long {
        let db = open(path(0).to_str().unwrap());
        use_numbers(&db, (u32::from(page_size) - 20) * 4 - 25);
        db.close().unwrap();
    }
    let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    for round in 0..rounds {
        let (now, next) = (path(round), path(round + 1));
        let text = now.to_str().unwrap();
        if r.below(3) == 0 {
            sweep(&engine().1, text).unwrap();
        }
        let db = open(text);
        let steps = r.below(5);
        work(&db, &mut r, steps);
        let tx = db.begin().unwrap();
        (0..r.below(4)).for_each(|_| step(&tx, &mut r));
        // 有时另一个事务随后提交,前面没有提交的内容也写进文件。
        if r.below(2) == 0 {
            let _ = db.exec("INSERT INTO B (ID, W) VALUES (-1, CURRENT_TRANSACTION)");
        }
        fs::copy(&now, &next).unwrap();
        drop(tx);
        db.close().unwrap();
        // 单独的随机数:不影响后面各轮。
        let mut other = Random(seed << 32 | u64::from(round) + 1);
        // 上一轮开始时的文件已经由引擎改过,再上一轮留下的才是中断时的样子。
        let old = path(round).with_extension("OLD");
        if old.exists() {
            let mut own = Random(seed << 32 | u64::from(round) << 16 | 1);
            for part in 0..3 {
                damage_states(&next, &old, page_size, &mut own, &format!("{page_size} 种子 {seed} 第 {round} 轮 {part}"));
            }
            fs::remove_file(&old).unwrap();
        }
        fs::copy(&next, next.with_extension("OLD")).unwrap();
        fs::remove_file(&now).unwrap();
        damage_and_rebuild(&next, page_size, &mut other, &format!("{page_size} 种子 {seed} 第 {round} 轮"));
        check(&next, page_size, &format!("{page_size} 种子 {seed} 第 {round} 轮"));
    }
}

/// 文件大到有两份空闲页清单,第二份在很后面。损坏的指针页、它登记的数据页,都在第二份管的范围内。
fn large(page_size: u16) {
    let dir = Dir::new(&format!("large-{page_size}"));
    let path = dir.0.join("DATA.FDB");
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", page_size, 3).unwrap();
    let covered = (u32::from(page_size) - 20) * 8;
    for sql in ["CREATE TABLE FILL (S VARCHAR(8000) CHARACTER SET NONE)", "CREATE TABLE GONE (S VARCHAR(8000) CHARACTER SET NONE)", "CREATE TABLE T (ID INTEGER, S VARCHAR(400))"] {
        db.exec(sql).unwrap();
    }
    // 每条占满一页,内容不能压缩。
    let fill = |table: &str, rows: u32| {
        let sql = format!(
            "EXECUTE BLOCK AS DECLARE I INTEGER = 0; DECLARE J INTEGER; DECLARE S VARCHAR(8000) CHARACTER SET NONE; BEGIN \
             S = ''; J = 0; WHILE (J < {}) DO BEGIN S = S || ASCII_CHAR(33 + MOD(J * 7, 90)); J = J + 1; END \
             WHILE (I < {rows}) DO BEGIN INSERT INTO {table} VALUES (:S); I = I + 1; END END",
            page_size - 400
        );
        db.exec(&sql).unwrap();
    };
    fill("FILL", covered - 700);
    fill("GONE", 300);
    db.exec("EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < 60000) DO BEGIN \
             INSERT INTO T VALUES (:I, LPAD('', 300, 'abcdefghijklmnopqrstuvwxyz' || :I)); I = I + 1; END END").unwrap();
    db.close().unwrap();
    // 删除的表的页释放了,标在第一份清单中。
    let db = open(path.to_str().unwrap());
    db.exec("DROP TABLE GONE").unwrap();
    db.close().unwrap();
    let raw = Raw::read(&path);
    let lists: Vec<u32> = raw.of_type(2);
    println!("{} 页,空闲页清单 {lists:?}", raw.count());
    assert!(lists.len() >= 2 && lists[1] == covered - 1, "{lists:?}");
    let db = open(path.to_str().unwrap());
    let list: Vec<Table> = tables(&db).into_iter().filter(|t| t.name == "T").collect();
    let good = content(&db, &list);
    db.close().unwrap();
    let raw = Raw::read(&path);
    let found = census(&mut Cursor::new(&raw.bytes), page_size).unwrap();
    let mut copy = Cursor::new(raw.bytes.clone());
    assert_eq!(rebuild(&mut copy, &found).unwrap(), (vec![], vec![]), "{found:?}");
    assert!(copy.into_inner() == raw.bytes);

    let mut bytes = raw.bytes.clone();
    let pointers = raw.pointer_pages(list[0].id);
    let late = pointers.iter().copied().find(|&p| p > covered).expect("没有在后面的指针页");
    println!("指针页 {pointers:?}");
    bytes[late as usize * raw.page_size..][..raw.page_size].fill(0);
    let mut file = Cursor::new(bytes);
    let found = census(&mut file, page_size).unwrap();
    let (rebuilt, skipped) = rebuild(&mut file, &found).unwrap();
    assert!(rebuilt.len() == 1 && rebuilt[0].pages == 1 && rebuilt[0].left == 0 && skipped.is_empty(), "{rebuilt:?} {skipped:?}");
    let damaged = dir.0.join("DAMAGED.FDB");
    fs::write(&damaged, file.into_inner()).unwrap();
    let errors = validate(damaged.to_str().unwrap());
    assert_eq!(errors.total(), 0, "{errors:?}");
    let db = open_as_salvage(damaged.to_str().unwrap());
    assert!(content(&db, &list) == good);
    db.close().unwrap();
}

/// 不是测试:由下面的测试启动,执行 `FBREPAIR_CENSUS` 中的一项工作。
#[test]
#[ignore]
fn child_process() {
    let Ok(job) = env::var("FBREPAIR_CENSUS") else { return };
    let job: Vec<&str> = job.split('|').collect();
    let n = |i: usize| job[i].parse::<u64>().unwrap();
    match job[0] {
        "history" | "states" => (n(2)..n(3)).for_each(|seed| history(n(1) as u16, seed, 12, job[0] == "states")),
        "damage" => every_damage(n(1) as u16),
        "large" => large(n(1) as u16),
        "new" => new_db(Path::new(job[1]), 4096),
        "check" => {
            check(Path::new(job[1]), 4096, job[2]);
            if job[2].ends_with('3') {
                sweep(&engine().1, job[1]).unwrap();
            }
        }
        // 一直改动数据库,直到被结束。
        "write" => {
            let (mut r, db) = (Random(n(2)), open(job[1]));
            fs::write(format!("{}.ready", job[1]), "").unwrap();
            loop {
                work(&db, &mut r, 1);
            }
        }
        other => panic!("{other}"),
    }
}

/// 同时只能有一个进程加载引擎,本进程自己不加载。
static ENGINE: Mutex<()> = Mutex::new(());

fn command(job: &str) -> Command {
    let mut c = Command::new(env::current_exe().unwrap());
    c.args(["--ignored", "--exact", "child_process", "--nocapture"]).env("FBREPAIR_CENSUS", job);
    c
}

fn run(job: &str) {
    let out = command(job).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("{text}");
    assert!(out.status.success() && text.contains("1 passed"), "{job}");
}

fn alone() -> MutexGuard<'static, ()> {
    ENGINE.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn history_4096() {
    let _alone = alone();
    run("history|4096|1|5");
}

#[test]
fn history_8192() {
    let _alone = alone();
    run("history|8192|11|15");
}

#[test]
fn history_16384() {
    let _alone = alone();
    run("history|16384|21|23");
}

/// 同样的历史,后面几轮用到第二个事务页。
#[test]
fn history_with_two_transaction_pages() {
    let _alone = alone();
    run("states|4096|31|34");
}

#[test]
fn directories_behind_the_second_list_of_free_pages_are_repaired() {
    let _alone = alone();
    run("large|4096");
}

/// 每张表有三个指针页,损坏其中一处。
#[test]
fn every_damage_is_repaired() {
    let _alone = alone();
    for page_size in [4096, 8192, 16384] {
        run(&format!("damage|{page_size}"));
    }
}

/// 时间长得多的版本。
#[test]
#[ignore = "要运行很久"]
fn long_history() {
    let _alone = alone();
    let first: u64 = env::var("FBREPAIR_SEED").map_or(100, |s| s.parse().unwrap());
    run(&format!("history|4096|{first}|{}", first + 12));
    run(&format!("history|8192|{first}|{}", first + 12));
}

/// 真正结束正在写入的进程,时间由种子决定。
#[test]
fn kill_while_writing() {
    let _alone = alone();
    let dir = Dir::new("kill");
    let path = dir.file("DATA.FDB");
    let ready = format!("{path}.ready");
    run(&format!("new|{path}"));
    let mut r = Random(env::var("FBREPAIR_SEED").map_or(77, |s| s.parse().unwrap()));
    let rounds = env::var("FBREPAIR_ROUNDS").map_or(8, |n| n.parse().unwrap());
    for round in 0..rounds {
        let mut child = command(&format!("write|{path}|{}", 1 + r.below(1 << 40))).spawn().unwrap();
        while !Path::new(&ready).exists() {
            assert!(child.try_wait().unwrap().is_none(), "提前结束");
            sleep(Duration::from_millis(20));
        }
        sleep(Duration::from_millis(r.below(1500)));
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_file(&ready).unwrap();
        run(&format!("check|{path}|结束 {round}"));
    }
}
