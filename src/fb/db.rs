//! 数据库连接与 SQL。连接字符集一律为 NONE:文本按字节原样传递。

use std::cell::Cell;

use serde::{Deserialize, Serialize};

use super::{consts::*, database_path, info_item, sqlda::Sqlda, to_acp, Fb, FbError, Handle, Teb};

/// 校验时引擎统计的各类错误个数。
#[derive(Default, Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct ErrCounts {
    pub page: u32,
    pub record: u32,
    pub blob: u32,
    pub data: u32,
    pub index: u32,
    pub pointer: u32,
    pub tip: u32,
}

impl ErrCounts {
    pub fn total(&self) -> u32 {
        [self.page, self.record, self.blob, self.data, self.index, self.pointer, self.tip]
            .into_iter()
            .fold(0, u32::saturating_add)
    }

    /// 有错误,且全部是索引错误:数据本身完好。
    pub fn index_only(&self) -> bool {
        self.index > 0 && self.total() == self.index
    }
}

/// 一个字段的值。
///
/// `Int` 是引擎内部的原始整数,读取和写入时含义相同,因此读出的值可以原样写回同类型的列:
/// - `NUMERIC`/`DECIMAL`:未按小数位换算,如 `NUMERIC(9,2)` 的 1.50 是 150。方言 1 中精度超过 9 位的
///   以浮点数存储,是 `Double`,已换算;
/// - `DATE`:距 1858-11-17 的天数(方言 1 的 `DATE` 就是 `TIMESTAMP`);`TIME`:万分之一秒数;`TIMESTAMP`:前者左移 32 位,或上后者;
/// - `BLOB`、数组:标识,只在同一个数据库中有意义。写入 BLOB 时也可以用 `Bytes` 直接给出内容。
///
/// `Bytes` 是未经转换的文本;`CHAR` 列含末尾补足的空格。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Double(f64),
    Bytes(Vec<u8>),
}

pub struct AttachOpts<'a> {
    pub user: &'a str,
    /// `isc_dpb_verify` 的标志位:连接时校验数据库。
    pub verify: Option<u8>,
    /// 不做垃圾回收。
    pub no_gc: bool,
    /// 不执行数据库触发器。
    pub no_db_triggers: bool,
}

/// 数据库连接。Drop 时断开。
pub struct Db<'f> {
    fb: &'f Fb,
    handle: Cell<Handle>,
    /// 语句使用的 SQL 方言。
    dialect: u16,
    /// 连接时做过校验。
    verified: bool,
}

/// 连接已有的数据库。之后的语句使用数据库自身的方言。
pub fn attach<'f>(fb: &'f Fb, db: &str, o: &AttachOpts) -> Result<Db<'f>, FbError> {
    let path = database_path(db)?;
    let mut dpb = Dpb::new(o.user)?;
    if let Some(flags) = o.verify {
        dpb.item(ISC_DPB_VERIFY, &[flags])?;
    }
    if o.no_gc {
        dpb.item(ISC_DPB_NO_GARBAGE_COLLECT, &[1])?;
    }
    if o.no_db_triggers {
        dpb.item(ISC_DPB_NO_DB_TRIGGERS, &[1])?;
    }
    // 先构造再连接:之后任何一步出错都由 Drop 断开。
    let mut db = Db { fb, handle: Cell::new(0), dialect: 0, verified: o.verify.is_some() };
    // SAFETY: 路径和参数的长度如实传入;句柄是有效的输入输出变量。
    fb.call(|status| unsafe {
        (fb.api.isc_attach_database)(
            status,
            path.len() as i16,
            path.as_ptr(),
            db.handle.as_ptr(),
            dpb.0.len() as i16,
            dpb.0.as_ptr(),
        )
    })?;
    db.dialect = db.dialect()?;
    Ok(db)
}

/// 清理数据库中不再需要的旧版本记录(sweep)。
pub fn sweep(fb: &Fb, db: &str) -> Result<(), FbError> {
    let path = database_path(db)?;
    let mut dpb = Dpb::new("SYSDBA")?;
    dpb.item(ISC_DPB_SWEEP, &[ISC_DPB_RECORDS])?;
    dpb.item(ISC_DPB_NO_DB_TRIGGERS, &[1])?;
    let db = Db { fb, handle: Cell::new(0), dialect: 3, verified: false };
    // SAFETY: 同 attach。清理在连接过程中完成。
    fb.call(|status| unsafe {
        (fb.api.isc_attach_database)(
            status,
            path.len() as i16,
            path.as_ptr(),
            db.handle.as_ptr(),
            dpb.0.len() as i16,
            dpb.0.as_ptr(),
        )
    })?;
    db.close()
}

/// 新建数据库并连接。文件已存在时报错。
pub fn create<'f>(fb: &'f Fb, path: &str, user: &str, page_size: u16, dialect: u8) -> Result<Db<'f>, FbError> {
    if dialect != 1 && dialect != 3 {
        return Err(FbError::ours(format!("SQL 方言只能是 1 或 3,不能是 {dialect}")));
    }
    let path = database_path(path)?;
    let mut dpb = Dpb::new(user)?;
    dpb.item(ISC_DPB_PAGE_SIZE, &u32::from(page_size).to_le_bytes())?;
    dpb.item(ISC_DPB_SQL_DIALECT, &u32::from(dialect).to_le_bytes())?;
    let db = Db { fb, handle: Cell::new(0), dialect: dialect.into(), verified: false };
    // SAFETY: 同 attach。最后一个参数是数据库类型,固定为 0。
    fb.call(|status| unsafe {
        (fb.api.isc_create_database)(
            status,
            path.len() as u16,
            path.as_ptr(),
            db.handle.as_ptr(),
            dpb.0.len() as u16,
            dpb.0.as_ptr(),
            0,
        )
    })?;
    Ok(db)
}

/// 连接参数块。
struct Dpb(Vec<u8>);

impl Dpb {
    fn new(user: &str) -> Result<Dpb, FbError> {
        let mut dpb = Dpb(vec![ISC_DPB_VERSION1]);
        dpb.item(ISC_DPB_USER_NAME, &to_acp(user.as_ref())?)?;
        dpb.item(ISC_DPB_LC_CTYPE, b"NONE")?;
        Ok(dpb)
    }

    fn item(&mut self, code: u8, value: &[u8]) -> Result<(), FbError> {
        let len = u8::try_from(value.len()).map_err(|_| FbError::ours("连接参数过长"))?;
        self.0.extend([code, len]);
        self.0.extend(value);
        Ok(())
    }
}

impl Db<'_> {
    /// 以 `verify` 方式连接时发现的错误个数。没有校验过则报错:引擎此时返回全 0,会被误认为没有损坏。
    pub fn err_counts(&self) -> Result<ErrCounts, FbError> {
        if !self.verified {
            return Err(FbError::ours("连接时没有要求校验,不知道有没有错误"));
        }
        let n = self.info(&ISC_INFO_ERRORS)?;
        Ok(ErrCounts {
            page: n[0],
            record: n[1],
            blob: n[2],
            data: n[3],
            index: n[4],
            pointer: n[5],
            tip: n[6],
        })
    }

    /// 数据库自身的 SQL 方言。
    pub fn dialect(&self) -> Result<u16, FbError> {
        Ok(self.info(&[ISC_INFO_DB_SQL_DIALECT])?[0] as u16)
    }

    /// 执行一条语句,单独提交;出错则回滚。
    pub fn exec(&self, sql: &str) -> Result<(), FbError> {
        self.query(sql, &[]).map(drop)
    }

    /// 执行一条带参数的语句,单独提交;出错则回滚。返回查询的全部行,其他语句返回空。
    ///
    /// 不支持 `RETURNING` 和带输出参数的 `EXECUTE PROCEDURE`,它们会报错并回滚。
    pub fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, FbError> {
        let tx = Transaction::start(self)?;
        let rows = tx.query(sql, params)?;
        tx.commit()?;
        Ok(rows)
    }

    /// 执行一条语句,事务既不提交也不回滚,直到进程结束。
    #[cfg(feature = "test-hooks")]
    pub fn exec_unfinished(&self, sql: &str) -> Result<(), FbError> {
        let tx = Transaction::start(self)?;
        tx.query(sql, &[])?;
        std::mem::forget(tx);
        Ok(())
    }

    /// 读出一个 BLOB 的全部内容。`id` 是查询这一列得到的 [`Value::Int`]。
    ///
    /// 内容原样返回,不经过字符集转换。数组不能这样读。
    pub fn read_blob(&self, id: i64) -> Result<Vec<u8>, FbError> {
        let tx = Transaction::start(self)?;
        let content = tx.read_blob(id)?;
        tx.commit()?;
        Ok(content)
    }

    /// 断开连接并报告错误。修补之后应当用它,而不是依赖 Drop:引擎在断开时才写完全部改动。
    pub fn close(self) -> Result<(), FbError> {
        self.detach()
    }

    fn detach(&self) -> Result<(), FbError> {
        // SAFETY: 句柄由引擎给出;成功后引擎把它清零,之后不再使用。
        self.fb.call(|status| unsafe { (self.fb.api.isc_detach_database)(status, self.handle.as_ptr()) })
    }

    /// 查询数据库信息,按请求的顺序返回各项的数值。
    fn info(&self, items: &[u8]) -> Result<Vec<u32>, FbError> {
        let mut buf = [0u8; 256];
        // SAFETY: 两个缓冲区的长度如实传入;句柄有效。
        self.fb.call(|status| unsafe {
            (self.fb.api.isc_database_info)(
                status,
                self.handle.as_ptr(),
                items.len() as i16,
                items.as_ptr(),
                buf.len() as i16,
                buf.as_mut_ptr(),
            )
        })?;
        let mut rest = &buf[..];
        items
            .iter()
            .map(|&item| {
                let (value, next) = info_item(rest, item)
                    .filter(|(value, _)| (1..=4).contains(&value.len()))
                    .ok_or_else(|| FbError::ours(format!("无法识别的数据库信息: {:02x?}", &buf[..64])))?;
                rest = next;
                Ok(value.iter().rev().fold(0, |n, &b| n << 8 | u32::from(b)))
            })
            .collect()
    }
}

impl Drop for Db<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let _ = self.detach();
        }
    }
}

/// 一个事务。没有提交就 Drop 时回滚。
struct Transaction<'d> {
    db: &'d Db<'d>,
    handle: Cell<Handle>,
}

impl<'d> Transaction<'d> {
    /// 冲突时立即报错,不等待:等待可能让 worker 永远停住。
    fn start(db: &'d Db<'_>) -> Result<Transaction<'d>, FbError> {
        const TPB: [u8; 4] = [ISC_TPB_VERSION3, ISC_TPB_WRITE, ISC_TPB_CONCURRENCY, ISC_TPB_NOWAIT];
        let tx = Transaction { db, handle: Cell::new(0) };
        let teb = Teb { db: db.handle.as_ptr(), tpb_len: TPB.len() as i32, tpb: TPB.as_ptr() };
        // SAFETY: teb 只有一项,它的指针在调用期间有效,长度如实填写。
        db.fb.call(|status| unsafe { (db.fb.api.isc_start_multiple)(status, tx.handle.as_ptr(), 1, &teb) })?;
        Ok(tx)
    }

    /// 失败时句柄仍然有效,由 Drop 回滚。
    fn commit(self) -> Result<(), FbError> {
        let fb = self.db.fb;
        // SAFETY: 句柄由引擎给出;成功后引擎把它清零。
        fb.call(|status| unsafe { (fb.api.isc_commit_transaction)(status, self.handle.as_ptr()) })
    }

    fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, FbError> {
        let stmt = Statement::allocate(self)?;
        let mut out = stmt.prepare(sql)?;
        let mut input = stmt.describe_params()?;
        input.bind_input(params)?;
        out.allocate();
        stmt.execute(&mut input)?;
        let mut rows = Vec::new();
        if out.described() > 0 {
            while stmt.fetch(&mut out)? {
                rows.push(out.row()?);
            }
        }
        Ok(rows)
    }
}

impl Transaction<'_> {
    fn read_blob(&self, id: i64) -> Result<Vec<u8>, FbError> {
        let fb = self.db.fb;
        let blob = Blob { fb, handle: Cell::new(0) };
        // SAFETY: 各句柄有效;id 是 8 字节的 BLOB 标识,与 ISC_QUAD 的内存布局相同。
        fb.call(|status| unsafe {
            (fb.api.isc_open_blob)(status, self.db.handle.as_ptr(), self.handle.as_ptr(), blob.handle.as_ptr(), &id)
        })?;
        let mut content = Vec::new();
        // 一段的长度以 u16 表示,所以每段总能一次读完。
        let mut segment = vec![0u8; usize::from(u16::MAX)];
        loop {
            let mut len = 0u16;
            // SAFETY: BLOB 已打开;缓冲区长度如实传入。
            let result = fb.call(|status| unsafe {
                (fb.api.isc_get_segment)(status, blob.handle.as_ptr(), &mut len, u16::MAX, segment.as_mut_ptr())
            });
            match result {
                Ok(()) => {
                    // 大 BLOB 可能放不进 32 位进程的内存,此时报错而不是中止进程。
                    let len = usize::from(len);
                    content
                        .try_reserve(len)
                        .map_err(|_| FbError::ours(format!("内存不足,读不出 BLOB(已读 {} 字节)", content.len())))?;
                    content.extend_from_slice(&segment[..len]);
                }
                Err(e) if e.gds.first() == Some(&ISC_SEGSTR_EOF) => return Ok(content),
                Err(e) => return Err(e),
            }
        }
    }
}

/// 一个打开的 BLOB。Drop 时关闭。
struct Blob<'f> {
    fb: &'f Fb,
    handle: Cell<Handle>,
}

impl Drop for Blob<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            // SAFETY: 句柄由引擎给出,只关闭一次。只读打开,关闭失败不影响已读出的内容。
            let _ = self.fb.call(|status| unsafe { (self.fb.api.isc_close_blob)(status, self.handle.as_ptr()) });
        }
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let fb = self.db.fb;
            // SAFETY: 句柄由引擎给出,没有提交成功。
            let _ = fb.call(|status| unsafe { (fb.api.isc_rollback_transaction)(status, self.handle.as_ptr()) });
        }
    }
}

/// 一条语句。Drop 时释放。
struct Statement<'t> {
    tx: &'t Transaction<'t>,
    handle: Cell<Handle>,
}

impl<'t> Statement<'t> {
    fn allocate(tx: &'t Transaction<'_>) -> Result<Statement<'t>, FbError> {
        let stmt = Statement { tx, handle: Cell::new(0) };
        let fb = tx.db.fb;
        // SAFETY: 两个句柄都是有效的变量。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_allocate_statement)(status, tx.db.handle.as_ptr(), stmt.handle.as_ptr())
        })?;
        Ok(stmt)
    }

    /// 编译语句,返回结果列的描述。
    fn prepare(&self, sql: &str) -> Result<Sqlda, FbError> {
        let fb = self.tx.db.fb;
        let len = match u16::try_from(sql.len()) {
            // 长度为 0 时引擎会改为读到 0 字节为止。
            Ok(0) => return Err(FbError::ours("SQL 语句为空")),
            Ok(len) => len,
            Err(_) => return Err(FbError::ours(format!("SQL 语句过长: {} 字节", sql.len()))),
        };
        let mut out = Sqlda::new(16);
        // SAFETY: 语句的长度如实传入;描述区的容量写在它的头部,引擎不会写到容量之外。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_prepare)(
                status,
                self.tx.handle.as_ptr(),
                self.handle.as_ptr(),
                len,
                sql.as_ptr(),
                self.tx.db.dialect,
                out.as_mut_ptr(),
            )
        })?;
        self.describe(out, fb.api.isc_dsql_describe)
    }

    fn describe_params(&self) -> Result<Sqlda, FbError> {
        let fb = self.tx.db.fb;
        let mut input = Sqlda::new(16);
        // SAFETY: 语句已编译;描述区同 prepare。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_describe_bind)(status, self.handle.as_ptr(), self.tx.db.dialect, input.as_mut_ptr())
        })?;
        self.describe(input, fb.api.isc_dsql_describe_bind)
    }

    /// 描述区容量不够时,按实际个数重新分配再描述一次。
    fn describe(&self, da: Sqlda, describe: super::DescribeFn) -> Result<Sqlda, FbError> {
        if da.described() <= da.capacity() {
            return Ok(da);
        }
        let mut da = Sqlda::new(da.described());
        // SAFETY: 同 describe_params。
        self.tx.db.fb.call(|status| unsafe {
            describe(status, self.handle.as_ptr(), self.tx.db.dialect, da.as_mut_ptr())
        })?;
        Ok(da)
    }

    fn execute(&self, input: &mut Sqlda) -> Result<(), FbError> {
        let fb = self.tx.db.fb;
        // SAFETY: 语句已编译;input 的个数与语句的参数个数一致,各指针指向足够长的缓冲区。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_execute)(
                status,
                self.tx.handle.as_ptr(),
                self.handle.as_ptr(),
                self.tx.db.dialect,
                input.as_mut_ptr(),
            )
        })
    }

    /// 读取下一行到 `out`;没有更多行时返回 `false`。
    fn fetch(&self, out: &mut Sqlda) -> Result<bool, FbError> {
        let fb = self.tx.db.fb;
        let mut end = false;
        // SAFETY: 语句已执行;out 的各指针指向按描述的长度分配的缓冲区。
        fb.call(|status| unsafe {
            let code = (fb.api.isc_dsql_fetch)(status, self.handle.as_ptr(), self.tx.db.dialect, out.as_mut_ptr());
            end = code == FETCH_END;
            // 读完不是错误,此时错误向量中没有内容。
            if end { 0 } else { code }
        })?;
        Ok(!end)
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let fb = self.tx.db.fb;
            // SAFETY: 句柄由引擎给出,只释放一次。
            let _ = fb.call(|status| unsafe { (fb.api.isc_dsql_free_statement)(status, self.handle.as_ptr(), DSQL_DROP) });
        }
    }
}
