//! 完整的修复流程:损坏样本 → 命令行程序修复并替换 → 与损坏前的数据逐行比较。
//!
//! 不同运行目录的引擎会互相等待,所以本进程不加载引擎:造样本和比较都在子进程中进行。
#![cfg(windows)]

mod common;

use std::{
    collections::BTreeMap,
    env, fs,
    path::Path,
    process::{Command, Output},
    time::Instant,
};

use common::{
    corrupt::{inflict, Damage},
    fixture::{build, tables, FixtureOpts},
    open, Dir,
};

const DAMAGES: &[(&str, Option<Damage>)] = &[
    ("healthy", None),
    ("index", Some(Damage::IndexGarbage)),
    ("index_crash", Some(Damage::IndexCrash)),
    ("page_zeroed", Some(Damage::DataPageZeroed)),
    ("row_bad", Some(Damage::DataPageRowBad)),
    ("pointer", Some(Damage::PointerPageZeroed)),
    ("tip", Some(Damage::TipZeroed)),
    ("truncated", Some(Damage::Truncated)),
    ("dup_key", Some(Damage::DuplicateKey)),
    ("orphan", Some(Damage::OrphanForeignKey)),
    ("header", Some(Damage::HeaderZeroed)),
    ("system", Some(Damage::SystemTableZeroed)),
];

/// 不是测试:由 `child` 启动的子进程。
#[test]
#[ignore]
fn child_process() {
    let Ok(job) = env::var("FBREPAIR_CHILD") else { return };
    let (kind, dir) = job.split_once('|').unwrap();
    let dir = Path::new(dir);
    if kind == "compare" {
        let rows = |name: &str| {
            let db = open(dir.join(name).to_str().unwrap());
            tables(&db).iter().map(|t| (t.name.clone(), t.read(&db).unwrap())).collect::<BTreeMap<_, _>>()
        };
        let (good, new) = (rows("good.fdb"), rows("DATA.FDB"));
        for (table, rows) in &good {
            let new: std::collections::BTreeSet<_> = new.get(table).into_iter().flatten().map(|r| r.1).collect();
            let lost = rows.iter().filter(|r| !new.contains(&r.1)).count();
            println!("ROWS {table} 原有 {} 丢失或改变 {lost}", rows.len());
        }
        return;
    }
    let f = build(dir, FixtureOpts { rows: 2000, owner: "APPUSER".into(), ..Default::default() });
    if f.path != dir.join("DATA.FDB") {
        fs::rename(&f.path, dir.join("DATA.FDB")).unwrap();
    }
    fs::copy(dir.join("DATA.FDB"), dir.join("good.fdb")).unwrap();
    if let Some(damage) = DAMAGES.iter().find(|d| d.0 == kind).unwrap().1 {
        inflict(&dir.join("DATA.FDB"), if kind == "dup_key" { "PRODUCTS" } else { "ORDERS" }, damage);
    }
}

fn child(job: &str, dir: &Dir) -> String {
    let out = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child_process", "--nocapture"])
        .env("FBREPAIR_CHILD", format!("{job}|{}", dir.0.display()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success() && text.contains("1 passed"), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    text
}

fn cli(path: &str) -> Output {
    // 在另一台机器上运行时,由环境变量指出程序的位置。
    let exe = env::var("FBREPAIR_CLI").unwrap_or(env!("CARGO_BIN_EXE_fbrepair-cli").into());
    Command::new(exe).args(["repair", path, "--apply"]).output().unwrap()
}

fn case(kind: &str) -> (i32, String, usize) {
    let dir = Dir::new(&format!("flow-{kind}"));
    child(kind, &dir);
    let path = dir.file("DATA.FDB");
    let before = fs::read(&path).unwrap();
    let started = Instant::now();
    let out = cli(&path);
    let code = out.status.code().unwrap();
    let mut text = format!(
        "######## {kind}: 退出码 {code}, {:?}\n{}{}",
        started.elapsed(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // 无论结果如何,损坏前的原文件都必须原样保留:没有替换时是它自己,替换后是备份。
    let backup = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().path()).find(|p| {
        p.file_name().unwrap().to_str().unwrap().contains(".original-")
    });
    let kept = fs::read(backup.as_deref().unwrap_or(path.as_ref())).unwrap();
    assert!(kept == before, "原库被改动: {kind}");
    let mut lost = usize::MAX;
    if backup.is_some() || kind == "healthy" {
        let rows = child("compare", &dir);
        let rows: Vec<_> = rows.lines().filter(|l| l.contains("ROWS ")).collect();
        lost = rows.iter().map(|l| l.rsplit(' ').next().unwrap().parse::<usize>().unwrap()).sum();
        text += &rows.join("\n");
    }
    println!("{text}\n");
    (code, text, lost)
}

#[test]
fn healthy_database_is_not_replaced() {
    let (code, text, lost) = case("healthy");
    assert!(code == 0 && text.contains("Healthy") && lost == 0);
}

#[test]
fn index_damage_is_fixed_without_loss() {
    let (code, text, lost) = case("index");
    assert!(code == 0 && text.contains("Fixed") && lost == 0);
}

/// 其余样本只要求:不谎报完整修复,原库不变。
#[test]
fn other_damage_is_never_reported_as_complete() {
    let mut wrong = Vec::new();
    for (kind, _) in &DAMAGES[2..] {
        let (code, _, lost) = case(kind);
        if code == 0 && lost != 0 {
            wrong.push(*kind);
        }
    }
    assert!(wrong.is_empty(), "丢了数据却报告修复成功: {wrong:?}");
}

/// 其他程序以写方式打开着数据库时拒绝修复,不留下任何文件。
#[test]
fn database_in_use_is_refused() {
    let dir = Dir::new("flow-busy");
    child("healthy", &dir);
    let path = dir.file("DATA.FDB");
    let files = || fs::read_dir(&dir.0).unwrap().count();
    let before = files();
    let user = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let out = cli(&path);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("正在使用"));
    drop(user);
    assert_eq!(files(), before);
}
