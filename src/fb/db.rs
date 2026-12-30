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

/// 查询结果中一列的类型。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Column {
    /// `SQL_...` 常量之一。
    pub sqltype: i16,
    /// 小数位数的相反数。文本 BLOB 是字符集。
    pub scale: i16,
    /// 文本是字符集,BLOB 是子类型。
    pub subtype: i16,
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

    /// 之后的语句使用方言 3,不管数据库自身是哪种。方言 1 的语句不能使用带引号的名字,不承认 BIGINT、TIME
    /// 等类型的列,生成器的值也只有 32 位;而从方言 3 改成方言 1 的数据库中可能有这些。
    pub fn use_dialect_3(mut self) -> Self {
        self.dialect = 3;
        self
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
        let tx = self.begin()?;
        let rows = tx.query(sql, params)?;
        tx.commit()?;
        Ok(rows)
    }

    /// 开始一个可以写入的事务。
    pub fn begin(&self) -> Result<Transaction<'_>, FbError> {
        Transaction::start(self, ISC_TPB_WRITE)
    }

    /// 开始一个只读的事务。
    pub fn begin_read(&self) -> Result<Transaction<'_>, FbError> {
        Transaction::start(self, ISC_TPB_READ)
    }

    /// 执行一条语句,事务既不提交也不回滚,直到进程结束。
    #[cfg(feature = "test-hooks")]
    pub fn exec_unfinished(&self, sql: &str) -> Result<(), FbError> {
        let tx = self.begin()?;
        tx.query(sql, &[])?;
        std::mem::forget(tx);
        Ok(())
    }

    /// 读出一个 BLOB 的全部内容。`id` 是查询这一列得到的 [`Value::Int`]。
    ///
    /// 内容原样返回,不经过字符集转换。数组不能这样读。
    pub fn read_blob(&self, id: i64) -> Result<Vec<u8>, FbError> {
        let tx = self.begin()?;
        let content = tx.read_blob(id, usize::MAX)?.0;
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
pub struct Transaction<'d> {
    db: &'d Db<'d>,
    handle: Cell<Handle>,
}

impl<'d> Transaction<'d> {
    /// 冲突时立即报错,不等待:等待可能让 worker 永远停住。
    fn start(db: &'d Db<'_>, access: u8) -> Result<Transaction<'d>, FbError> {
        let tpb = [ISC_TPB_VERSION3, access, ISC_TPB_CONCURRENCY, ISC_TPB_NOWAIT];
        let tx = Transaction { db, handle: Cell::new(0) };
        let teb = Teb { db: db.handle.as_ptr(), tpb_len: tpb.len() as i32, tpb: tpb.as_ptr() };
        // SAFETY: teb 只有一项,它的指针在调用期间有效,长度如实填写。
        db.fb.call(|status| unsafe { (db.fb.api.isc_start_multiple)(status, tx.handle.as_ptr(), 1, &teb) })?;
        Ok(tx)
    }

    /// 失败时句柄仍然有效,由 Drop 回滚。
    pub fn commit(self) -> Result<(), FbError> {
        let fb = self.db.fb;
        // SAFETY: 句柄由引擎给出;成功后引擎把它清零。
        fb.call(|status| unsafe { (fb.api.isc_commit_transaction)(status, self.handle.as_ptr()) })
    }

    /// 执行一条语句,返回查询的全部行。
    pub fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, FbError> {
        let mut stmt = self.prepare(sql)?;
        stmt.execute(self, params)?;
        let mut rows = Vec::new();
        while let Some(row) = stmt.fetch()? {
            rows.push(row);
        }
        Ok(rows)
    }

    /// 编译一条语句。它在这个事务结束之后仍然可用,可以在同一连接的其他事务中执行。
    pub fn prepare(&self, sql: &str) -> Result<Statement<'d>, FbError> {
        let mut stmt = Statement { db: self.db, handle: Cell::new(0), input: Sqlda::new(16), out: Sqlda::new(16) };
        let fb = self.db.fb;
        // SAFETY: 两个句柄都是有效的变量。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_allocate_statement)(status, self.db.handle.as_ptr(), stmt.handle.as_ptr())
        })?;
        let len = match u16::try_from(sql.len()) {
            // 长度为 0 时引擎会改为读到 0 字节为止。
            Ok(0) => return Err(FbError::ours("SQL 语句为空")),
            Ok(len) => len,
            Err(_) => return Err(FbError::ours(format!("SQL 语句过长: {} 字节", sql.len()))),
        };
        // SAFETY: 语句的长度如实传入;描述区的容量写在它的头部,引擎不会写到容量之外。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_prepare)(
                status,
                self.handle.as_ptr(),
                stmt.handle.as_ptr(),
                len,
                sql.as_ptr(),
                self.db.dialect,
                stmt.out.as_mut_ptr(),
            )
        })?;
        stmt.describe(false)?;
        // SAFETY: 语句已编译;描述区同上。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_describe_bind)(status, stmt.handle.as_ptr(), self.db.dialect, stmt.input.as_mut_ptr())
        })?;
        stmt.describe(true)?;
        stmt.out.allocate();
        Ok(stmt)
    }

    fn open_blob(&self, id: i64) -> Result<Blob<'d>, FbError> {
        let fb = self.db.fb;
        let blob = Blob { fb, handle: Cell::new(0), new: false };
        // SAFETY: 各句柄有效;id 是 8 字节的 BLOB 标识,与 ISC_QUAD 的内存布局相同。
        fb.call(|status| unsafe {
            (fb.api.isc_open_blob)(status, self.db.handle.as_ptr(), self.handle.as_ptr(), blob.handle.as_ptr(), &id)
        })?;
        Ok(blob)
    }

    /// 新建 BLOB。返回的标识在写入表之前只在这个事务中有效。
    fn create_blob(&self, stream: bool) -> Result<(Blob<'d>, i64), FbError> {
        let fb = self.db.fb;
        let bpb = [ISC_BPB_VERSION1, ISC_BPB_TYPE, 1, stream.into()];
        let (blob, mut id) = (Blob { fb, handle: Cell::new(0), new: true }, 0);
        // SAFETY: 各句柄有效;id 是有效的输出变量;参数块的长度如实传入。
        fb.call(|status| unsafe {
            (fb.api.isc_create_blob2)(
                status,
                self.db.handle.as_ptr(),
                self.handle.as_ptr(),
                blob.handle.as_ptr(),
                &mut id,
                bpb.len() as i16,
                bpb.as_ptr(),
            )
        })?;
        Ok((blob, id))
    }

    /// 读出一个 BLOB 开头的内容,最多 `limit` 字节。第二项表示后面是否还有。
    pub fn read_blob(&self, id: i64, limit: usize) -> Result<(Vec<u8>, bool), FbError> {
        let blob = self.open_blob(id)?;
        let mut content = Vec::new();
        let mut segment = segment_buffer();
        while let Some(len) = blob.read(&mut segment)? {
            let take = len.min(limit - content.len());
            // 大 BLOB 可能放不进 32 位进程的内存,此时报错而不是中止进程。
            content
                .try_reserve(take)
                .map_err(|_| FbError::ours(format!("内存不足,读不出 BLOB(已读 {} 字节)", content.len())))?;
            content.extend_from_slice(&segment[..take]);
            if take < len {
                return Ok((content, true));
            }
        }
        Ok((content, false))
    }

    /// 测试用:新建一个 BLOB,每段内容写一次,然后以它的标识为参数执行 `sql`。
    #[cfg(feature = "test-hooks")]
    pub fn insert_blob(&self, sql: &str, segments: &[&[u8]], stream: bool) -> Result<(), FbError> {
        let (blob, id) = self.create_blob(stream)?;
        segments.iter().try_for_each(|s| blob.write(s))?;
        blob.finish()?;
        self.query(sql, &[Value::Int(id)]).map(drop)
    }

    /// 测试用:一个 BLOB 的各段长度,以及是否为流。
    #[cfg(feature = "test-hooks")]
    pub fn blob_shape(&self, id: i64) -> Result<(Vec<usize>, bool), FbError> {
        let blob = self.open_blob(id)?;
        let mut segment = segment_buffer();
        let mut lens = Vec::new();
        while let Some(len) = blob.read(&mut segment)? {
            lens.push(len);
        }
        Ok((lens, blob.info()?.1))
    }
}

/// `ISC_ARRAY_DESC`
#[cfg(feature = "test-hooks")]
#[repr(C)]
struct ArrayDesc {
    dtype: u8,
    scale: i8,
    length: u16,
    field: [u8; 32],
    relation: [u8; 32],
    dimensions: i16,
    flags: i16,
    bounds: [[i16; 2]; 16],
}

#[cfg(feature = "test-hooks")]
impl Transaction<'_> {
    /// 测试用:新建一个下标从 1 开始的 INTEGER 数组,然后以它的标识为参数执行 `sql`。
    pub fn insert_array(&self, sql: &str, relation: &str, field: &str, values: &mut [i32]) -> Result<(), FbError> {
        type PutSlice = unsafe extern "system" fn(
            *mut isize, *mut Handle, *mut Handle, *mut i64, *const ArrayDesc, *mut i32, *mut i32,
        ) -> isize;
        let name = |s: &str| {
            let mut out = [0; 32];
            out[..s.len()].copy_from_slice(s.as_bytes());
            out
        };
        // 8 = blr_long
        let mut desc = ArrayDesc {
            dtype: 8, scale: 0, length: 4, field: name(field), relation: name(relation), dimensions: 1, flags: 0,
            bounds: [[0; 2]; 16],
        };
        desc.bounds[0] = [1, values.len() as i16];
        let (mut id, mut len) = (0i64, 4 * values.len() as i32);
        // SAFETY: 签名与 ibase.h 一致;各指针有效,长度如实传入。
        unsafe {
            let put = self.db.fb._lib.get::<PutSlice>(b"isc_array_put_slice").expect("引擎有这个函数");
            self.db.fb.call(|status| {
                put(status, self.db.handle.as_ptr(), self.handle.as_ptr(), &mut id, &desc, values.as_mut_ptr(), &mut len)
            })?;
        }
        self.query(sql, &[Value::Int(id)]).map(drop)
    }
}

/// 复制 BLOB 失败在哪一侧。
#[derive(Debug)]
pub enum CopyError {
    /// 读不出来。
    Read(FbError),
    /// 写不进去。
    Write(FbError),
}

/// 把一个 BLOB 逐段复制到另一个连接,返回它在那里的标识。保留分段方式和类型(分段或流)。
/// 每次只在内存中放一段。
pub fn copy_blob(from: &Transaction, id: i64, to: &Transaction) -> Result<i64, CopyError> {
    let source = from.open_blob(id).map_err(CopyError::Read)?;
    let (total, stream) = source.info().map_err(CopyError::Read)?;
    let (target, new_id) = to.create_blob(stream).map_err(CopyError::Write)?;
    let mut segment = segment_buffer();
    let mut done = 0u64;
    // 损坏的 BLOB 可能比声明的长,甚至没有尽头;也可能提前结束而引擎不报错。
    let wrong = |done| CopyError::Read(FbError::ours(format!("BLOB 应有 {total} 字节,实际读到 {done} 字节")));
    while let Some(len) = source.read(&mut segment).map_err(CopyError::Read)? {
        done += len as u64;
        if done > total {
            return Err(wrong(done));
        }
        target.write(&segment[..len]).map_err(CopyError::Write)?;
    }
    if done != total {
        return Err(wrong(done));
    }
    target.finish().map_err(CopyError::Write)?;
    Ok(new_id)
}

/// 一段的长度以 u16 表示,所以这样大的缓冲区每次总能读完一段。
fn segment_buffer() -> Vec<u8> {
    vec![0; usize::from(u16::MAX)]
}

/// 一个打开的 BLOB。Drop 时关闭;没有写完的新 BLOB 则丢弃。
struct Blob<'f> {
    fb: &'f Fb,
    handle: Cell<Handle>,
    new: bool,
}

impl Blob<'_> {
    /// 读下一段,返回它的长度。读完时返回 None。
    fn read(&self, segment: &mut [u8]) -> Result<Option<usize>, FbError> {
        let size = u16::try_from(segment.len()).expect("缓冲区不超过一段的最大长度");
        let mut len = 0u16;
        // SAFETY: BLOB 已打开;缓冲区长度如实传入。
        let result = self.fb.call(|status| unsafe {
            (self.fb.api.isc_get_segment)(status, self.handle.as_ptr(), &mut len, size, segment.as_mut_ptr())
        });
        match result {
            Ok(()) => Ok(Some(len.into())),
            Err(e) if e.gds.first() == Some(&ISC_SEGSTR_EOF) => Ok(None),
            // 流类型的 BLOB 后面还有内容时这样返回,这次的内容是有效的。
            Err(e) if e.gds.first() == Some(&ISC_SEGMENT) => Ok(Some(len.into())),
            Err(e) => Err(e),
        }
    }

    fn write(&self, segment: &[u8]) -> Result<(), FbError> {
        let len = u16::try_from(segment.len()).expect("一段不超过最大长度");
        // SAFETY: BLOB 是新建的,还没有关闭;长度如实传入。
        self.fb.call(|status| unsafe {
            (self.fb.api.isc_put_segment)(status, self.handle.as_ptr(), len, segment.as_ptr())
        })
    }

    /// 新 BLOB 已写完。
    fn finish(self) -> Result<(), FbError> {
        // SAFETY: 句柄由引擎给出;成功后引擎把它清零。
        self.fb.call(|status| unsafe { (self.fb.api.isc_close_blob)(status, self.handle.as_ptr()) })
    }

    /// 总字节数,以及是否为流。
    fn info(&self) -> Result<(u64, bool), FbError> {
        let items = [ISC_INFO_BLOB_TOTAL_LENGTH, ISC_INFO_BLOB_TYPE];
        let mut buf = [0u8; 64];
        // SAFETY: 两个缓冲区的长度如实传入;BLOB 已打开。
        self.fb.call(|status| unsafe {
            (self.fb.api.isc_blob_info)(
                status,
                self.handle.as_ptr(),
                items.len() as i16,
                items.as_ptr(),
                buf.len() as i16,
                buf.as_mut_ptr(),
            )
        })?;
        let number = |value: &[u8]| value.iter().rev().fold(0u64, |n, &b| n << 8 | u64::from(b));
        let parsed = info_item(&buf, items[0]).and_then(|(total, rest)| Some((number(total), info_item(rest, items[1])?.0)));
        match parsed {
            Some((total, kind)) => Ok((total, number(kind) != 0)),
            None => Err(FbError::ours(format!("无法识别的 BLOB 信息: {:02x?}", &buf[..16]))),
        }
    }
}

impl Drop for Blob<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let api = &self.fb.api;
            let end = if self.new { api.isc_cancel_blob } else { api.isc_close_blob };
            // SAFETY: 句柄由引擎给出,只关闭一次。只读打开的,关闭失败不影响已读出的内容。
            let _ = self.fb.call(|status| unsafe { end(status, self.handle.as_ptr()) });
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

/// 一条编译好的语句,可以反复执行。Drop 时释放。
pub struct Statement<'d> {
    db: &'d Db<'d>,
    handle: Cell<Handle>,
    input: Sqlda,
    out: Sqlda,
}

impl Statement<'_> {
    /// 描述区容量不够时,按实际个数重新分配再描述一次。
    fn describe(&mut self, params: bool) -> Result<(), FbError> {
        let fb = self.db.fb;
        let (da, describe) = if params {
            (&mut self.input, fb.api.isc_dsql_describe_bind)
        } else {
            (&mut self.out, fb.api.isc_dsql_describe)
        };
        if da.described() > da.capacity() {
            *da = Sqlda::new(da.described());
            // SAFETY: 语句已编译;描述区的容量写在它的头部,引擎不会写到容量之外。
            fb.call(|status| unsafe { describe(status, self.handle.as_ptr(), self.db.dialect, da.as_mut_ptr()) })?;
        }
        Ok(())
    }

    /// 结果中各列的类型。
    pub fn columns(&mut self) -> Vec<Column> {
        self.out.columns()
    }

    /// 执行语句。查询的上一次结果必须已经读完或用 [`Statement::close_cursor`] 关闭。
    pub fn execute(&mut self, tx: &Transaction, params: &[Value]) -> Result<(), FbError> {
        self.input.bind_input(params)?;
        let fb = self.db.fb;
        // SAFETY: 语句已编译;input 的个数与语句的参数个数一致,各指针指向足够长的缓冲区。
        fb.call(|status| unsafe {
            (fb.api.isc_dsql_execute)(
                status,
                tx.handle.as_ptr(),
                self.handle.as_ptr(),
                self.db.dialect,
                self.input.as_mut_ptr(),
            )
        })
    }

    /// 读取下一行;没有更多行、或语句不是查询时返回 None。
    pub fn fetch(&mut self) -> Result<Option<Vec<Value>>, FbError> {
        if self.out.described() == 0 {
            return Ok(None);
        }
        let fb = self.db.fb;
        let mut end = false;
        // SAFETY: 语句已执行;out 的各指针指向按描述的长度分配的缓冲区。
        fb.call(|status| unsafe {
            let code = (fb.api.isc_dsql_fetch)(status, self.handle.as_ptr(), self.db.dialect, self.out.as_mut_ptr());
            end = code == FETCH_END;
            // 读完不是错误,此时错误向量中没有内容。
            if end { 0 } else { code }
        })?;
        if end { Ok(None) } else { self.out.row().map(Some) }
    }

    /// 结束一次查询,之后可以再次执行。没有打开的查询时引擎会报错,可以忽略。
    pub fn close_cursor(&self) -> Result<(), FbError> {
        let fb = self.db.fb;
        // SAFETY: 句柄有效;DSQL_CLOSE 只关闭游标,语句仍然可用。
        fb.call(|status| unsafe { (fb.api.isc_dsql_free_statement)(status, self.handle.as_ptr(), DSQL_CLOSE) })
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        if self.handle.get() != 0 {
            let fb = self.db.fb;
            // SAFETY: 句柄由引擎给出,只释放一次。
            let _ = fb.call(|status| unsafe { (fb.api.isc_dsql_free_statement)(status, self.handle.as_ptr(), DSQL_DROP) });
        }
    }
}
