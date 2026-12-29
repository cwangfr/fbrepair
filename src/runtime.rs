//! 内嵌引擎文件的释放、校验和清理。
//!
//! 每次运行释放到 `%ProgramData%\FbRepair\run\<随机名>`,只有管理员和 SYSTEM 可以访问。
//! 目录中的锁文件以独占方式打开,表示"正在使用"。

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{ffi::{OsStrExt, OsStringExt}, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread::sleep,
    time::Duration,
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
    System::Com::CoTaskMemFree,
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
            let mut id = [0u8; 16];
            getrandom::getrandom(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
            let dir = run.join(id.iter().map(|b| format!("{b:02x}")).collect::<String>());
            create_private_dir(&dir)?;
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
/// 否则释放可能被调包,清理可能经由链接删到别处。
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
    let app = PathBuf::from(base).join("FbRepair");
    let run = app.join("run");
    secure_shared_dir(&app)?;
    secure_shared_dir(&run)?;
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

/// "所有者为管理员组,只允许管理员组和 SYSTEM 访问,不继承上级权限"。
struct PrivateDescriptor(*mut core::ffi::c_void);

impl PrivateDescriptor {
    fn new() -> io::Result<Self> {
        let sddl = wide(OsStr::new("O:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"));
        let mut sd = null_mut();
        // SAFETY: sddl 以 0 结尾;sd 指向有效的输出变量,成功后由 Drop 释放。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(Self(sd)) }
    }
}

impl Drop for PrivateDescriptor {
    fn drop(&mut self) {
        // SAFETY: 指针来自上面的转换函数,文档要求用 LocalFree 释放,且只释放一次。
        unsafe { LocalFree(self.0) };
    }
}

/// 新建只有管理员和 SYSTEM 能访问的目录;已存在则报错。
fn create_private_dir(path: &Path) -> io::Result<()> {
    let sd = PrivateDescriptor::new()?;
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

/// 准备各次运行共用的上级目录。
///
/// 普通用户默认可以在 ProgramData 下建目录。若有人抢先建好并成为所有者,就能替换我们释放的文件,
/// 所以已存在时要把所有者和权限改回来。
fn secure_shared_dir(path: &Path) -> io::Result<()> {
    match create_private_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        other => return other,
    }
    // 打开目录本身而不是链接的目标,后续操作都通过这个句柄,中途无法被调包。
    let dir = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| at(path, e))?;
    let kind = dir.metadata()?.file_type();
    if kind.is_symlink() || !kind.is_dir() {
        return Err(at(path, io::Error::new(io::ErrorKind::InvalidData, "应为普通目录")));
    }

    let sd = PrivateDescriptor::new()?;
    let (mut owner, mut dacl) = (null_mut(), null_mut());
    let (mut present, mut defaulted) = (0, 0);
    // SAFETY: sd 有效;取出的 owner 和 dacl 指向 sd 内部,在 sd 释放之前使用;dir 是打开的目录句柄。
    let err = unsafe {
        GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted);
        GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted);
        SetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            null_mut(),
            dacl,
            null(),
        )
    };
    if err != 0 {
        return Err(at(path, io::Error::from_raw_os_error(err as i32)));
    }
    Ok(())
}
