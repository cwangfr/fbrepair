//! 内嵌引擎文件的释放、校验和清理。
//!
//! 每次运行释放到 `%ProgramData%\FbRepair\run\<随机名>`,只有管理员和 SYSTEM 可以访问。
//! 目录中的锁文件以独占方式打开,表示"正在使用"。

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{addr_of_mut, null, null_mut},
    thread::sleep,
    time::Duration,
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_EXECUTE, GENERIC_READ, LUID},
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        AdjustTokenPrivileges, GetAce, IsWellKnownSid, LookupPrivilegeValueW, WinBuiltinAdministratorsSid,
        WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES,
        OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    },
    Storage::FileSystem::{
        CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, READ_CONTROL,
    },
    System::{
        Com::CoTaskMemFree,
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath},
};

use crate::fb::to_acp;

struct Embedded {
    /// 相对路径,以 `/` 分隔。
    name: &'static str,
    sha256: [u8; 32],
    data: &'static [u8],
}

// build.rs 生成的 `static EMBEDDED: &[Embedded]`。
include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

const LOCK_FILE: &str = "in-use.lock";
const CONF_FILE: &str = "firebird.conf";
const WORKER_FILE: &str = "fbrepair-worker.exe";
const READ_ONLY: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | GENERIC_READ | GENERIC_EXECUTE;

/// 释放出来的运行环境。Drop 时尽力删除目录。
pub struct Runtime {
    pub dir: PathBuf,
    /// 一直持有,表示目录正在使用。
    lock: Option<File>,
}

impl Runtime {
    /// 释放引擎文件,并把当前 exe 复制为 worker。
    pub fn extract() -> io::Result<Runtime> {
        Self::extract_with_worker(&env::current_exe()?)
    }

    /// 同 [`extract`](Self::extract),但由调用者指定 worker 的 exe。集成测试程序不识别 `--worker`,需要它。
    pub fn extract_with_worker(exe: &Path) -> io::Result<Runtime> {
        let run = run_dir()?;
        // 从这里开始,任何一步出错都由 Drop 删除整个目录。
        let rt = Self::create(&run)?;
        for f in EMBEDDED {
            write(&rt.dir.join(f.name), f.data)?;
        }
        write(&rt.dir.join(CONF_FILE), &engine_conf(&rt.dir)?)?;
        fs::create_dir(temp_dir(&rt.dir))?;
        fs::create_dir(lock_dir(&rt.dir))?;
        // 不用 fs::copy:它会带上只读属性,之后就删不掉了。
        let worker = fs::read(exe).map_err(|e| at(exe, e))?;
        write(&rt.worker_exe(), &worker)?;
        Ok(rt)
    }

    /// 运行目录中的 worker 程序。
    pub fn worker_exe(&self) -> PathBuf {
        self.dir.join(WORKER_FILE)
    }

    /// 创建随机命名的目录并锁定。
    fn create(run: &Path) -> io::Result<Runtime> {
        let mut last = None;
        for _ in 0..10 {
            let dir = run.join(random_id()?);
            create_dir(&dir, PRIVATE)?;
            // 另一个进程的 cleanup_stale 可能恰好在此刻抢先锁定这个新目录并把它删掉,换个名字重来即可。
            match OpenOptions::new().write(true).create_new(true).share_mode(0).open(dir.join(LOCK_FILE)) {
                Ok(lock) => return Ok(Runtime { dir, lock: Some(lock) }),
                Err(e) => {
                    let _ = fs::remove_dir(&dir);
                    last = Some(at(&dir, e));
                }
            }
        }
        Err(last.expect("循环至少执行一次"))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // worker 刚退出时,它的 exe 可能还被系统或杀毒软件短暂占用,所以重试几次。
        // 仍删不掉就留给下次启动的 cleanup_stale。
        for _ in 0..30 {
            if remove_worker(&self.dir).is_ok() {
                self.lock = None;
                if fs::remove_dir_all(&self.dir).is_ok() || !self.dir.exists() {
                    return;
                }
            }
            sleep(Duration::from_millis(100));
        }
    }
}

/// 清理以前残留的目录(程序崩溃、断电),返回清理的个数。正在使用的目录不受影响。
pub fn cleanup_stale() -> io::Result<u32> {
    let mut removed = 0;
    for entry in fs::read_dir(run_dir()?)? {
        let entry = entry?;
        let ours = entry.file_name().to_str().is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ours || !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        // 没有锁文件时创建它:这样与正在创建该目录的进程也不会冲突,双方只有一个能成功。
        let Ok(lock) = OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(dir.join(LOCK_FILE))
        else {
            continue;
        };
        // 界面进程被强制结束后,它的 worker 可能还在运行。运行中的 exe 无法删除,以此判断。
        if remove_worker(&dir).is_err() {
            continue;
        }
        drop(lock);
        if fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 校验 `dir` 中的引擎文件与编译时内嵌的完全一致。
pub(crate) fn verify(dir: &Path) -> io::Result<()> {
    let bad = |name: &str| io::Error::new(io::ErrorKind::InvalidData, format!("引擎文件已被改动: {name}"));
    for f in EMBEDDED {
        let data = fs::read(dir.join(f.name)).map_err(|e| at(&dir.join(f.name), e))?;
        if Sha256::digest(data)[..] != f.sha256 {
            return Err(bad(f.name));
        }
    }
    let conf = dir.join(CONF_FILE);
    if fs::read(&conf).map_err(|e| at(&conf, e))? != engine_conf(dir)? {
        return Err(bad(CONF_FILE));
    }
    Ok(())
}

pub(crate) fn temp_dir(dir: &Path) -> PathBuf {
    dir.join("tmp")
}

pub(crate) fn lock_dir(dir: &Path) -> PathBuf {
    dir.join("lock")
}

/// 引擎按系统代码页读取 firebird.conf。
fn engine_conf(dir: &Path) -> io::Result<Vec<u8>> {
    let mut conf = b"RootDirectory = ".to_vec();
    conf.extend(to_acp(dir.as_os_str())?);
    conf.extend(b"\nTempDirectories = ");
    conf.extend(to_acp(temp_dir(dir).as_os_str())?);
    conf.extend(b"\nUdfAccess = Restrict udf\nBugcheckAbort = 0\n");
    Ok(conf)
}

/// 各次运行共用的上级目录。返回之前已确保它是普通目录且只有管理员能写入,
/// 否则释放的文件可能被调包,清理可能经由链接删到别处。
///
/// 向系统查询 ProgramData,而不是读环境变量:普通用户可以改自己的环境变量,从而左右以管理员身份运行的本程序。
fn run_dir() -> io::Result<PathBuf> {
    let mut raw = null_mut();
    // SAFETY: raw 是有效的输出变量;返回的字符串以 0 结尾,无论成败都要用 CoTaskMemFree 释放(允许为空)。
    let base = unsafe {
        let hr = SHGetKnownFolderPath(&FOLDERID_ProgramData, 0, null_mut(), &mut raw);
        let path = (hr == 0).then(|| {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            OsString::from_wide(std::slice::from_raw_parts(raw, len))
        });
        CoTaskMemFree(raw.cast());
        path.ok_or_else(|| io::Error::other(format!("找不到 ProgramData 目录({hr:#x})")))?
    };
    shared_run_dir(Path::new(&base))
}

fn shared_run_dir(base: &Path) -> io::Result<PathBuf> {
    let app = base.join("FbRepair");
    let run = app.join("run");
    private_shared_dir(&app)?;
    private_shared_dir(&run)?;
    Ok(run)
}

fn write(path: &Path, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("文件有上级目录"))?;
    fs::write(path, data).map_err(|e| at(path, e))
}

fn remove_worker(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(WORKER_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// 给错误加上路径,便于现场排查。
fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// 所有者为管理员组,只允许管理员组和 SYSTEM 访问,不继承上级权限。
const PRIVATE: &str = "O:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";

/// 由系统分配、需用 LocalFree 释放的安全描述符。
struct SecurityDescriptor(*mut core::ffi::c_void);

impl SecurityDescriptor {
    fn new(sddl: &str) -> io::Result<Self> {
        let sddl = wide(OsStr::new(sddl));
        let mut sd = null_mut();
        // SAFETY: sddl 以 0 结尾;sd 指向有效的输出变量,成功后由 Drop 释放。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(Self(sd)) }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: 指针来自文档要求用 LocalFree 释放的函数,且只释放一次。
        unsafe { LocalFree(self.0) };
    }
}

/// 以指定权限新建目录,一步完成;已存在则报错。
fn create_dir(path: &Path, sddl: &str) -> io::Result<()> {
    let sd = SecurityDescriptor::new(sddl)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let name = wide(path.as_os_str());
    // SAFETY: name 以 0 结尾;attrs 及其安全描述符在调用期间有效。
    if unsafe { CreateDirectoryW(name.as_ptr(), &attrs) } == 0 {
        return Err(at(path, io::Error::last_os_error()));
    }
    Ok(())
}

fn random_id() -> io::Result<String> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(id.iter().map(|b| format!("{b:02x}")).collect())
}

/// 准备各次运行共用的上级目录。
///
/// 普通用户可以在 ProgramData 下抢先建好这个目录。改回权限也不安全:Windows 只在打开时检查权限,
/// 对方事先打开的句柄仍然有效。所以不可信的一律改名移开(内容保留),再新建。
fn private_shared_dir(path: &Path) -> io::Result<()> {
    for _ in 0..3 {
        match create_dir(path, PRIVATE) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            other => return other,
        }
        if is_trusted(path)? {
            return Ok(());
        }
        set_aside(path)?;
    }
    Err(at(path, io::Error::new(io::ErrorKind::AlreadyExists, "其他程序反复创建此目录")))
}

/// 把不可信的目录(或链接、文件)改成随机名。改的是条目本身,不会跟随链接。
fn set_aside(path: &Path) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".untrusted-{}", random_id()?));
    let mut result = fs::rename(path, &name);
    if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied) {
        // 目录可能设置了拒绝管理员访问的权限。还原特权可以越过它;用完恢复原状,免得 worker 继承。
        let before = set_privilege("SeRestorePrivilege", true)?;
        result = fs::rename(path, &name);
        set_privilege("SeRestorePrivilege", before)?;
    }
    result.map_err(|e| {
        let text = format!("此目录不是本工具创建的,又无法改名移开。请手动移走它再重试({e})");
        at(path, io::Error::new(e.kind(), text))
    })
}

/// 目录是否可信:是普通目录,所有者是管理员组或 SYSTEM,且此外无人有任何写入类权限。
fn is_trusted(path: &Path) -> io::Result<bool> {
    // 不跟随链接。
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let dir = match dir {
        Ok(dir) => dir,
        // 连管理员都不能读取权限,不会是本工具建的。
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
        Err(e) => return Err(at(path, e)),
    };
    let kind = dir.metadata()?.file_type();
    if kind.is_symlink() || !kind.is_dir() {
        return Ok(false);
    }
    // Wine 不保存所有者和权限,总是报告为当前用户所有。只为日常测试放行,正式版不含这一段。
    #[cfg(feature = "test-hooks")]
    if on_wine() {
        return Ok(true);
    }

    let (mut owner, mut dacl, mut sd) = (null_mut(), null_mut(), null_mut());
    // SAFETY: dir 是打开的目录句柄;输出变量都有效。owner 和 dacl 指向 sd 内部,sd 随后交给 _sd 释放。
    let err = unsafe {
        GetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if err != 0 {
        return Err(at(path, io::Error::from_raw_os_error(err as i32)));
    }
    let _sd = SecurityDescriptor(sd);
    // 没有 DACL 等于人人可写。
    if owner.is_null() || dacl.is_null() || !is_admin_sid(owner) {
        return Ok(false);
    }
    // SAFETY: dacl 非空,由系统返回,在 _sd 释放之前有效。
    let count = unsafe { (*dacl).AceCount };
    for i in 0..u32::from(count) {
        let mut ace = null_mut();
        // SAFETY: 同上;i 小于 ACE 的个数。
        if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
            return Err(at(path, io::Error::last_os_error()));
        }
        // SAFETY: GetAce 成功后 ace 指向一个完整的 ACE,开头都是 ACE_HEADER。
        match u32::from(unsafe { (*ace.cast::<ACE_HEADER>()).AceType }) {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                // SAFETY: 类型已确认;SID 从 SidStart 开始,位于该 ACE 之内。
                let (mask, sid) = unsafe { ((*ace).Mask, addr_of_mut!((*ace).SidStart).cast()) };
                // 只放行明确的只读权限,其余(包括以后新增的)一律视为可写。仅供继承的 ACE 同样检查。
                if mask & !READ_ONLY != 0 && !is_admin_sid(sid) {
                    return Ok(false);
                }
            }
            // 带条件或带对象类型的授权,本工具不会使用,不去解释。
            _ => return Ok(false),
        }
    }
    Ok(true)
}

#[cfg(feature = "test-hooks")]
fn on_wine() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    let ntdll = wide("ntdll.dll".as_ref());
    // SAFETY: 两个名字都以 0 结尾;ntdll 总是已加载。只查询函数是否存在,不调用。
    unsafe { GetProcAddress(GetModuleHandleW(ntdll.as_ptr()), "wine_get_version\0".as_ptr()).is_some() }
}

/// 管理员组或 SYSTEM。
fn is_admin_sid(sid: PSID) -> bool {
    // SAFETY: 调用者传入的都是系统返回的有效 SID。
    unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0 || IsWellKnownSid(sid, WinLocalSystemSid) != 0 }
}

/// 启用或停用本进程的一项特权,返回之前是否启用。
fn set_privilege(name: &str, enable: bool) -> io::Result<bool> {
    let name = wide(name.as_ref());
    let mut token = null_mut();
    // SAFETY: 伪句柄总是有效;token 是有效的输出变量,成功后交给 OwnedHandle 关闭。
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(token)
    };
    let mut luid = LUID { LowPart: 0, HighPart: 0 };
    // SAFETY: name 以 0 结尾;luid 是有效的输出变量。
    if unsafe { LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = if enable { SE_PRIVILEGE_ENABLED } else { 0 };
    let new = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: attributes }] };
    let mut old = TOKEN_PRIVILEGES { PrivilegeCount: 0, ..new };
    let mut len = 0;
    // SAFETY: 两个结构都只含一项特权,大小如实传入。
    let ok = unsafe {
        let size = std::mem::size_of::<TOKEN_PRIVILEGES>() as u32;
        AdjustTokenPrivileges(token.as_raw_handle(), 0, &new, size, &mut old, &mut len)
    };
    // 进程没有这项特权时,函数返回成功但错误码是 ERROR_NOT_ALL_ASSIGNED。
    let err = io::Error::last_os_error();
    if ok == 0 || err.raw_os_error() != Some(0) {
        return Err(err);
    }
    // 状态没有变化时 old 的个数为 0。
    Ok(if old.PrivilegeCount == 0 { enable } else { old.Privileges[0].Attributes & SE_PRIVILEGE_ENABLED != 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::{Mutex, MutexGuard},
    };

    /// 一个临时的"ProgramData"。特权属于整个进程,所以各测试逐个运行。
    struct Base {
        dir: PathBuf,
        _serial: MutexGuard<'static, ()>,
    }

    impl Base {
        fn new() -> Base {
            static LOCK: Mutex<()> = Mutex::new(());
            let serial = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // 经 UAC 提升的进程持有这些特权但没有启用;ssh 会话中全部已启用,会掩盖问题。
            for name in ["SeRestorePrivilege", "SeBackupPrivilege", "SeTakeOwnershipPrivilege"] {
                set_privilege(name, false).unwrap();
            }
            let dir = env::temp_dir().join(format!("base-{}", random_id().unwrap()));
            // 其中新建的链接会继承可信的权限,这样才能单独检验对链接本身的识别。
            create_dir(&dir, PRIVATE).unwrap();
            Base { dir, _serial: serial }
        }

        /// 模拟在本工具运行之前就存在的目录。权限允许时在里面放一个文件。
        fn plant(&self, name: &str, sddl: &str) -> PathBuf {
            let dir = self.dir.join(name);
            // 把别人指定为所有者需要这个特权。
            set_privilege("SeRestorePrivilege", true).unwrap();
            let created = create_dir(&dir, sddl);
            set_privilege("SeRestorePrivilege", false).unwrap();
            created.unwrap();
            let _ = fs::write(dir.join("planted.txt"), b"x");
            dir
        }

        /// 与 `name` 同级、被改名移开的条目。
        fn aside(&self, name: &str) -> Vec<PathBuf> {
            let path = self.dir.join(name);
            let prefix = format!("{}.untrusted-", path.file_name().unwrap().to_str().unwrap());
            fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(&prefix))
                .collect()
        }
    }

    #[test]
    #[ignore = "real-windows"]
    fn untrusted_directory_is_set_aside() {
        let base = Base::new();
        let admins = "D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)";
        let mut cases = vec![
            // 所有者不是管理员组:所有者总能改权限。
            format!("O:BU{admins}"),
            // 没有 DACL 等于人人可写。
            "O:BAD:NO_ACCESS_CONTROL".to_owned(),
            // ProgramData 下默认继承到的权限。
            format!("O:BA{admins}(A;OICIIO;GA;;;CO)(A;OICI;0x1200a9;;;BU)(A;CI;DCLCRPCR;;;BU)"),
            // 只作用于以后新建的内容。
            format!("O:BA{admins}(A;OICIIO;GW;;;BU)"),
        ];
        // 写数据、追加、写扩展属性、删子项、写属性、删除、改权限、改所有者、GENERIC_WRITE、GENERIC_ALL。
        for mask in ["0x2", "0x4", "0x10", "0x40", "0x100", "0x10000", "0x40000", "0x80000", "GW", "GA"] {
            cases.push(format!("O:BA{admins}(A;;{mask};;;BU)"));
        }
        for sddl in cases {
            for name in ["FbRepair", r"FbRepair\run"] {
                if name != "FbRepair" {
                    shared_run_dir(&base.dir).unwrap();
                    fs::remove_dir(base.dir.join(name)).unwrap();
                }
                let dir = base.plant(name, &sddl);
                assert!(!is_trusted(&dir).unwrap(), "{name} {sddl}");

                let run = shared_run_dir(&base.dir).unwrap_or_else(|e| panic!("{name} {sddl}: {e}"));
                assert_eq!(run, base.dir.join(r"FbRepair\run"));
                assert!(is_trusted(&base.dir.join("FbRepair")).unwrap() && is_trusted(&run).unwrap());
                assert!(!dir.join("planted.txt").exists(), "{name} {sddl}: 沿用了不可信的目录");
                let aside = base.aside(name);
                assert_eq!(aside.len(), 1, "{name} {sddl}");
                assert!(aside[0].join("planted.txt").is_file(), "{name} {sddl}: 原内容应保留");

                fs::remove_dir_all(&aside[0]).unwrap();
                fs::remove_dir_all(base.dir.join("FbRepair")).unwrap();
            }
        }
        fs::remove_dir(&base.dir).unwrap();
    }

    /// 拒绝管理员访问的目录既读不到权限,也不能直接改名。
    #[test]
    #[ignore = "real-windows"]
    fn directory_denying_administrators_is_set_aside() {
        let base = Base::new();
        base.plant("FbRepair", "O:BUD:P(D;OICI;FA;;;WD)");
        shared_run_dir(&base.dir).unwrap();
        assert!(is_trusted(&base.dir.join("FbRepair")).unwrap());
        assert_eq!(base.aside("FbRepair").len(), 1);
        // 用完要还原,worker 会继承本进程的特权。
        assert!(!set_privilege("SeRestorePrivilege", false).unwrap(), "特权没有还原");
    }

    #[test]
    #[ignore = "real-windows"]
    fn trusted_directory_keeps_its_contents() {
        let base = Base::new();
        // 管理员另外允许普通用户读取,不影响可信。
        base.plant("FbRepair", "O:SYD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICI;GRGX;;;BU)");
        for _ in 0..2 {
            let run = shared_run_dir(&base.dir).unwrap();
            fs::write(run.join("keep.txt"), b"x").unwrap();
        }
        assert!(base.dir.join(r"FbRepair\planted.txt").is_file());
        assert!(base.dir.join(r"FbRepair\run\keep.txt").is_file());
        assert!(base.aside("FbRepair").is_empty() && base.aside(r"FbRepair\run").is_empty());
        fs::remove_dir_all(&base.dir).unwrap();
    }

    #[test]
    #[ignore = "real-windows"]
    fn junction_is_not_followed() {
        let base = Base::new();
        let target = base.plant("target", PRIVATE);
        for name in ["FbRepair", r"FbRepair\run"] {
            if name != "FbRepair" {
                shared_run_dir(&base.dir).unwrap();
                fs::remove_dir(base.dir.join(name)).unwrap();
            }
            let link = base.dir.join(name);
            let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&target).output().unwrap();
            assert!(made.status.success(), "{made:?}");

            shared_run_dir(&base.dir).unwrap();
            assert!(!fs::symlink_metadata(&link).unwrap().is_symlink());
            let aside = base.aside(name);
            assert_eq!(aside.len(), 1);
            assert!(fs::symlink_metadata(&aside[0]).unwrap().is_symlink());
            let left: Vec<_> = fs::read_dir(&target).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["planted.txt"], "改动了链接的目标");

            fs::remove_dir(&aside[0]).unwrap();
            fs::remove_dir_all(base.dir.join("FbRepair")).unwrap();
        }
        fs::remove_dir_all(&base.dir).unwrap();
    }

    /// 对方占着目录、无法改名时必须停止,不能凑合使用。
    #[test]
    #[ignore = "real-windows"]
    fn stops_when_it_cannot_be_set_aside() {
        let base = Base::new();
        let dir = base.plant("FbRepair", "O:BUD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)");
        let held = File::open(dir.join("planted.txt")).unwrap();
        let err = shared_run_dir(&base.dir).unwrap_err().to_string();
        assert!(err.contains(dir.to_str().unwrap()) && err.contains("手动"), "{err}");
        assert!(!dir.join("run").exists());
        drop(held);
        fs::remove_dir_all(&base.dir).unwrap();
    }
}
