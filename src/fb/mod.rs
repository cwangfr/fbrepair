//! `fbembed.dll` 2.5.8 的 FFI。只在 worker 子进程中使用。

pub mod consts;
mod status;

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

use libloading::os::windows::{Library, Symbol, LOAD_WITH_ALTERED_SEARCH_PATH};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_UNICODE_TRANSLATION, HMODULE},
    Globalization::{
        GetACP, MultiByteToWideChar, WideCharToMultiByte, CP_ACP, CP_UTF8, WC_ERR_INVALID_CHARS, WC_NO_BEST_FIT_CHARS,
    },
    System::{
        LibraryLoader::GetModuleFileNameW, ProcessStatus::K32EnumProcessModules, Threading::GetCurrentProcess,
    },
};

use crate::runtime;
use consts::*;
pub use status::FbError;
use status::StatusVector;

/// 已加载的引擎。
pub struct Fb {
    lib: Library,
}

type SvcHandle = u32;
type ServiceAttach = unsafe extern "system" fn(*mut isize, u16, *const u8, *mut SvcHandle, u16, *const u8) -> isize;
type ServiceDetach = unsafe extern "system" fn(*mut isize, *mut SvcHandle) -> isize;
type ServiceQuery = unsafe extern "system" fn(
    *mut isize,
    *mut SvcHandle,
    *mut u32,
    u16,
    *const u8,
    u16,
    *const u8,
    u16,
    *mut u8,
) -> isize;

impl Fb {
    /// 校验 `runtime_dir` 中的全部引擎文件,然后加载其中的 `fbembed.dll`。
    pub fn load(runtime_dir: &Path) -> Result<Fb, FbError> {
        if !runtime_dir.is_absolute() {
            return Err(FbError { gds: Vec::new(), text: format!("运行目录必须是绝对路径: {}", runtime_dir.display()) });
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
            .map_err(|e| FbError { gds: Vec::new(), text: format!("加载 fbembed.dll 失败: {e:?}") })?;
        Ok(Fb { lib })
    }

    /// 引擎版本,如 `WI-V2.5.8.27089 Firebird 2.5`。
    pub fn server_version(&self) -> Result<String, FbError> {
        const USER: &[u8] = b"SYSDBA";
        let mut spb = vec![ISC_SPB_VERSION, ISC_SPB_CURRENT_VERSION, ISC_SPB_USER_NAME, USER.len() as u8];
        spb.extend(USER);

        let mut status: StatusVector = [0; 20];
        let mut handle: SvcHandle = 0;
        let mut buf = [0u8; 256];
        // SAFETY: 三个函数的签名与 2.5.8 的 ibase.h 一致;所有指针在调用期间有效,长度如实传入。
        unsafe {
            let attach = self.sym::<ServiceAttach>("isc_service_attach")?;
            let query = self.sym::<ServiceQuery>("isc_service_query")?;
            let detach = self.sym::<ServiceDetach>("isc_service_detach")?;

            // 服务名长度传 0 表示以 0 结尾。
            attach(status.as_mut_ptr(), 0, "service_mgr\0".as_ptr(), &mut handle, spb.len() as u16, spb.as_ptr());
            self.check(&status)?;
            let request = [ISC_INFO_SVC_SERVER_VERSION];
            query(
                status.as_mut_ptr(),
                &mut handle,
                null_mut(),
                0,
                null(),
                request.len() as u16,
                request.as_ptr(),
                buf.len() as u16,
                buf.as_mut_ptr(),
            );
            let result = self.check(&status);
            let mut ignored: StatusVector = [0; 20];
            detach(ignored.as_mut_ptr(), &mut handle);
            result?;
        }

        // 回复格式:项目代码、2 字节小端长度、内容。
        let len = usize::from(u16::from_le_bytes([buf[1], buf[2]]));
        match buf.get(3..3 + len) {
            Some(text) if buf[0] == ISC_INFO_SVC_SERVER_VERSION => Ok(from_acp(text)),
            _ => Err(FbError { gds: Vec::new(), text: format!("无法识别的版本回复: {:02x?}", &buf[..16]) }),
        }
    }

    /// SAFETY: `T` 必须是该导出函数的真实签名。
    unsafe fn sym<T>(&self, name: &str) -> Result<Symbol<T>, FbError> {
        self.lib
            .get(name.as_bytes())
            .map_err(|e| FbError { gds: Vec::new(), text: format!("fbembed.dll 缺少函数 {name}: {e:?}") })
    }

    fn check(&self, status: &StatusVector) -> Result<(), FbError> {
        if status[0] != ISC_ARG_GDS || status[1] == 0 {
            return Ok(());
        }
        // SAFETY: 签名与 2.5.8 的 ibase.h 一致。
        let interpret = unsafe { self.sym::<status::FbInterpret>("fb_interpret")? };
        Err(FbError::from_status(status, *interpret))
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
    let mut out = vec![0u16; bytes.len()];
    // SAFETY: 两个缓冲区的长度都如实传入;转换后的 UTF-16 单元数不会超过字节数。
    let len =
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), bytes.len() as i32, out.as_mut_ptr(), out.len() as i32) };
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
