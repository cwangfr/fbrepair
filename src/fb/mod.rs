//! `fbembed.dll` 2.5.8 的 FFI。只在 worker 子进程中使用。

pub mod consts;
pub mod db;
mod sqlda;
mod status;
pub mod svc;

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    mem::ManuallyDrop,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

use libloading::os::windows::{Library, LOAD_WITH_ALTERED_SEARCH_PATH};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_UNICODE_TRANSLATION, HMODULE, MAX_PATH},
    Globalization::{
        GetACP, MultiByteToWideChar, WideCharToMultiByte, CP_ACP, CP_UTF8, WC_ERR_INVALID_CHARS, WC_NO_BEST_FIT_CHARS,
    },
    Storage::FileSystem::{GetDriveTypeW, GetFullPathNameW},
    System::{
        LibraryLoader::GetModuleFileNameW, ProcessStatus::K32EnumProcessModules, Threading::GetCurrentProcess,
        WindowsProgramming::DRIVE_REMOTE,
    },
};

use crate::runtime;
use consts::*;
pub use status::FbError;
use sqlda::XSqlda;
use status::StatusVector;

/// 已加载的引擎。
pub struct Fb {
    api: Api,
    /// 一旦加载就不再卸载:引擎的后台线程可能还在运行其中的代码。
    _lib: ManuallyDrop<Library>,
}

/// 连接、事务、语句、BLOB、服务的句柄。0 表示没有。
type Handle = u32;

/// `ISC_TEB`
#[repr(C)]
struct Teb {
    db: *mut Handle,
    tpb_len: i32,
    tpb: *const u8,
}

type DescribeFn = unsafe extern "system" fn(*mut isize, *mut Handle, u16, *mut XSqlda) -> isize;

/// 声明用到的引擎函数,加载时一次取齐全部地址。
macro_rules! api {
    ($($name:ident: $signature:ty;)*) => {
        struct Api { $($name: $signature,)* }

        impl Api {
            /// SAFETY: `lib` 必须是 2.5.8 的 fbembed.dll,并且一直保持加载。
            unsafe fn resolve(lib: &Library) -> Result<Api, FbError> {
                Ok(Api { $($name: *lib.get::<$signature>(stringify!($name).as_bytes()).map_err(|e| {
                    FbError::ours(format!("fbembed.dll 缺少函数 {}: {e:?}", stringify!($name)))
                })?,)* })
            }
        }
    };
}

// 签名与 2.5.8 的 ibase.h 一致。
api! {
    fb_interpret: status::FbInterpret;

    isc_service_attach: unsafe extern "system" fn(*mut isize, u16, *const u8, *mut Handle, u16, *const u8) -> isize;
    isc_service_detach: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;
    isc_service_start: unsafe extern "system" fn(*mut isize, *mut Handle, *mut Handle, u16, *const u8) -> isize;
    isc_service_query: unsafe extern "system" fn(
        *mut isize, *mut Handle, *mut Handle, u16, *const u8, u16, *const u8, u16, *mut u8,
    ) -> isize;

    isc_attach_database: unsafe extern "system" fn(*mut isize, i16, *const u8, *mut Handle, i16, *const u8) -> isize;
    isc_create_database: unsafe extern "system" fn(
        *mut isize, u16, *const u8, *mut Handle, u16, *const u8, u16,
    ) -> isize;
    isc_detach_database: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;
    isc_database_info: unsafe extern "system" fn(*mut isize, *mut Handle, i16, *const u8, i16, *mut u8) -> isize;

    // isc_start_transaction 是可变参数函数,改用这个。
    isc_start_multiple: unsafe extern "system" fn(*mut isize, *mut Handle, i16, *const Teb) -> isize;
    isc_commit_transaction: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;
    isc_rollback_transaction: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;

    isc_dsql_allocate_statement: unsafe extern "system" fn(*mut isize, *mut Handle, *mut Handle) -> isize;
    isc_dsql_prepare: unsafe extern "system" fn(
        *mut isize, *mut Handle, *mut Handle, u16, *const u8, u16, *mut XSqlda,
    ) -> isize;
    isc_dsql_describe: DescribeFn;
    isc_dsql_describe_bind: DescribeFn;
    isc_dsql_execute: unsafe extern "system" fn(*mut isize, *mut Handle, *mut Handle, u16, *mut XSqlda) -> isize;
    isc_dsql_fetch: DescribeFn;
    isc_dsql_free_statement: unsafe extern "system" fn(*mut isize, *mut Handle, u16) -> isize;

    isc_open_blob: unsafe extern "system" fn(*mut isize, *mut Handle, *mut Handle, *mut Handle, *const i64) -> isize;
    isc_get_segment: unsafe extern "system" fn(*mut isize, *mut Handle, *mut u16, u16, *mut u8) -> isize;
    isc_close_blob: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;
    isc_cancel_blob: unsafe extern "system" fn(*mut isize, *mut Handle) -> isize;
    isc_create_blob2: unsafe extern "system" fn(
        *mut isize, *mut Handle, *mut Handle, *mut Handle, *mut i64, i16, *const u8,
    ) -> isize;
    isc_put_segment: unsafe extern "system" fn(*mut isize, *mut Handle, u16, *const u8) -> isize;
    isc_blob_info: unsafe extern "system" fn(*mut isize, *mut Handle, i16, *const u8, i16, *mut u8) -> isize;
}

impl Fb {
    /// 校验 `runtime_dir` 中的全部引擎文件,然后加载其中的 `fbembed.dll`。
    ///
    /// 同时使用引擎的进程必须共用一个 `runtime_dir`:锁目录不同时,先连接过数据库的进程结束之前,
    /// 后一个进程会一直停在第一次连接上(在 Wine 和 Windows 10 上实测),即使两者打开的是不同的数据库。
    pub fn load(runtime_dir: &Path) -> Result<Fb, FbError> {
        if !runtime_dir.is_absolute() {
            return Err(FbError::ours(format!("运行目录必须是绝对路径: {}", runtime_dir.display())));
        }
        runtime::verify(runtime_dir)?;

        // 必须在加载之前设置:引擎和它的 C 运行库在加载时读取环境变量。
        env::set_var("FIREBIRD", runtime_dir);
        env::set_var("FIREBIRD_MSG", runtime_dir);
        env::set_var("FIREBIRD_LOCK", runtime::lock_dir(runtime_dir));
        env::set_var("FIREBIRD_TMP", runtime::temp_dir(runtime_dir));
        env::remove_var("ISC_USER");
        env::remove_var("ISC_PASSWORD");

        // 这个标志让依赖的 DLL 从 fbembed.dll 所在目录查找,而不是当前 exe 的目录。
        // SAFETY: 路径是绝对路径,内容刚校验过是官方引擎,其初始化代码没有额外要求。
        let lib = unsafe { Library::load_with_flags(runtime_dir.join("fbembed.dll"), LOAD_WITH_ALTERED_SEARCH_PATH) }
            .map_err(|e| FbError::ours(format!("加载 fbembed.dll 失败: {e:?}")))?;
        let lib = ManuallyDrop::new(lib);
        // SAFETY: 内容已校验;ManuallyDrop 使它不会卸载。
        let api = unsafe { Api::resolve(&lib)? };
        Ok(Fb { api, _lib: lib })
    }

    /// 调用一个引擎函数并检查结果。`f` 收到错误向量的指针,返回该函数的返回值。
    fn call(&self, f: impl FnOnce(*mut isize) -> isize) -> Result<(), FbError> {
        let mut status: StatusVector = [0; 20];
        let code = f(status.as_mut_ptr());
        if status[0] == ISC_ARG_GDS && status[1] != 0 {
            return Err(FbError::from_status(&status, self.api.fb_interpret));
        }
        if code != 0 {
            return Err(FbError::ours(format!("引擎返回代码 {code},但没有说明原因")));
        }
        Ok(())
    }
}

/// 解析信息回复开头的一项:项目代码、2 字节小端长度、内容。返回内容和其后的部分。
fn info_item(reply: &[u8], item: u8) -> Option<(&[u8], &[u8])> {
    let (head, rest) = (reply.get(..3)?, &reply[3..]);
    let len = usize::from(u16::from_le_bytes([head[1], head[2]]));
    (head[0] == item && len <= rest.len()).then(|| rest.split_at(len))
}

/// 数据库或备份文件的路径,转成引擎使用的编码。
///
/// 只接受本机的 `X:\...`:引擎会把 `主机名:路径`、`\\主机名\...`(包括 `\\?\`)和映射的网络驱动器当成远程
/// 服务器去连接,把没有目录的名字当成别名。`\\?\X:\...` 在不改变含义时去掉前缀。
fn database_path(path: &str) -> Result<Vec<u8>, FbError> {
    let bad = |why: &str| FbError::ours(format!("数据库路径{why}: {path}"));
    let plain = path.strip_prefix(r"\\?\").unwrap_or(path);
    let drive = matches!(plain.as_bytes(), [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic());
    if !drive || plain.contains('\0') {
        return Err(bad("必须是本机磁盘上的完整路径,如 D:\\DATA.FDB"));
    }
    let wide = runtime::wide(plain.as_ref());
    // 引擎不支持更长的路径。
    if wide.len() > MAX_PATH as usize {
        return Err(bad("过长"));
    }
    // 带前缀的写法不经系统整理;去掉前缀后若会被整理成别的路径,就不是同一个文件了。
    if plain.len() != path.len() && full_path(&wide)? != wide[..wide.len() - 1] {
        return Err(bad("含有不支持的写法"));
    }
    let root = runtime::wide(plain[..3].as_ref());
    // SAFETY: root 以 0 结尾。
    if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE {
        return Err(bad("在网络驱动器上,请在数据库所在的电脑上运行"));
    }
    Ok(to_acp(plain.as_ref())?)
}

/// 系统整理后的完整路径(处理 `.`、`..`、`/`、末尾的点和空格、设备名)。参数以 0 结尾,返回值不含。
fn full_path(path: &[u16]) -> io::Result<Vec<u16>> {
    let mut out = [0u16; 1024];
    // SAFETY: path 以 0 结尾;缓冲区长度如实传入;不需要文件名的位置。
    let len = unsafe { GetFullPathNameW(path.as_ptr(), out.len() as u32, out.as_mut_ptr(), null_mut()) };
    match out.get(..len as usize) {
        Some(full) if len != 0 => Ok(full.to_vec()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// 当前进程已加载的全部模块的路径。
pub fn loaded_modules() -> Vec<PathBuf> {
    let mut modules: [HMODULE; 1024] = [null_mut(); 1024];
    let mut bytes = 0;
    // SAFETY: 数组的字节数如实传入;当前进程的伪句柄总是有效。
    let ok = unsafe {
        K32EnumProcessModules(
            GetCurrentProcess(),
            modules.as_mut_ptr(),
            std::mem::size_of_val(&modules) as u32,
            &mut bytes,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    let count = (bytes as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
    modules[..count]
        .iter()
        .map(|&module| {
            let mut name = [0u16; 1024];
            // SAFETY: 缓冲区长度如实传入;模块刚枚举得到。
            let len = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) };
            OsString::from_wide(&name[..len as usize]).into()
        })
        .collect()
}

/// 转成系统代码页(引擎只认这种路径)。有无法表示的字符时报错。
pub(crate) fn to_acp(s: &OsStr) -> io::Result<Vec<u8>> {
    // SAFETY: 无参数,只返回数值。
    to_code_page(s, unsafe { GetACP() })
}

fn to_code_page(s: &OsStr, code_page: u32) -> io::Result<Vec<u8>> {
    let wide: Vec<u16> = s.encode_wide().collect();
    if wide.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; wide.len() * 4];
    let mut lossy = 0;
    // 按文档,UTF-8 只能用 WC_ERR_INVALID_CHARS,且不能传 lpUsedDefaultChar。
    let (flags, used_default): (_, *mut _) =
        if code_page == CP_UTF8 { (WC_ERR_INVALID_CHARS, null_mut()) } else { (WC_NO_BEST_FIT_CHARS, &mut lossy) };
    // SAFETY: 两个缓冲区的长度都如实传入;used_default 为空或指向 lossy。
    let len = unsafe {
        WideCharToMultiByte(
            code_page,
            flags,
            wide.as_ptr(),
            wide.len() as i32,
            out.as_mut_ptr(),
            out.len() as i32,
            null(),
            used_default,
        )
    };
    let err = io::Error::last_os_error();
    if lossy != 0 || (len == 0 && err.raw_os_error() == Some(ERROR_NO_UNICODE_TRANSLATION as i32)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("路径含有系统代码页无法表示的字符: {}", s.to_string_lossy()),
        ));
    }
    if len == 0 {
        return Err(err);
    }
    out.truncate(len as usize);
    Ok(out)
}

/// 引擎返回的文本使用系统代码页。
pub(crate) fn from_acp(bytes: &[u8]) -> String {
    from_code_page(bytes, CP_ACP)
}

/// 无法解释的字节换成替代字符。系统没有这个代码页时按系统代码页。
pub(crate) fn from_code_page(bytes: &[u8], code_page: u32) -> String {
    let mut out = vec![0u16; bytes.len()];
    // SAFETY: 两个缓冲区的长度都如实传入;转换后的 UTF-16 单元数不会超过字节数。
    let len = unsafe {
        MultiByteToWideChar(code_page, 0, bytes.as_ptr(), bytes.len() as i32, out.as_mut_ptr(), out.len() as i32)
    };
    if len == 0 && !bytes.is_empty() && code_page != CP_ACP {
        return from_code_page(bytes, CP_ACP);
    }
    String::from_utf16_lossy(&out[..len as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHINESE: &str = "D:\\收银 系统\\数据.FDB";
    const FRENCH: &str = "D:\\Caisse été\\Données.FDB";

    fn encode(s: &str, code_page: u32) -> io::Result<Vec<u8>> {
        to_code_page(s.as_ref(), code_page)
    }

    #[test]
    fn ansi_code_pages() {
        for (s, page, encoding) in [
            (CHINESE, 936, encoding_rs::GBK),
            (FRENCH, 936, encoding_rs::GBK),
            (FRENCH, 1252, encoding_rs::WINDOWS_1252),
        ] {
            assert_eq!(encode(s, page).unwrap(), encoding.encode(s).0.to_vec(), "{s} {page}");
        }
        let err = encode(CHINESE, 1252).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains(CHINESE), "{err}");
    }

    #[test]
    fn utf8_code_page() {
        for s in [CHINESE, FRENCH] {
            assert_eq!(encode(s, 65001).unwrap(), s.as_bytes(), "{s}");
        }
        // 孤立的代理项无法用 UTF-8 表示。
        let broken = OsString::from_wide(&[0x44, 0xd800]);
        assert_eq!(to_code_page(&broken, 65001).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn other_failures_report_the_system_error() {
        // 87 = ERROR_INVALID_PARAMETER:代码页不存在,不能说成是路径的问题。
        assert_eq!(encode(FRENCH, 64999).unwrap_err().raw_os_error(), Some(87));
    }
}
