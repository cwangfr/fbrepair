//! 服务管理器:备份、恢复、恢复联机。

use std::{cell::Cell, ptr::null_mut, thread::sleep, time::Duration};

use super::{consts::*, database_path, from_acp, info_item, to_acp, Fb, FbError, Handle};

const ADMIN: &str = "SYSDBA";

/// 备份 `db` 到 `fbk`。`on_line` 逐行收到引擎的输出。
pub fn backup(fb: &Fb, db: &str, fbk: &str, opts: u32, on_line: &mut dyn FnMut(&str)) -> Result<(), FbError> {
    let mut spb = Spb(vec![ISC_ACTION_SVC_BACKUP]);
    spb.path(ISC_SPB_DBNAME, db)?;
    spb.path(ISC_SPB_BKP_FILE, fbk)?;
    spb.options(opts);
    spb.0.push(ISC_SPB_VERBOSE);
    Service::attach(fb, ADMIN)?.run(&spb, on_line)
}

/// 从 `fbk` 恢复到新文件 `db`,`user` 成为所有者。
///
/// 返回 `Ok` 不代表所有索引都已重建:有索引无法重建时,引擎只在输出中说明,仍算成功,
/// 但新库停在离线状态。调用者应检查 `RDB$INDICES`,再调用 [`bring_online`]。
///
/// `opts` 必须含 no_shadow(否则会在生产路径上建影子文件),且不得含 no_validity(会永久丢掉约束)。
pub fn restore(
    fb: &Fb,
    fbk: &str,
    db: &str,
    user: &str,
    opts: u32,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), FbError> {
    if opts & ISC_SPB_RES_NO_SHADOW == 0 || opts & ISC_SPB_RES_NO_VALIDITY != 0 {
        return Err(FbError::ours(format!("恢复选项 {opts:#x} 不安全:必须带 no_shadow,不得带 no_validity")));
    }
    let mut spb = Spb(vec![ISC_ACTION_SVC_RESTORE]);
    spb.path(ISC_SPB_BKP_FILE, fbk)?;
    spb.path(ISC_SPB_DBNAME, db)?;
    spb.options(opts);
    spb.0.push(ISC_SPB_VERBOSE);
    Service::attach(fb, user)?.run(&spb, on_line)
}

/// 让处于离线状态的数据库恢复联机。
pub fn bring_online(fb: &Fb, db: &str) -> Result<(), FbError> {
    let mut spb = Spb(vec![ISC_ACTION_SVC_PROPERTIES]);
    spb.path(ISC_SPB_DBNAME, db)?;
    spb.options(ISC_SPB_PRP_DB_ONLINE);
    Service::attach(fb, ADMIN)?.run(&spb, &mut |_| ())
}

impl Fb {
    /// 引擎版本,如 `WI-V2.5.8.27089 Firebird 2.5`。
    pub fn server_version(&self) -> Result<String, FbError> {
        let mut buf = [0; 256];
        Service::attach(self, ADMIN)?.query(ISC_INFO_SVC_SERVER_VERSION, &mut buf)?;
        match info_item(&buf, ISC_INFO_SVC_SERVER_VERSION) {
            Some((text, _)) => Ok(from_acp(text)),
            None => Err(FbError::ours(format!("无法识别的版本回复: {:02x?}", &buf[..16]))),
        }
    }
}

/// 启动服务的参数块。
struct Spb(Vec<u8>);

impl Spb {
    fn path(&mut self, code: u8, path: &str) -> Result<(), FbError> {
        let path = database_path(path)?;
        self.0.push(code);
        self.0.extend((path.len() as u16).to_le_bytes());
        self.0.extend(path);
        Ok(())
    }

    fn options(&mut self, opts: u32) {
        self.0.push(ISC_SPB_OPTIONS);
        self.0.extend(opts.to_le_bytes());
    }
}

/// 与服务管理器的连接。Drop 时断开。
struct Service<'f> {
    fb: &'f Fb,
    handle: Cell<Handle>,
}

impl<'f> Service<'f> {
    fn attach(fb: &'f Fb, user: &str) -> Result<Service<'f>, FbError> {
        let user = to_acp(user.as_ref())?;
        let len = u8::try_from(user.len()).map_err(|_| FbError::ours("用户名过长"))?;
        let mut spb = vec![ISC_SPB_VERSION, ISC_SPB_CURRENT_VERSION, ISC_SPB_USER_NAME, len];
        spb.extend(user);
        let service = Service { fb, handle: Cell::new(0) };
        const NAME: &[u8] = b"service_mgr";
        // SAFETY: 服务名和参数块的长度如实传入;句柄是有效的输入输出变量。
        fb.call(|status| unsafe {
            (fb.api.isc_service_attach)(
                status,
                NAME.len() as u16,
                NAME.as_ptr(),
                service.handle.as_ptr(),
                spb.len() as u16,
                spb.as_ptr(),
            )
        })?;
        Ok(service)
    }

    /// 启动一项服务,读完它的全部输出,然后报告它是否成功。
    fn run(&self, spb: &Spb, on_line: &mut dyn FnMut(&str)) -> Result<(), FbError> {
        let fb = self.fb;
        // SAFETY: 参数块的长度如实传入;保留参数按文档传空。
        fb.call(|status| unsafe {
            (fb.api.isc_service_start)(
                status,
                self.handle.as_ptr(),
                null_mut(),
                spb.0.len() as u16,
                spb.0.as_ptr(),
            )
        })?;

        // 服务失败时,错误只随某一次查询返回一次,而且可能同时带有输出。
        // 所以要记住它并继续读完:服务真正结束之前,它还占用着文件。
        let mut failure = None;
        let mut buf = [0; 16 * 1024];
        loop {
            buf.fill(0);
            let result = self.query(ISC_INFO_SVC_LINE, &mut buf);
            let line = info_item(&buf, ISC_INFO_SVC_LINE);
            if let Err(e) = result {
                failure.get_or_insert(e);
            }
            match line {
                None => {
                    let unknown = || FbError::ours(format!("无法识别的服务回复: {:02x?}", &buf[..16]));
                    return Err(failure.unwrap_or_else(unknown));
                }
                // 引擎把换行符换成一个空格,所以输出中的空行长度不为 0。
                Some((line, _)) if !line.is_empty() => on_line(from_acp(line).trim_end()),
                Some((_, [ISC_INFO_END, ..])) => return failure.map_or(Ok(()), Err),
                // 后面还有"尚无数据"之类的标记:服务仍在运行。
                Some(_) => sleep(Duration::from_millis(10)),
            }
        }
    }

    fn query(&self, item: u8, buf: &mut [u8]) -> Result<(), FbError> {
        let fb = self.fb;
        let len = u16::try_from(buf.len()).expect("缓冲区不超过 64 KB");
        // SAFETY: 请求只有一项,缓冲区长度如实传入;不附加参数时长度为 0。
        fb.call(|status| unsafe {
            (fb.api.isc_service_query)(
                status,
                self.handle.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                1,
                &item,
                len,
                buf.as_mut_ptr(),
            )
        })
    }
}

impl Drop for Service<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let fb = self.fb;
            // SAFETY: 句柄由引擎给出,只断开一次。
            let _ = fb.call(|status| unsafe { (fb.api.isc_service_detach)(status, self.handle.as_ptr()) });
        }
    }
}
