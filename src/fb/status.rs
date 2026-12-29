//! 引擎的错误向量。

use std::{fmt, io};

use super::{consts::*, from_acp};

/// `ISC_STATUS_ARRAY`。
pub(super) type StatusVector = [isize; 20];

/// `ISC_LONG fb_interpret(ISC_SCHAR*, unsigned int, const ISC_STATUS**)`
pub(super) type FbInterpret = unsafe extern "system" fn(*mut u8, u32, *mut *const isize) -> i32;

#[derive(Debug, Clone)]
pub struct FbError {
    /// 错误向量中的全部 GDS 代码,首个为主要原因。不是引擎报告的错误时为空。
    pub gds: Vec<i32>,
    pub text: String,
}

impl FbError {
    /// 引擎内部一致性错误:该进程中的数据库连接已不可用。
    pub fn is_bugcheck(&self) -> bool {
        self.gds.contains(&ISC_BUG_CHECK)
    }

    /// 本工具自己发现的错误,不是引擎报告的。
    pub(super) fn ours(text: impl Into<String>) -> FbError {
        FbError { gds: Vec::new(), text: text.into() }
    }

    pub(super) fn from_status(status: &StatusVector, interpret: FbInterpret) -> FbError {
        let mut lines = Vec::new();
        let mut next = status.as_ptr();
        let mut buf = [0u8; 1024];
        loop {
            // SAFETY: next 起始于 20 项的错误向量,由引擎写入并以 isc_arg_end 结尾,fb_interpret
            // 只在其中前进;buf 的长度如实传入。
            let len = unsafe { interpret(buf.as_mut_ptr(), buf.len() as u32, &mut next) };
            if len <= 0 {
                break;
            }
            lines.push(from_acp(&buf[..(len as usize).min(buf.len())]));
        }
        FbError { gds: gds_codes(status), text: lines.join("\n") }
    }
}

impl fmt::Display for FbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for FbError {}

impl From<io::Error> for FbError {
    fn from(e: io::Error) -> Self {
        FbError::ours(e.to_string())
    }
}

fn gds_codes(status: &StatusVector) -> Vec<i32> {
    let mut codes = Vec::new();
    let mut i = 0;
    while i + 1 < status.len() && status[i] != ISC_ARG_END {
        if status[i] == ISC_ARG_GDS && status[i + 1] != 0 {
            codes.push(status[i + 1] as i32);
        }
        // isc_arg_cstring 带长度和指针两个参数,其余都是一个。
        i += if status[i] == ISC_ARG_CSTRING { 3 } else { 2 };
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gds_codes_skips_arguments() {
        let bugcheck = ISC_BUG_CHECK as isize;
        let mut status: StatusVector = [0; 20];
        // cstring 的长度恰好为 1 时,不能误认成 isc_arg_gds。
        status[..9].copy_from_slice(&[1, bugcheck, 3, 1, 77, 1, 335544344, 4, 1]);
        assert_eq!(gds_codes(&status), [ISC_BUG_CHECK, 335544344]);
        assert!(FbError { gds: gds_codes(&status), text: String::new() }.is_bugcheck());
        assert!(gds_codes(&[0; 20]).is_empty());
    }
}
