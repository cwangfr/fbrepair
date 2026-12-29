# Firebird 数据库一键修复工具 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 做出单文件 `FbRepair.exe`:运维点一次按钮,完成 Firebird 2.5 数据库的诊断、修复、校验、替换和回退。

**Architecture:** 界面进程运行 `pipeline` 状态机,自身从不加载引擎。每个引擎操作由独立的 `--worker` 子进程完成,子进程从释放目录加载 `fbembed.dll`,用标准输入输出传 JSON 行。原库只读打开并锁定,所有操作针对副本,最后用同卷改名替换。

**Tech Stack:** Rust 1.77.2,目标 `i686-pc-windows-gnu`;Firebird 2.5.8 Win32 embedded;`native-windows-gui`;Docker 交叉编译,Wine 跑日常引擎测试,真实 Windows 做验收。

**Spec:** [2026-12-29-firebird-repair-tool-design.md](2026-12-29-firebird-repair-tool-design.md)

## Global Constraints

- 只产出一个 32 位 exe,必须能在 Windows 7 SP1(32/64 位)、10、11 上运行。
- 工具链固定 `1.77.2`。`Cargo.lock` 入库,所有构建加 `--locked`。
- 直接依赖版本:`native-windows-gui =1.0.13`、`windows-sys =0.59.0`、`libloading =0.8.6`、`sha2 =0.10.9`、`encoding_rs =0.8.35`、`getrandom =0.2.15`、`csv =1.3.1`、`serde`/`serde_json`(1.x)。传递依赖若要求高于 1.77 的 Rust,用 `cargo update --precise` 降级。
- 引擎文件只来自官方 `Firebird-2.5.8.27089-0_Win32_embed.zip`,构建时逐个校验 SHA-256。
- **原库永不写入、永不删除。**任何函数都不得以写权限打开原库路径;工具不得包含删除 `original.fdb` 的代码。
- 引擎只在 worker 子进程中加载。
- 恢复时始终带 `no_shadow`,**禁止使用** `no_validity`(0x0400)。
- 界面和 `报告.txt` 用中文日常用语,不出现 gfix、gbak、ODS、mend。技术细节只进 `detail.log`。
- 🟢 文案固定为"已修复,未发现数据丢失",并提示抽查最近的业务单据。
- 🟡 等待决定的时限为 30 分钟,超时按"保持原样"处理。
- 每个任务以一次提交结束,提交信息用英文祈使句。

## Review Focus

1. **路径含中文、法文重音或空格**(如 `D:\收银 系统\DATA.FDB`):2.5 引擎按系统代码页处理路径。应正常修复,不能报"找不到文件"。→ 任务 7、13
2. **数据库大于 4 GB:**32 位程序中的大小、偏移、进度不能溢出;目标盘是 FAT32 时应提前说明,不能中途失败。→ 任务 7、13
3. **法文重音和中文内容经逐表抢救后逐字节不变。**→ 任务 10
4. **方言 1 数据库,或表名含小写、空格、保留字:**抢救时不能因 SQL 语法错误漏掉整张表。→ 任务 10
5. **选中网络共享上的文件或只读文件:**网络路径提示"请在数据库所在的电脑上运行";只读文件可修复,替换后保留只读属性。→ 任务 8、13

## 文件结构

```
Cargo.toml  Cargo.lock  rust-toolchain.toml  build.rs
assets/app.rc  assets/app.manifest          管理员权限、DPI、通用控件 v6
vendor/fb258/  vendor/SHA256SUMS            引擎文件(不入库)及哈希(入库)
docker/Dockerfile  scripts/{fetch-firebird,dev}.sh
src/lib.rs
src/main.rs                 界面入口;带 --worker 时转入 worker
src/bin/fbrepair-cli.rs     命令行入口,供测试用;同样支持 --worker
src/header.rs               文件头解析
src/rawpage.rs              数据页扫描、DB_KEY 编码
src/runtime.rs              内嵌文件的释放、校验、清理
src/fb/{mod,consts,status,svc,db,sqlda}.rs   引擎 FFI
src/worker/{mod,proto,client}.rs             子进程入口、协议、父进程端
src/jobs/{diagnose,rebuild,salvage,compare}.rs   在 worker 内执行的操作
src/files.rs                锁定、复制、哈希
src/swap.rs                 替换日志、替换、断电恢复、回退
src/winsys/{service,holders,volume,site}.rs  服务、占用、磁盘、现场引擎和日志
src/verdict.rs  src/pipeline.rs  src/report.rs  src/ui.rs
tests/common/{mod,fixture,corrupt}.rs   tests/*.rs
```

不依赖 Windows 的模块(`header`、`rawpage`、`verdict`、`swap` 的决策函数、`worker::proto`、`report`)必须能在 Linux 原生编译和测试。其余用 `#[cfg(windows)]` 隔开。

## 测试命令

- `scripts/dev.sh test`:容器内原生 `cargo test --locked`,只跑纯逻辑。
- `scripts/dev.sh test-win [过滤]`:编译 `i686-pc-windows-gnu` 测试并用 Wine 运行。
- `scripts/dev.sh build`:生成 release 版 exe。
- 标 `#[ignore = "real-windows"]` 的测试只在真实 Windows 上以管理员运行。本机有 Win10、Win11 虚拟机,没有 Windows 7;启动现有虚拟机前先征得用户同意。

---

## 阶段一:技术验证(两道关卡,不通过则停下修改设计)

### Task 1: 工程骨架与交叉编译

**Files:** Create: `Cargo.toml`、`rust-toolchain.toml`、`build.rs`、`assets/*`、`docker/Dockerfile`、`scripts/dev.sh`、`src/lib.rs`、`src/main.rs`、`.gitignore`

**Interfaces:** Produces: 三条测试命令;库 crate 名 `fbrepair`;常量 `fbrepair::VERSION: &str`。

- [ ] **Step 1:** 在工作目录 `git init`,提交设计和本计划。
- [ ] **Step 2:** 写 Dockerfile:基于 `rust:1.77.2-bookworm`,加 `gcc-mingw-w64-i686`、`wine`、`wine32`(i386 架构)、`unzip`,以及 Rust 目标 `i686-pc-windows-gnu`。`dev.sh` 以当前用户身份挂载目录运行,测试运行器设为 `wine`。
- [ ] **Step 3:** `Cargo.toml` 两个 profile 都设 `panic = "abort"`(测试 profile 除外),release 设 `opt-level = "s"`、`lto = true`、`strip = true`;链接参数加 `-static-libgcc`。`build.rs` 对 Windows 目标用 `i686-w64-mingw32-windres` 编译 `app.rc`;清单为 `requireAdministrator`,但只链接进 `main.rs` 对应的 exe,测试和 CLI 不带。
- [ ] **Step 4:** 写测试 `version_is_set`:`assert_eq!(fbrepair::VERSION, "0.1.0")`,两种环境各跑一次。Expected: 均 PASS。
- [ ] **Step 5:** 检查产物。Run: `scripts/dev.sh build && i686-w64-mingw32-objdump -p <exe> | grep 'DLL Name'`(容器内)。Expected: 只有 Windows 系统 DLL,没有 `libgcc_s*`、`libwinpthread*`。
- [ ] **Step 6:** Commit。

### Task 2: 单文件释放并加载引擎(关卡 A)

**Files:** Create: `scripts/fetch-firebird.sh`、`vendor/SHA256SUMS`、`src/runtime.rs`、`src/fb/{mod,consts,status}.rs`、`tests/engine_load.rs`

**Interfaces:** Produces:
```rust
pub struct Runtime { pub dir: PathBuf }           // Drop 时尽力删除目录
impl Runtime { pub fn extract() -> io::Result<Runtime>; }
pub fn cleanup_stale() -> io::Result<u32>;         // 清理以前残留的目录
pub struct FbError { pub gds: Vec<i32>, pub text: String }
impl FbError { pub fn is_bugcheck(&self) -> bool; }  // isc_bug_check
impl Fb { pub fn load(runtime_dir: &Path) -> Result<Fb, FbError>; }
```

- [ ] **Step 1:** `fetch-firebird.sh` 下载官方 zip 并解压到 `vendor/fb258/`。首次运行生成 `SHA256SUMS` 并入库,以后只校验。保留 `fbembed.dll`、`ib_util.dll`、`icu*30.dll`、`msvc*80.dll`、`Microsoft.VC80.CRT.manifest`、`firebird.msg`、`intl/`、`udf/`、许可证文件;不要 `doc/`。
- [ ] **Step 2:** 写失败测试:
```rust
#[test] fn extract_writes_verified_files()   // dir 下存在 fbembed.dll、intl/fbintl.dll、firebird.msg、firebird.conf
#[test] fn tampered_file_is_rejected()       // 释放后改 1 字节,Fb::load 返回 Err,且 DLL 未被加载
#[test] fn cleanup_keeps_live_runtime()      // 正在使用的目录不被清理,无主目录被清理
#[test] fn engine_version_is_2_5_8()         // 服务管理器返回的版本串含 "V2.5.8.27089"
```
- [ ] **Step 3:** 实现。目录为 `%ProgramData%\FbRepair\run\<16 字节随机十六进制>`,访问控制只给 Administrators 和 SYSTEM(SDDL `D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)`)。目录内一个独占锁文件表示"正在使用"。生成的 `firebird.conf` 只含 `RootDirectory`、`TempDirectories`、`UdfAccess = Restrict udf`、`BugcheckAbort = 0`。加载前设置 `FIREBIRD`、`FIREBIRD_LOCK`、`FIREBIRD_TMP`、`FIREBIRD_MSG`,清除 `ISC_USER`、`ISC_PASSWORD`。
- [ ] **Step 4:** 当前 exe 复制进运行目录,以 `--worker selftest` 启动,输出引擎版本。
- [ ] **Step 5:** Run: `scripts/dev.sh test-win engine_load`。Expected: 4 passed。
- [ ] **Step 6(关卡):** 在**未安装 VC++ 2005 运行库**的 Windows 7 SP1 32 位、64 位和 Windows 10 上双击 exe 自检。Expected: 都输出 2.5.8。没有 Windows 7 环境时向用户索取;未验证前,不得声称支持 Windows 7。
- [ ] **Step 7:** 若 Wine 无法加载引擎,把 `dev.sh test-win` 改为在 Windows 10 虚拟机上运行,再继续。Commit。

### Task 3: 引擎服务与 SQL 封装

**Files:** Create: `src/fb/{svc,db,sqlda}.rs`、`tests/engine_api.rs`

**Interfaces:** Produces:
```rust
#[derive(Default, Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct ErrCounts { pub page: u32, pub record: u32, pub blob: u32, pub data: u32,
                       pub index: u32, pub pointer: u32, pub tip: u32 }
impl ErrCounts { pub fn total(&self) -> u32; pub fn index_only(&self) -> bool; }

// svc.rs:on_line 逐行回调服务输出
pub fn backup(fb:&Fb, db:&str, fbk:&str, opts:u32, on_line:&mut dyn FnMut(&str)) -> Result<(), FbError>;
pub fn restore(fb:&Fb, fbk:&str, db:&str, user:&str, opts:u32, on_line:&mut dyn FnMut(&str)) -> Result<(), FbError>;
pub fn bring_online(fb:&Fb, db:&str) -> Result<(), FbError>;

// db.rs
pub struct AttachOpts<'a> { pub user:&'a str, pub verify:Option<u8>, pub no_gc:bool, pub no_db_triggers:bool }
pub fn attach<'f>(fb:&'f Fb, db:&str, o:&AttachOpts) -> Result<Db<'f>, FbError>;
impl Db<'_> { pub fn err_counts(&self) -> Result<ErrCounts, FbError>;
              pub fn dialect(&self) -> Result<u16, FbError>;
              pub fn exec(&self, sql:&str) -> Result<(), FbError>;
              pub fn query(&self, sql:&str, params:&[Value]) -> Result<Vec<Vec<Value>>, FbError>; }
pub enum Value { Null, Int(i64), Double(f64), Bytes(Vec<u8>) }
```

固定常量(2.5.8 `consts_pub.h`):

| 用途 | 值 |
|---|---|
| 诊断 `isc_dpb_verify` | pages 1 \| records 2 \| no_update 16 = **19** |
| 修补 `isc_dpb_verify` | pages 1 \| records 2 \| repair 32 \| ignore 64 = **99** |
| 级别 1 备份 | no_garbage_collect 0x08 \| no_triggers 0x8000 = **0x8008** |
| 级别 2 备份 | 上值 \| ignore_checksums 1 \| ignore_limbo 2 = **0x800B** |
| 仅结构备份 | 0x8008 \| metadata_only 4 = **0x800C** |
| 恢复 | create 0x2000 \| no_shadow 0x0200 = **0x2200** |
| 仅结构恢复 | 0x2200 \| deactivate_idx 0x0100 \| metadata_only 4 = **0x2304** |
| 错误计数 | info 项 54–60,依次为 page、record、blob、data、index、pointer、tip |

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn index_only_needs_all_others_zero()  // {index:3} → true;{index:3,page:1} → false;全 0 → false
#[test] fn sql_roundtrip()          // 建库建表,插入并读回 NULL、i64、f64、含 0xE9 的 CHAR
#[test] fn backup_restore_roundtrip()  // 100 行备份恢复后仍为 100 行,on_line 至少被调用一次
#[test] fn healthy_db_has_zero_errors()// verify=19 → total()==0,且文件 SHA-256 不变
#[test] fn restore_keeps_owner()    // 用户 APPUSER 建库;以 APPUSER 恢复后所有者仍为 APPUSER
#[test] fn sql_error_is_reported()  // 语法错误返回 Err,gds 非空,text 非空,is_bugcheck()==false
```
- [ ] **Step 2:** 运行确认失败。
- [ ] **Step 3:** 实现。函数按 `extern "system"` 动态取址;连接字符集一律 `NONE`,字节原样传递;`XSQLVAR` 按 `sqlda_pub.h` 逐字段 `#[repr(C)]`。服务输出用 `isc_info_svc_line` 读到空行为止;服务结束后从状态向量取错误。
- [ ] **Step 4:** Run: `scripts/dev.sh test-win engine_api`。Expected: 6 passed。Commit。

### Task 4: 文件头与数据页解析

**Files:** Create: `src/header.rs`、`src/rawpage.rs`(单元测试写在文件内)

**Interfaces:** Produces:
```rust
pub struct Header { pub page_size:u16, pub ods_major:u16, pub ods_minor:u16, pub flags:u16,
                    pub multi_file:bool }
impl Header { pub fn parse(first_page:&[u8]) -> Result<Header, HeaderError>;
              pub fn forced_writes(&self)->bool; pub fn read_only(&self)->bool;
              pub fn shutdown(&self)->bool;      pub fn in_nbackup(&self)->bool; }
pub enum HeaderError { NotFirebird, TooShort }
pub enum Support { Full, OldOds, Unsupported(&'static str) }
pub fn support(h:&Header) -> Support;

pub fn max_records_per_page(page_size:u16) -> u64;      // (page_size - 28) / 17
pub fn db_key(relation_id:u16, record_no:u64) -> [u8;8];
/// 扫描整个文件,返回某表的候选记录号,升序去重
pub fn candidate_records(f:&mut (impl Read+Seek), page_size:u16, relation_id:u16) -> io::Result<Vec<u64>>;
```

页格式(均小端):公共页头 16 字节,首字节是页类型。文件头:页大小 @16、ODS @18(高位 0x8000 为 Firebird 标志)、flags @42、次版本 @62、可变数据 @96;其中项类型 3 表示有后续文件,0 为结束,每项为"类型、长度、数据"。flags:强制写入 0x2、只读 0x200、备份状态掩码 0xC00、关闭掩码 0x1080。数据页(类型 5):序号 @16(i32)、表号 @20(u16)、行数 @22(u16),行目录从 @24 起,每项 `offset u16, length u16`。

记录号 = `页序号 × max_records_per_page + 行号`。`db_key` 编码的是**记录号 + 1**:字节 0–1 表号,2 为 0,3 为高 8 位,4–7 为低 32 位。候选行须 offset 非 0,且记录头 flags(行内偏移 10,u16)不含 chain 2、fragment 4、blob 16。含 deleted 1 的仍是候选:删除它的事务可能没有提交,该行仍然有效;真正删除了的,按 DB_KEY 查询时没有结果。

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn parses_ods_11_2()       // 页大小 4096、版本 0x800B、次版本 2 → Support::Full
#[test] fn ods_11_1_is_old()       // → OldOds
#[test] fn rejects_ods12_multifile_nbackup()  // 各返回 Unsupported,原因文字互不相同
#[test] fn rejects_garbage_short_and_bad_page_size() // 全 0、10 字节、页大小 1000 → Err
#[test] fn max_records()           // 4096 → 239;8192 → 480;16384 → 962
#[test] fn db_key_layout()         // db_key(128,0)==[0x80,0,0,0,1,0,0,0];db_key(1,0xFFFF_FFFF)==[1,0,0,1,0,0,0,0]
#[test] fn scan_skips_non_primary_rows() // 手工页含 5 行,其中 chain、fragment、blob 各 1 → 只返回 2 个
#[test] fn scan_survives_bad_offsets()   // offset 超出页尾 → 跳过该行,不 panic
```
- [ ] **Step 2:** 运行确认失败;实现;Run: `scripts/dev.sh test`。Expected: 全部 PASS。Commit。

### Task 5: 损坏样本与 DB_KEY 抢救验证(关卡 B)

**Files:** Create: `tests/common/{mod,fixture,corrupt}.rs`、`tests/gate_dbkey.rs`

**Interfaces:** Produces:
```rust
pub fn build(dir:&Path, opts:FixtureOpts) -> Fixture;   // FixtureOpts{ rows:u32=5000, page_size:u16=4096, dialect:u8=3 }
pub struct Fixture { pub path:PathBuf, pub expected: BTreeMap<String, BTreeMap<i64,[u8;32]>> } // 表 → 主键 → 行哈希
pub enum Damage { IndexGarbage, DataPageZeroed, DataPageRowBad, PointerPageZeroed, TipZeroed,
                  Truncated, DuplicateKey, OrphanForeignKey, HeaderZeroed, SystemTableZeroed }
pub fn inflict(db:&Path, table:&str, d:Damage) -> Lost;  // Lost{ pages:Vec<u32>, rows:Option<Vec<i64>> }
```

样本库结构:`CUSTOMERS`、`PRODUCTS`(主键 `CODE CHAR(8)`,值如 `K1A2B3C4`,无 3 个以上连续相同字符,避免被压缩)、`ORDERS`(外键到前两者、`CHECK (QTY > 0)`、BLOB 备注、计算列、降序索引、NOT NULL),另有触发器加序列生成主键、一个视图、一个存储过程、名为 `"Order Line"` 的表。文本含 WIN1252 重音。

- [ ] **Step 1:** 写 `fixture` 和 `corrupt`。按页类型和表号找目标页:指针页(类型 4)表号 @26;索引页(类型 7)表号 @28、索引号 @32、层级 @33。`IndexGarbage` 只覆盖叶页 @34 以后的字节,保留页头。`DuplicateKey` 直接在数据页中把一行的 `CODE` 改成另一行的值。
- [ ] **Step 2:** 写测试,确认样本确实按预期损坏:
```rust
#[test] fn index_garbage_is_index_only()   // err_counts().index_only()
#[test] fn data_damage_is_not_index_only() // DataPageZeroed、PointerPageZeroed、TipZeroed 均为 false;打不开也算通过
```
- [ ] **Step 3(关卡):**
```rust
#[test] fn db_key_reads_every_row()     // 健康库:对每个候选记录号执行 WHERE RDB$DB_KEY = ?,结果集合 == 全表扫描
#[test] fn db_key_skips_bad_page()      // DataPageZeroed:逐个查询,每次出错后重新连接;读出的行 == 全部 − 受损页上的行
```
- [ ] **Step 4:** Run: `scripts/dev.sh test-win gate_dbkey`。Expected: 全部 PASS。若 `db_key_*` 失败,停止并向用户报告,修改设计后再继续。Commit。

---

## 阶段二:核心能力

### Task 6: worker 协议与子进程管理

**Files:** Create: `src/worker/{mod,proto,client}.rs`、`tests/worker.rs`;Modify: `src/main.rs`、`src/bin/fbrepair-cli.rs`

**Interfaces:** Produces:
```rust
#[serde(tag="job")] pub enum Job { SelfTest, Diagnose{db:String}, CountTable{db:String,table:String},
    Mend{db:String}, Backup{db:String,fbk:String,mode:BackupMode},
    Restore{fbk:String,db:String,owner:String,metadata_only:bool},
    FinishIndexes{db:String,expect_active:Vec<String>}, SalvageSchema{src:String,dst:String},
    SalvageTable{src:String,dst:String,table:String,resume_after:Option<u64>,careful:bool,rejects:String},
    SalvageFinish{src:String,dst:String}, Inventory{db:String}, Probe{db:String} }
pub enum BackupMode { Plain, IgnoreErrors, MetadataOnly }
#[serde(tag="ev")] pub enum Event { Progress{text:String,done:u64,total:Option<u64>}, Log{line:String},
    Checkpoint{record:u64}, Trying{record:u64}, Done{result:serde_json::Value}, Failed{message:String,gds:Vec<i32>,bugcheck:bool} }
pub enum Outcome { Done(serde_json::Value), Failed{message:String,bugcheck:bool,at:Position}, Crashed{exit_code:Option<i32>,at:Position}, Cancelled }
#[derive(Default)] pub struct Position { pub checkpoint:Option<u64>, pub trying:Option<u64> }   // 最后收到的两类事件
pub fn run(rt:&Runtime, job:&Job, cancel:&AtomicBool, on_event:&mut dyn FnMut(&Event)) -> Outcome;
```

- [ ] **Step 1:** 写失败测试(用仅测试编译的假任务 `Crash`、`Hang`):
```rust
#[test] fn job_and_event_roundtrip_json()
#[test] fn selftest_returns_version()
#[test] fn crash_becomes_outcome()          // 子进程 abort → Crashed,保留最后的 checkpoint
#[test] fn hang_can_be_cancelled()          // 取消后 3 秒内返回 Cancelled,子进程已不存在
#[test] fn child_dies_with_parent()         // 父进程被强制结束后,子进程随之结束
```
- [ ] **Step 2:** 实现:任务从标准输入传一行 JSON;子进程放入 `KILL_ON_JOB_CLOSE` 作业对象;不设无进度超时;启动时不弹控制台窗口。Expected: 5 passed。Commit。

### Task 7: 锁定、复制与哈希

**Files:** Create: `src/files.rs`、`tests/files.rs`

**Interfaces:** Produces:
```rust
pub struct LockedDb { /* 句柄 */ pub path:PathBuf, pub size:u64 }
impl LockedDb { pub fn open(p:&Path) -> Result<LockedDb, LockError>;
    pub fn copy_to(&self, dst:&Path, page_size:u16, cancel:&AtomicBool, on:&mut dyn FnMut(u64)) -> io::Result<CopyInfo>;
    pub fn sha256(&self) -> io::Result<String>;
    pub fn rename_to(&self, dst:&Path) -> io::Result<()>; }
pub enum LockError { InUse, NotFound, Other(io::Error) }
pub struct CopyInfo { pub sha256:Option<String>, pub bad_pages:Vec<u64> }   // 有坏页时 sha256 为 None
pub fn choose_backup_root(db:&Path) -> PathBuf;
```

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn writer_is_blocked_reader_is_not()   // 锁定期间他人写方式打开失败,读方式成功
#[test] fn in_use_is_detected()                // 他人已以写方式打开 → InUse
#[test] fn copy_is_identical_and_hashed()
#[test] fn bad_sector_becomes_zero_page()      // 注入"第 3 页读错误"的读取器 → 该页全 0,bad_pages==[3]
#[test] fn rename_keeps_lock()                 // 改名后内容不变,原路径不存在,仍不可写
#[test] fn copies_past_4gib()                  // 4 GiB+1 页的稀疏文件:大小、进度正确
#[test] fn backup_root_is_ascii()              // D:\App\DATA.FDB → D:\App\FbRepair;D:\收银 系统\DATA.FDB → D:\FbRepair
```
- [ ] **Step 2:** 实现。以 `GENERIC_READ | DELETE` 打开,只共享读;每次读 1 MiB,出错时缩小到单页,重试 3 次后填零。改名用 `SetFileInformationByHandle(FileRenameInfo)`,目标已存在时失败。
  备份根目录规则:数据库目录是纯 ASCII 时用 `<目录>\FbRepair`,否则用 `<卷根>\FbRepair`。引擎因此始终只打开 ASCII 路径。
- [ ] **Step 3:** Expected: 7 passed。Commit。

### Task 8: 替换、断电恢复与回退

**Files:** Create: `src/swap.rs`、`tests/swap.rs`

**Interfaces:** Consumes: `LockedDb`。Produces:
```rust
pub enum Stage { Working, MovingOriginal, PlacingNew, NewPlaced, Done, KeptOriginal, RolledBack }
pub struct State { pub version:u32, pub id:String, pub db_path:PathBuf, pub dir:PathBuf, pub stage:Stage,
    pub sha256:Option<String>, pub services:Vec<ServiceState>, pub verdict:Option<String> }
impl State { pub fn save(&self) -> io::Result<()>; pub fn load(dir:&Path) -> io::Result<State>; }
pub fn history() -> Vec<State>;                       // 读 %ProgramData%\FbRepair\index.json,新的在前
pub enum Recovery { Nothing, PutBack, CheckNew }
pub fn decide(stage:Stage, db_exists:bool, original_saved:bool) -> Recovery;
pub fn swap(st:&mut State, orig:LockedDb, new_db:&Path, probe:&dyn Fn(&Path)->bool) -> Result<(), SwapError>;
pub fn put_back(st:&mut State) -> io::Result<()>;
pub fn roll_back(st:&mut State) -> io::Result<PathBuf>;   // 返回 replaced-<时间>.fdb
pub fn can_adopt_later(st:&State) -> io::Result<bool>;
pub enum SwapError { ProbeFailedRestored, Io(io::Error) }
```
`ServiceState { name:String, was_running:bool }` 在此定义,任务 12 使用。

`decide` 的规则:

| 原库已在备份目录 | 原路径有文件 | 阶段 | 结果 |
|---|---|---|---|
| 否 | 任意 | 任意 | Nothing |
| 是 | 否 | 任意 | PutBack |
| 是 | 是 | Done、RolledBack | Nothing |
| 是 | 是 | 其他 | CheckNew |

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn decide_table()                  // 上表逐行
#[test] fn swap_moves_both_and_keeps_acl() // original.fdb 哈希 == 原库;新库的访问权限、只读属性 == 原库
#[test] fn failed_probe_restores_original()// probe 返回 false → 原库回到原位,哈希不变
#[test] fn crash_at_every_step()           // 在每次保存和每次改名之后各中止一次 → 按 decide 处理后原库可取回,哈希不变
#[test] fn rollback_preserves_current()    // 当前库存为 replaced-*.fdb,原库回到原位
#[test] fn late_adopt_requires_same_hash() // 原库改 1 字节 → false
```
- [ ] **Step 2:** 实现。`state.json` 用"写临时文件 → `FlushFileBuffers` → `MoveFileEx(REPLACE_EXISTING|WRITE_THROUGH)`"。中止点通过测试钩子 `fail_after: Option<u32>` 注入。
- [ ] **Step 3:** Expected: 全部 PASS。在代码中搜索 `remove_file`,确认没有任何一处能作用于 `original.fdb`。Commit。

### Task 9: 诊断与重建任务(级别 1、2)

**Files:** Create: `src/jobs/{diagnose,rebuild}.rs`、`tests/rebuild.rs`

**Interfaces:** Produces(均为 `Done.result` 的类型):
```rust
pub struct Diagnosis { pub counts:ErrCounts, pub log:Vec<String>, pub owner:Option<String>, pub shadow:bool,
    pub tables:Vec<String>, pub active_indexes:Vec<String>, pub udf_modules:Vec<String> }
pub struct IndexResult { pub failed:Vec<IndexFailure>, pub online:bool }
pub struct IndexFailure { pub table:String, pub index:String, pub constraint:Option<String>, pub reason:String }
```

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn diagnose_leaves_copy_unchanged()     // 副本 SHA-256 不变
#[test] fn diagnose_reports_owner_and_shadow()  // 所有者 APPUSER;带影子定义的库 shadow==true
#[test] fn shadow_file_untouched_by_diagnose()  // 影子文件的哈希和修改时间不变(设计中的待验证项)
#[test] fn index_garbage_level1_is_lossless()   // 恢复后各表行哈希 == expected,failed 为空
#[test] fn duplicate_key_is_reported_and_online() // failed 含 PRODUCTS 的主键;online==true;普通连接可打开
#[test] fn orphan_fk_is_reported()              // failed 含 ORDERS 的外键
#[test] fn level2_recovers_after_bad_row()      // DataPageRowBad:恢复成功,行数 < expected
#[test] fn page_size_and_forced_writes_kept()   // 8192 页、强制写入开和关各一例
#[test] fn constraints_survive_restore()        // NOT NULL 和 CHECK 在新库中仍然拒绝非法数据
```
- [ ] **Step 2:** 实现诊断:以 `verify=19` 连接取计数,再读运行目录 `firebird.log` 的新增部分;另开普通连接(不做垃圾回收、不触发数据库触发器)读系统表。所有者:`SELECT RDB$OWNER_NAME FROM RDB$RELATIONS WHERE RDB$RELATION_NAME='RDB$DATABASE'`。影子:`RDB$FILES` 中 `RDB$SHADOW_NUMBER > 0`。系统表读取失败不算诊断失败,对应字段留空。
- [ ] **Step 3:** 实现 `FinishIndexes`:找出原库有效而新库 `RDB$INDEX_INACTIVE = 1` 的索引,按"主键和唯一键 → 外键 → 其他"逐个 `ALTER INDEX … ACTIVE`,每个独立事务;随后 `bring_online`,用普通连接确认。
- [ ] **Step 4:** Expected: 9 passed。Commit。

### Task 10: 逐表抢救(级别 3)

**Files:** Create: `src/salvage.rs`、`tests/salvage.rs`;Modify: `src/repair.rs`、`src/rawpage.rs`、`src/fb/{mod,consts,db}.rs`、`src/lib.rs`、`tests/repair_flow.rs`

**Interfaces:** Consumes: `rawpage::db_key`、`fb::db`、`fb::svc`、`repair.rs` 的 `Ctx`(子进程、停顿检测、日志)。Produces:
```rust
// rawpage.rs,可在 Linux 编译和测试
pub struct PageRef { pub relation:u16, pub sequence:u32, pub page:u32 }
pub fn data_pages(f:&mut (impl Read+Seek), page_size:u16) -> io::Result<Vec<PageRef>>;  // 按 (relation, sequence, page) 升序
pub fn records_on(page:&[u8], relation:u16) -> Vec<u64>;                              // 一页上的候选记录号,升序
// fb/db.rs
pub struct Transaction / Statement 公开:预编译一次,逐行绑定、执行、读取、关闭游标
pub fn copy_blob(..)   // 从一个连接逐段复制到另一个连接,不把整个 BLOB 读入内存,保留分段或流类型
// salvage.rs
pub struct TableSalvage { pub table:String, pub copied:u64, pub unreadable:u64, pub absent:u64, pub rejected:u64,
    pub blobs_lost:u64, pub arrays_lost:bool, pub gave_up:bool }
pub struct Salvage { pub tables:Vec<TableSalvage>, pub generators_guessed:Vec<String>, pub generators_unknown:Vec<String> }
```

**何时执行:** 见设计第 5 节步骤 3。先在级别 1、2 中选出较好的一份,删除另一份,再开始,这样同时存在的文件不超过原来的空间预算。

- [ ] **Step 1:** 写失败测试(`tests/salvage.rs`,经 worker 子进程执行;测试钩子 `FBREPAIR_FORCE_SALVAGE` 跳过级别 1、2):
```rust
#[test] fn healthy_db_copies_everything()    // 各表行哈希(含 BLOB、重音字节)== expected;对象清单与原库相同
#[test] fn bad_page_loses_only_its_rows()    // 读出 == expected − Lost.rows;只丢 BLOB 的行仍在,字段为空,blobs_lost 正确
#[test] fn bugcheck_resumes_after_record()   // DataPageRowBad:只少这一条;钩子在第 1500 条崩溃 → 其余全部复制
#[test] fn endless_loop_is_skipped()         // "loop" 样本:停住的一条被跳过,其余全部复制
#[test] fn accents_and_chinese_bytes_survive() // WIN1252 'é' (0xE9)、NONE 列中的 GBK 字节、UTF8 列均不变
#[test] fn dialect1_and_quoted_names()       // 方言 1 库,以及方言 3 的 "Order Line" 表,均完整复制
#[test] fn blobs_keep_content_and_type()     // 空、超过 64 KB、流类型
#[test] fn invalid_rows_go_to_csv()          // 违反 CHECK 或 NOT NULL 的行进入 rejected.csv,不进新库,计入 rejected
#[test] fn generators_and_triggers_restored()// 序列值 == 原值;触发器启用状态 == 原状态;复制时触发器没有执行(AUDIT_LOG 行数不变)
#[test] fn duplicate_rows_never_created()    // 在提交之后、报告之前崩溃 → 无主键的 AUDIT_LOG 没有重复行
```
- [ ] **Step 2:** 结构:`BACKUP_METADATA_ONLY` 备份未经修补的新副本,`RESTORE_METADATA_ONLY` 以原所有者恢复,联机,停用 `RDB$SYSTEM_FLAG = 0` 的表触发器。CHECK 约束由系统触发器实现,保持启用。表清单取自原库(不含视图、外部表、临时表)。
- [ ] **Step 3:** 复制:
  - 子进程先扫描一次文件,把 `PageRef` 写入工作目录的 `level3.idx`;之后各次续跑读这个文件,不再扫描。逐表按 `sequence` 逐页取候选记录号,不把整张表的记录号读入内存。
  - 源连接只读、不做垃圾回收、不触发数据库触发器。`SELECT 列 FROM 表 WHERE RDB$DB_KEY = ?` 和 `INSERT` 都只编译一次。
  - 计算列(`RDB$COMPUTED_BLR` 非空)不复制;数组列写 NULL 并置 `arrays_lost`;方言 3 的标识符加双引号并转义,方言 1 不加。
  - 引擎说没有这一行时,看引擎打开副本之前的文件内容:以最新的、已提交的版本为准(写入最新版本的事务没有提交时,沿着旧版本往前找),这个版本没有删除标志、所在页没有释放的,是引擎找不到的有效记录,计入 `hidden` 并写进报告;其余(已删除、从来没有提交)计入 `absent`,只写日志。事务是否提交一律看事务页中的状态,包括早于最早的未了结事务的;状态读不出来,或者晚于文件头中的最后一个而没有标为已撤销的,算作已提交。有旧版本却找不到的,算作有效。
  - 诊断时用同样的规则清点每张表。文件中的有效记录多于 `COUNT(*)` 时,这张表缺少记录:执行级别 3,结果最高 🟡,也不算“记录数一致”。
  - 引擎报错计入 `unreadable`。BLOB 读不出时该字段写 NULL 并计入 `blobs_lost`。
  - 插入失败:磁盘写满、读写错误、bugcheck 使级别 3 整个失败;其他错误(约束、转换)把这一行写入 `rejected.csv`,计入 `rejected`。
  - **恰好一次:** 新库中建临时用的进度表,每 1000 条与数据在同一事务中更新 `(表, 最后处理的记录号, 各项计数)`。续跑从它读位置,不依赖子进程的输出。`finish` 时删除进度表。
  - 崩溃或停住后换新进程,先逐条提交并在读之前报告 `trying`,越过上次的区间后恢复批量。同一条第二次崩溃时改为不读 BLOB 再试,第三次则跳过,计入 `unreadable`。
  - 防止无限耗时:一张表崩溃超过 100 次后,每次崩溃跳过整页;此后又连续跳过 20 页,或停住 3 次,则放弃这张表的其余部分,置 `gave_up`。
- [ ] **Step 4:** 收尾:序列用 `GEN_ID(名称, 0)` 从源库读取并设置。读不到时,经 `RDB$DEPENDENCIES` 找到使用它的触发器和表;该表为单列整数主键时设为最大值,记入 `generators_guessed`,否则记入 `generators_unknown`。然后恢复触发器状态、删除进度表、执行现有的 `finish`(原库有效的索引全部启用,建不成的列入报告)。
- [ ] **Step 5:** 接入 `repair.rs`:级别 3 的结果同样做清单比较和完整校验,按记录总数与已有结果比较,结果最高 🟡。报告列出每张受影响表的读不出、被拒、留空的数量,以及猜测或未知的序列;只要有一项不为 0 就写明。级别 3 每 2 秒报告一次"正在抢救表 X(第 n 张,共 m 张):已复制 k 条"。取消后删除整个工作目录,只剩原库。
- [ ] **Step 6:** 更新 `tests/repair_flow.rs`:`page_zeroed`、`row_bad`、`truncated`、`loop` 的丢失行数不得多于现在;`pointer` 由 Failed 变为 Partial,其余各表一行不少;`system`、`header`、`tip` 仍为 Failed。Expected: `salvage` 10 passed,其他测试全部通过。Commit。

### Task 10A: 重建指针页

指针页是一张表的数据页目录。目录损坏时数据页往往完好,引擎却看不到其中的记录。

**Files:** Create: `src/pointer.rs`;Modify: `src/census.rs`、`src/salvage.rs`、`src/repair.rs`、`src/lib.rs`、`tests/common/corrupt.rs`、`tests/repair_flow.rs`、`tests/salvage.rs`

**Interfaces:** Consumes: `census` 中的事务状态、已释放页和未登记页的判断,`rawpage` 的页解析。Produces:
```rust
// pointer.rs,不经过引擎,可在 Linux 编译和测试
pub struct Rebuilt { pub relation:u16, pub pages:u32, pub slots:u32, pub left:u32, pub gaps:u32 }   // 重建的指针页数、改正的登记项数、留空的位置、找不到数据页的位置
pub struct Skipped { pub relation:u16, pub reason:String }
pub fn rebuild(f:&mut (impl Read+Write+Seek), census:&Census) -> io::Result<(Vec<Rebuilt>, Vec<Skipped>)>;
```

- [ ] **Step 1:** 写失败测试。各样本用 4096 和 8192 两种页大小;"完整"指修复后的行 == expected,且没有重复行:
  - 单个指针页清零;多个指针页中的第一个、中间一个、最后一个清零;指针页被其他类型的页覆盖。
  - 有效的指针页中:一项为空(`hidden_page`)、一项指向其他表的页、同一数据页登记两次、`ppg_count` 过小。
  - 看不到的页上只有 BLOB 数据:BLOB 内容完整。
  - 上述损坏与未提交的 UPDATE、DELETE 同时存在:被删改的行保持提交过的版本。
  - 不得改动任何字节:正常库、删过大量记录、删表后重建、被中断的插入和 DROP TABLE。
- [ ] **Step 2:** 只在级别 3 的副本上进行,在引擎打开副本之前;只处理用户表。每张表的指针页取自 `RDB$PAGES`(直接解析页面)和 `ppg_next` 链。应有的登记项由数据页自己的 `(relation, sequence)` 得出。
  - 登记项为空、指向的页不属于这张表或序号不符:有对应的数据页时改正,没有则清空。
  - 不登记已释放的页;未登记且没有有效记录或 BLOB 的页不处理(被中断的插入会留下这种页)。
  - 两个数据页有相同的 `(relation, sequence)`:保留指针页已正确登记的那个;内容完全相同时用哪一个都行;否则不猜测,只把这个位置留空并写入报告,其余的照样重建。
  - 记录的状态有三种:已提交、未提交、无法判断(事务页读不出来或是旧的内容,或编号大于文件头中最后一个而事务页没有结果)。含有无法判断的记录的页不登记,这些记录单独计数,不算找回也不算丢失,也不参与各级别的比较。
  - 登记的页中有早于文件头 @28、又已撤销的记录时要减小 @28;但完好的表中也有这样的记录时,说明事务页不可信,不能减小,这些页不登记。编号大于文件头中最后一个(@36)时,先在副本中改正它,否则引擎会再次使用那些编号。
  - `RDB$PAGES` 中找不到该表的指针页、指针页的位置无法确定时,放弃这张表并写入报告。
- [ ] **Step 3:** 诊断时统计每张表被重复登记的数据页上的有效记录数。引擎会把这些记录读两次,所以比较级别 1、2、3 的结果时先减去它们,并在报告中写明采用的新库是否含有重复记录。
- [ ] **Step 4:** 报告:只改正了登记项、并且全部找回的表写"目录损坏,已重建,记录已找回";重建了整个指针页的,说明损坏的数据页上的记录无法计数;诊断的条数改写为"引擎读出 N 条,另有至少 H 条在文件中却找不到",重复登记时也不会写错。结果仍最高 🟡。
- [ ] **Step 5:** `repair_flow` 的 `pointer`、`hidden_page`、`hidden_and_pointer` 样本一行不少;其他样本的丢失数不多于现在。Expected: 全部 PASS。Commit。

### Task 11: 校验与结果判定

**Files:** Create: `src/jobs/compare.rs`、`src/verdict.rs`(含单元测试)、`tests/compare.rs`

**Interfaces:** Produces:
```rust
pub struct Inventory { pub objects:BTreeMap<String,u32>, pub generators:BTreeMap<String,i64> }
pub type Baseline = BTreeMap<String, Option<u64>>;       // None = 读不完
pub enum Level { One, Two, Three }
pub struct Evidence { pub diag:ErrCounts, pub bad_pages:u32, pub level:Level, pub new_db_errors:u32,
    pub index_failures:Vec<IndexFailure>, pub count_diffs:Vec<(String,Option<u64>,u64)>,
    pub object_diffs:Vec<String>, pub generator_issues:Vec<String>, pub rejected:u64, pub engine_ok:bool }
pub struct Reason { pub table:Option<String>, pub text:String }   // text 是给运维看的中文
pub enum Verdict { Healthy, Fixed, Partial{reasons:Vec<Reason>, can_adopt:bool}, Failed }
pub fn judge(e:Option<&Evidence>) -> Verdict;
pub fn better(two:&[(String,u64)], three:&[(String,u64)]) -> Level;   // 总数多者胜,相同取 Two
```

- [ ] **Step 1:** 写 `judge` 的失败测试,每行一个用例:

| 输入 | 期望 |
|---|---|
| 诊断全 0、级别 1、无差异 | Healthy |
| 只有 index 错误、级别 1、无差异 | Fixed |
| 上一行,但 page / record / blob / data / pointer / tip 任一为 1(6 例) | Partial, can_adopt=true |
| 级别 2 或级别 3,其余全部正常(2 例) | Partial |
| 有索引失败 / 坏扇区 / 行数差异 / 未知表 / 对象差异 / 序列问题 / 被拒记录(各 1 例) | Partial |
| `engine_ok=false`,只有 index 错误 | Partial, can_adopt=false |
| `engine_ok=false`,诊断全 0 | Healthy |
| `new_db_errors=1`,或 `None` | Failed |

- [ ] **Step 2:** 写引擎测试:`baseline_uses_unmended_copy`(DataPageRowBad 经级别 2 后,`count_diffs` 非空);`unreadable_table_is_none`;`inventory_matches_after_level1`。
- [ ] **Step 3:** 实现。诊断的 `page` 计数包含"孤立页",这类错误也按 🟡 处理,不做例外:孤立页可能意味着指针丢失。基准计数每表一个 `CountTable` 任务,崩溃或出错即为 `None`,然后换新进程继续下一张表。
- [ ] **Step 4:** Run 两套测试。Expected: 全部 PASS。Commit。

### Task 12: Windows 环境检查

**Files:** Create: `src/winsys/{service,holders,volume,site}.rs`、`tests/winsys.rs`

**Interfaces:** Produces:
```rust
pub fn firebird_services() -> Vec<ServiceState>;              // Guardian 排在 Server 之前
pub fn stop(list:&[ServiceState]) -> Result<(), String>;
pub fn restore(list:&[ServiceState]) -> Vec<String>;          // 返回未能启动的服务
pub struct Holder { pub pid:u32, pub name:String, pub exe:Option<PathBuf> }
pub fn holders(db:&Path) -> Vec<Holder>;                      // Restart Manager
pub struct VolumeInfo { pub free:u64, pub fat32:bool, pub remote:bool }
pub fn volume(p:&Path) -> io::Result<VolumeInfo>;
pub fn space_needed(db_size:u64) -> u64;                      // 4 × 大小 + 500 MiB
pub enum SiteEngine { V25, Older, Unknown }
pub fn site_engine(db:&Path, holders:&[Holder]) -> SiteEngine;
pub fn site_first_error(db:&Path, holders:&[Holder]) -> Option<String>;
pub fn copy_udfs(modules:&[String], site_dirs:&[PathBuf], runtime:&Path) -> Vec<String>;  // 返回缺失的模块
pub fn find_databases() -> Vec<(PathBuf,u64,SystemTime)>;
```

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn space_formula()              // 1 GiB → 4 GiB + 500 MiB;u64 大值不溢出
#[test] fn first_error_from_log()       // 样本日志含两次 bugcheck → 返回该库的首个内部错误,而非 "can't continue after bugcheck"
#[test] fn log_for_other_db_is_ignored()
#[test] fn udf_64bit_is_missing()       // 64 位 DLL 计入缺失,32 位 DLL 被复制
#[test] fn find_skips_security_and_backups()   // 排除 security2.fdb、FbRepair 目录和非 Firebird 文件
#[test] fn unc_path_is_remote()
#[test] #[ignore="real-windows"] fn holders_names_process()
#[test] #[ignore="real-windows"] fn services_stop_and_restore()  // 需已装 Firebird 2.5 服务;原先停止的服务仍为停止
```
- [ ] **Step 2:** 实现。服务按名称前缀 `FirebirdGuardian`、`FirebirdServer` 枚举。现场引擎版本依次查:占用进程的 exe 目录、服务程序目录、数据库目录中 `fbserver.exe`、`fb_inet_server.exe`、`fbembed.dll`、`fbclient.dll` 的文件版本;2.5.x 为 `V25`,更低为 `Older`,查不到或互相矛盾为 `Unknown`。安装目录从注册表 `SOFTWARE\Firebird Project\Firebird Server\Instances` 取,32 位和 64 位视图都查。全盘查找在后台线程进行,跳过 `Windows` 和重解析点。
- [ ] **Step 3:** Expected: 6 passed, 2 ignored。Commit。

---

## 阶段三:流程、报告与界面

### Task 13: 流程状态机

**Files:** Create: `src/pipeline.rs`、`tests/pipeline.rs`

**Interfaces:** Consumes: 任务 2–12。Produces:
```rust
pub enum UiEvent { Step(Step), Progress{text:String,done:u64,total:Option<u64>},
    AskClose{services:Vec<String>,programs:Vec<String>}, StillInUse(Vec<String>), AskWorkDir{needed:u64,free:u64},
    AskAdopt{reasons:Vec<Reason>,can_adopt:bool,deadline:Instant}, SwapStarted, Finished(Summary) }
pub enum Step { Check, Copy, Repair, Verify, Replace }
pub enum Answer { Yes, No, Dir(PathBuf), Retry }
pub trait Host { fn emit(&self, e:UiEvent); fn ask(&self, e:UiEvent) -> Answer; }
pub struct Summary { pub verdict:Verdict, pub replaced:bool, pub dir:PathBuf, pub failed_services:Vec<String>, pub stopped:Option<String> }
pub fn run(db:&Path, host:&dyn Host, cancel:&AtomicBool) -> Summary;   // stopped 有值表示未进行修复及其原因
pub fn recover_on_start(host:&dyn Host) -> Vec<Summary>;
```

- [ ] **Step 1:** 用脚本化 `Host` 写失败测试,每个样本都断言**原库内容可取回且 SHA-256 不变**:

| 测试 | 断言 |
|---|---|
| `healthy_is_not_replaced` | Healthy,`replaced == false` |
| `index_damage_auto_replaced` | Fixed,`replaced == true`,行哈希 == expected |
| `duplicate_key_stops_at_level1` | Partial,没有执行级别 2、3 |
| `data_damage_never_green` | DataPageZeroed、DataPageRowBad、PointerPageZeroed、TipZeroed、Truncated 都不是 Healthy 或 Fixed |
| `best_of_two_and_three` | DataPageRowBad 同时执行级别 2 和 3,采用行数更多者 |
| `dead_header_or_schema_is_red` | HeaderZeroed 给出 `stopped` 原因;SystemTableZeroed 为 Failed;原库均保持原位 |
| `keep_original_is_default` | 时限到期 → `replaced == false`,`restored.fdb` 保留 |
| `cancel_each_step` | 每一步取消后:中间文件已删除,服务已恢复 |
| `disk_full_leaves_original` | 注入写满错误 → `stopped` 有值,中间文件已清理 |
| `old_ods_without_v25_cannot_adopt` | OldOds + Unknown → `can_adopt == false` |
| `chinese_path_with_space` | `收银 系统\DATA.FDB` 完整修复并替换 |
| `fat32_over_4gib_is_refused` | 注入 `VolumeInfo{fat32:true}` 且库大于 4 GiB → 复制前就给出 `stopped` 原因 |
| `network_path_is_refused` | `stopped` == "请在数据库所在的电脑上运行" |

- [ ] **Step 2:** 实现,顺序严格按设计第 5 节。用守卫对象保证任何退出路径都会恢复服务、删除 `work.fdb`。替换开始后忽略取消。🟡 等待期间继续持有 `LockedDb`。原路径含非 ASCII 字符时,`Probe` 的路径按系统代码页转换;无法往返转换时,只在改名前对新库做引擎探测,改名后核对文件头和大小。
- [ ] **Step 3:** `recover_on_start`:遍历 `history()`,按 `decide` 处理。`PutBack` 自动执行。`CheckNew` 先探测:正常则标记 Done;异常则询问用户,同意后 `roll_back`。之后恢复 `State.services`。
- [ ] **Step 4:** Expected: 13 passed。Commit。

### Task 14: 命令行与强制中断测试

**Files:** Create: `src/bin/fbrepair-cli.rs`(完善)、`tests/kill_matrix.rs`

**Interfaces:** Produces: `fbrepair-cli <数据库> [--adopt|--keep] [--json]`、`--recover`、`--history`、`--rollback <id>`。退出码:0 健康或已修复,1 部分修复,2 失败,3 未执行。

- [ ] **Step 1:** 写测试 `kill_anywhere_is_recoverable`:对 IndexGarbage 和 DataPageRowBad,在每个 `UiEvent` 之后以及随机 30 个时间点强制结束整个进程树,再运行 `--recover`。断言:原库内容可在原路径或 `original.fdb` 找到,SHA-256 一致;原路径上有一个能打开的数据库。
- [ ] **Step 2:** 实现,跑通。Commit。

### Task 15: 报告与诊断包

**Files:** Create: `src/report.rs`(含单元测试)

**Interfaces:** Produces: `pub fn write(s:&Summary, e:Option<&Evidence>, ctx:&ReportCtx) -> io::Result<PathBuf>`;`pub struct ReportCtx { pub db:PathBuf, pub first_error:Option<String>, pub forced_writes:bool, pub backup_bytes:u64, pub missing_udfs:Vec<String> }`。

- [ ] **Step 1:** 写失败测试:
```rust
#[test] fn fixed_uses_exact_wording()   // 含 "已修复,未发现数据丢失" 和 "请抽查最近的业务单据"
#[test] fn partial_lists_tables()       // 每个受影响的表都有"原有 / 救回 / 丢失",未知写"无法确认"
#[test] fn no_jargon()                  // 四种结果的报告都不含 gfix、gbak、ODS、mend、SYSDBA(不分大小写)
#[test] fn prevention_section()         // 关闭强制写入时有提示;始终含硬盘、UPS、勿复制使用中的数据库三条
#[test] fn failed_bundle_has_no_data()  // 诊断包含报告、日志、state.json,不含数据库、fbk、rejected.csv
```
- [ ] **Step 2:** 实现。`报告.txt` 用 UTF-8 带 BOM 和 CRLF,旧版记事本可读。诊断包是同目录下的 `诊断包` 文件夹。Commit。

### Task 16: 图形界面

**Files:** Create: `src/ui.rs`;Modify: `src/main.rs`

**Interfaces:** Consumes: `pipeline::{run, recover_on_start, Host}`、`find_databases`、`swap::{history, roll_back, can_adopt_later}`。

- [ ] **Step 1:** 按设计第 4 节的布局实现单窗口。流程在后台线程,用 `nwg::Notice` 和通道传递事件;`Host::ask` 阻塞后台线程,等待界面应答。用命名互斥量 `Global\FbRepair` 保证单实例,再次启动时把已有窗口带到前台。
- [ ] **Step 2:** 交互规则:
  - 启动先执行 `recover_on_start`,再后台查找数据库,默认选中最近修改的一个。支持浏览和拖放。
  - 确认框只出现一次,列出要停止的服务和需手动关闭的程序,按钮为"继续"和"取消"。仍有程序占用时显示程序名和"重试"。
  - 🟡 界面列出受影响的表和剩余时间,默认按钮是"保持原样"。`can_adopt == false` 时不显示采用按钮,改为"需要技术人员处理"。
  - 当前步骤显示已用时间;超过 10 秒没有进度事件时,改为显示子进程的累计磁盘读写量,不自动终止。
  - 替换阶段禁用取消和关闭窗口。
  - 有服务未能重新启动时,在结果上方以醒目文字列出服务名。
  - "恢复到修复前…"列出历次记录,确认框含原文:"修复后新录入的数据不在旧库里,但已另行保留。"可以事后采用的 🟡 记录显示"使用修复后的数据库"。
- [ ] **Step 3:** 在 Windows 10 上手工检查:四种结果各走一遍;修复 1 GB 库期间拖动窗口不卡顿;100% 和 150% 缩放下文字不截断;触发 bugcheck 的样本不导致界面退出。每项截图存 `docs/ui-check/`。Commit。

---

## 阶段四:交付

### Task 17: 验收、签名与操作说明

**Files:** Create: `docs/操作说明.md`、`docs/验收记录.md`、`scripts/release.sh`

- [ ] **Step 1:** `release.sh`:全部测试通过后构建,输出 `dist/FbRepair.exe` 和 SHA-256。提供 `SIGN_CMD` 环境变量时签名,否则打印"未签名,可能被杀毒软件误报"。
- [ ] **Step 2:** 在干净的 Windows 7 SP1 32 位、64 位、Windows 10、11 上,只复制一个 exe,逐条执行设计第 9 节的 8 条验收标准和两个 `real-windows` 测试,结果写入验收记录。未执行的写"未验证"。
- [ ] **Step 3:** 若用户提供了真实的现场损坏库,用其副本执行并记录。该库不入 git。
- [ ] **Step 4:** 写一页操作说明:何时使用、三步操作、四种结果各该做什么、如何恢复到修复前、何时联系技术人员。关于对话框给出许可证文件和 Firebird 源码链接。Commit。

## 现状(第一版交付后)

第一版把流程直接写在 `src/repair.rs` 和 `src/gui.rs` 中,没有按任务 6–16 的模块划分。已有的不重写,后续任务只补缺少的部分:

| 任务 | 已有 | 还缺 |
|---|---|---|
| 6 子进程 | 全部(停顿检测代替"不设超时") | — |
| 7 锁定与复制 | 锁定、复制 | 坏扇区按页填零;非 ASCII 目录时改用卷根下的工作目录 |
| 8 替换 | 替换、失败时换回 | 断电恢复、回退到修复前、历次记录 |
| 9 级别 1、2 | 全部,含 sweep 重试 | — |
| 11 判定 | 全部,含对象清单和系统索引检查 | — |
| 12 Windows 环境 | 磁盘空间、单实例 | 服务停止和恢复、占用程序、查找数据库、UDF 复制、旧格式的现场引擎判断 |
| 13、14 流程与中断测试 | 主流程、取消 | 服务守卫、强制中断测试 |
| 15 报告 | 文字报告 | 诊断包、预防建议 |
| 16 界面 | 选择文件、进度、结果 | 数据库列表、回退入口、等待时限 |
| 17 验收 | — | 全部 |

## 执行前需要用户提供

1. Windows 7 SP1 安装镜像或虚拟机(任务 2 的关卡和任务 17)。没有它可以先开发,但不能声称支持 Windows 7。
2. 允许启动现有的 Windows 10 / 11 虚拟机。
3. 可选:真实损坏库的副本、代码签名证书、现场 Firebird 版本。
