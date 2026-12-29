//! 完整的修复流程:损坏样本 → 命令行程序修复并替换 → 与损坏前的数据比较。
//!
//! 本进程不加载引擎:造样本、比较、占用引擎都在子进程中进行。
#![cfg(windows)]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    process::{Child, Command},
    sync::{Mutex, PoisonError},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{
    corrupt::{inflict, Damage, Raw},
    fixture::{build, tables, FixtureOpts},
    open, Dir,
};
use fbrepair::{fb::db::Value, rawpage::db_key};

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

fn make(kind: &str, dir: &Path) {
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
    let damage = match kind {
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
        let holder = Holder(child_command(job, &dir.0).spawn().unwrap(), dir);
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
    let code = out.status.code().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    println!("######## {}: 退出码 {code}, {:?}\n{text}", dir.0.display(), started.elapsed());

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
    Run { code, text, lost, log }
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

/// 引擎的备份经过系统索引查找字段,索引缺一项时会悄悄丢掉整个字段。
#[test]
fn objects_lost_through_system_indexes_are_reported() {
    case("lost_column", "Partial", &["CUSTOMERS.CITY"]);
    case("lost_index", "Partial", &["IX_ORDERS_ORDERED"]);
}

#[test]
fn objects_lost_by_mending_are_reported() {
    case("trigger", "Partial", &["触发器"]);
    case("procedure", "Partial", &["存储过程"]);
}

#[test]
fn hopeless_databases_fail_clearly() {
    for kind in ["pointer", "tip", "system"] {
        assert_eq!(case(kind, "Failed", &["修复失败"]).lost, None);
    }
    case("header", "", &["不是 Firebird 数据库"]);
}

#[test]
fn shadow_files_are_never_touched() {
    for kind in ["shadow_manual", "shadow_auto", "shadow_moved"] {
        case(kind, "", &["影子文件"]);
    }
}

/// 引擎陷入死循环时按没有读写来判断,不会一直等下去。
#[test]
fn endless_loop_is_stopped() {
    let run = case("loop", "Partial", &["表 ORDERS"]);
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
