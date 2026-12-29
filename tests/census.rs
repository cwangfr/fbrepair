//! 直接从文件清点的记录数与引擎看到的一致,不管数据库经历过什么,包括在任何时候中断。
#![cfg(windows)]

mod common;

use std::{
    collections::BTreeMap,
    env, fs,
    io::Cursor,
    path::Path,
    process::Command,
    sync::{Mutex, MutexGuard},
    thread::sleep,
    time::Duration,
};

use common::{engine, open, Dir};
use fbrepair::{
    census::census,
    fb::db::{create, sweep, Db, Transaction, Value},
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
        db.exec(&format!("CREATE TABLE {table} (ID INTEGER, S VARCHAR(400), N BLOB SUB_TYPE TEXT)")).unwrap();
    }
    db.close().unwrap();
    // 引擎的缓存改小,没有提交的内容有许多会先写进文件。
    let mut bytes = fs::read(path).unwrap();
    bytes[68..72].copy_from_slice(&60u32.to_le_bytes());
    fs::write(path, bytes).unwrap();
}

/// 随机的一步。表可能刚被删除,所以失败不要紧。
fn step(tx: &Transaction, r: &mut Random) {
    let table = TABLES[r.below(3) as usize];
    let (k, n, m) = (r.below(9000), [3, 40, 900, 6000][r.below(4) as usize], 2 + r.below(6));
    let sql = match r.below(10) {
        0..=3 => format!(
            "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < {n}) DO BEGIN INSERT INTO {table} VALUES \
             (:I + {k}, LPAD('', MOD(:I * 7, 300), 'abcdef'), CASE WHEN MOD(:I, 9) = 0 THEN 'note ' || :I END); I = I + 1; END END"
        ),
        4 | 5 => format!("UPDATE {table} SET S = LPAD('', {}, 'xyz') WHERE MOD(ID, {m}) = 0", r.below(400)),
        6 => format!("UPDATE {table} SET S = S || '+' WHERE ID < {k}"),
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
            let _ = db.exec(&format!("CREATE TABLE {table} (ID INTEGER, S VARCHAR(400), N BLOB SUB_TYPE TEXT)"));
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
    let db = open(path.to_str().unwrap());
    let tables = db.query("SELECT TRIM(RDB$RELATION_NAME), RDB$RELATION_ID FROM RDB$RELATIONS WHERE RDB$SYSTEM_FLAG = 0", &[]).unwrap();
    // 已删除的表不看:删除时中断,它的页可能还没有释放,也没有指针页指向它们。
    let mut seen = BTreeMap::new();
    for row in &tables {
        let [Value::Bytes(name), Value::Int(id)] = &row[..] else { panic!("{row:?}") };
        let name = String::from_utf8(name.clone()).unwrap();
        let Value::Int(n) = db.query(&format!("SELECT COUNT(*) FROM {name}"), &[]).unwrap()[0][0] else { panic!() };
        let get = |counts: &BTreeMap<u16, u64>| counts.get(&(*id as u16)).copied().unwrap_or(0);
        seen.insert(name, (*id, n as u64, get(&census.live), get(&census.unlinked), get(&census.broken)));
    }
    db.close().unwrap();
    println!("{label}: {seen:?}");
    let same = seen.values().all(|&(_, engine, file, unlinked, broken)| engine == file && unlinked == 0 && broken == 0);
    assert!(same, "{label}: (表号, 引擎, 文件, 没有指针, 没有旧版本) = {seen:?}\n{census:?}");
}

/// 每一轮:随机改动,在事务没有结束时复制文件(与突然断电相同),下一轮从这个副本继续。
fn history(page_size: u16, seed: u64, rounds: u32) {
    let dir = Dir::new(&format!("history-{page_size}-{seed}"));
    let path = |n: u32| dir.0.join(format!("{n}.FDB"));
    new_db(&path(0), page_size);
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
            let _ = db.exec("INSERT INTO B (ID) VALUES (-1)");
        }
        fs::copy(&now, &next).unwrap();
        drop(tx);
        db.close().unwrap();
        fs::remove_file(&now).unwrap();
        check(&next, page_size, &format!("{page_size} 种子 {seed} 第 {round} 轮"));
    }
}

/// 不是测试:由下面的测试启动,执行 `FBREPAIR_CENSUS` 中的一项工作。
#[test]
#[ignore]
fn child_process() {
    let Ok(job) = env::var("FBREPAIR_CENSUS") else { return };
    let job: Vec<&str> = job.split('|').collect();
    let n = |i: usize| job[i].parse::<u64>().unwrap();
    match job[0] {
        "history" => (n(2)..n(3)).for_each(|seed| history(n(1) as u16, seed, 12)),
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
