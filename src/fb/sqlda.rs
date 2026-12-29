//! `XSQLDA` 描述区:语句的参数和结果列。

use std::mem::{offset_of, size_of};

use super::{
    consts::*,
    db::{Column, Value},
    FbError,
};

/// 与 `sqlda_pub.h` 逐字段一致。
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct XSqlVar {
    sqltype: i16,
    /// 小数位数的相反数;BLOB 则是字符集。
    sqlscale: i16,
    /// 文本是字符集,BLOB 是子类型。
    sqlsubtype: i16,
    sqllen: i16,
    sqldata: *mut u8,
    sqlind: *mut i16,
    sqlname_length: i16,
    sqlname: [u8; 32],
    relname_length: i16,
    relname: [u8; 32],
    ownname_length: i16,
    ownname: [u8; 32],
    aliasname_length: i16,
    aliasname: [u8; 32],
}

#[repr(C)]
pub(super) struct XSqlda {
    version: i16,
    sqldaid: [u8; 8],
    sqldabc: i32,
    /// 分配的列数。
    sqln: i16,
    /// 实际的列数,可能大于 `sqln`。
    sqld: i16,
    sqlvar: [XSqlVar; 1],
}

// 32 位引擎的布局。
const _: () = assert!(size_of::<XSqlVar>() == 152 && offset_of!(XSqlda, sqlvar) == 20);

const SQLDA_VERSION1: i16 = 1;

/// 描述区和它指向的数据缓冲区。
pub(super) struct Sqlda {
    /// `XSQLDA`,用 u64 保证对齐。
    da: Vec<u64>,
    cols: Vec<Col>,
    data: Vec<u64>,
    nulls: Vec<i16>,
    /// 引擎描述的参数类型。绑定时会改动描述区,重复绑定之前要还原,否则会按上一行的类型理解。
    params: Vec<XSqlVar>,
}

/// 一列在 `data` 中的位置。引擎写入时按 `XSQLVAR` 的长度,读取时按这里的。
struct Col {
    sqltype: i16,
    /// 以 u64 计。
    start: usize,
    /// 以字节计,不含 VARYING 的长度前缀。
    len: usize,
}

impl Sqlda {
    pub fn new(capacity: usize) -> Sqlda {
        let bytes = offset_of!(XSqlda, sqlvar) + capacity * size_of::<XSqlVar>();
        let mut da = vec![0u64; bytes.div_ceil(8).max(size_of::<XSqlda>().div_ceil(8))];
        let header = da.as_mut_ptr().cast::<XSqlda>();
        // SAFETY: 缓冲区不小于一个 XSQLDA,已对齐;全 0 对其中的整数和指针都是有效值。
        unsafe {
            (*header).version = SQLDA_VERSION1;
            (*header).sqln = i16::try_from(capacity).expect("列数由引擎以 i16 给出");
        }
        Sqlda { da, cols: Vec::new(), data: Vec::new(), nulls: Vec::new(), params: Vec::new() }
    }

    /// 引擎报告的列数,可能超过 `capacity`,此时要按它重新分配并再描述一次。
    pub fn described(&self) -> usize {
        // SAFETY: 同 new。
        usize::try_from(unsafe { (*self.da.as_ptr().cast::<XSqlda>()).sqld }).unwrap_or(0)
    }

    pub fn capacity(&self) -> usize {
        capacity(&self.da)
    }

    /// 传给引擎的指针。每次都重新指向数据缓冲区;在下次访问 `self` 之前有效。
    pub fn as_mut_ptr(&mut self) -> *mut XSqlda {
        let data = self.data.as_mut_ptr();
        let nulls = self.nulls.as_mut_ptr();
        for (i, (var, col)) in vars(&mut self.da).iter_mut().zip(&self.cols).enumerate() {
            // SAFETY: allocate 分配的 data 和 nulls 覆盖每一列,start 和 i 都在范围内。
            unsafe {
                var.sqldata = data.add(col.start).cast();
                var.sqlind = nulls.add(i);
            }
        }
        self.da.as_mut_ptr().cast()
    }

    /// 按 `XSQLVAR` 当前的类型和长度分配数据缓冲区。执行查询之前必须调用。
    pub fn allocate(&mut self) {
        let mut size = 0;
        let mut cols = Vec::new();
        for var in vars(&mut self.da) {
            // 总是带上空值指示。
            var.sqltype |= 1;
            let len = usize::from(var.sqllen as u16);
            cols.push(Col { sqltype: var.sqltype & !1, start: size, len });
            // 2 字节留给 VARYING 的长度前缀;向上取整后至少 8 字节,读取固定长度的类型时不会越界。
            size += (len + 2).div_ceil(8);
        }
        self.nulls = vec![0; cols.len()];
        self.data = vec![0; size];
        self.cols = cols;
    }

    /// 各列的类型。
    pub fn columns(&mut self) -> Vec<Column> {
        let column = |v: &XSqlVar| Column { sqltype: v.sqltype & !1, scale: v.sqlscale, subtype: v.sqlsubtype };
        vars(&mut self.da).iter().map(column).collect()
    }

    /// 取出引擎刚写入的一行。
    pub fn row(&self) -> Result<Vec<Value>, FbError> {
        self.cols
            .iter()
            .zip(&self.nulls)
            .map(|(col, &null)| if null < 0 { Ok(Value::Null) } else { self.value(col) })
            .collect()
    }

    fn value(&self, col: &Col) -> Result<Value, FbError> {
        let data = &bytes(&self.data)[col.start * 8..];
        let i32_at = |at: usize| i32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let i64_le = || i64::from_le_bytes(data[..8].try_into().unwrap());
        Ok(match col.sqltype {
            SQL_TEXT => Value::Bytes(data[..col.len].to_vec()),
            SQL_VARYING => {
                let len = usize::from(u16::from_le_bytes([data[0], data[1]]));
                if len > col.len {
                    return Err(FbError::ours(format!("引擎返回的文本长度 {len} 超过列的长度 {}", col.len)));
                }
                Value::Bytes(data[2..2 + len].to_vec())
            }
            SQL_SHORT => Value::Int(i16::from_le_bytes([data[0], data[1]]).into()),
            SQL_LONG | SQL_TYPE_DATE => Value::Int(i32_at(0).into()),
            SQL_TYPE_TIME => Value::Int((i32_at(0) as u32).into()),
            SQL_TIMESTAMP => Value::Int(i64::from(i32_at(0)) << 32 | i64::from(i32_at(4) as u32)),
            SQL_INT64 | SQL_BLOB | SQL_ARRAY | SQL_QUAD => Value::Int(i64_le()),
            SQL_FLOAT => Value::Double(f32::from_bits(i32_at(0) as u32).into()),
            SQL_DOUBLE => Value::Double(f64::from_bits(i64_le() as u64)),
            other => return Err(FbError::ours(format!("不支持的列类型 {other}"))),
        })
    }

    /// 把参数写入描述区。引擎已经描述过各参数的类型。
    pub fn bind_input(&mut self, params: &[Value]) -> Result<(), FbError> {
        let count = self.described();
        if count != params.len() {
            return Err(FbError::ours(format!("语句需要 {count} 个参数,给出了 {} 个", params.len())));
        }
        assert!(count <= self.capacity(), "应先按参数个数分配");
        if self.params.is_empty() {
            self.params = vars(&mut self.da).to_vec();
        } else {
            vars(&mut self.da).copy_from_slice(&self.params);
        }
        let mut encoded = Vec::new();
        for (var, param) in vars(&mut self.da).iter_mut().zip(params) {
            encoded.push(encode(var, param)?);
        }
        self.allocate();
        for (i, data) in encoded.iter().enumerate() {
            match data {
                None => self.nulls[i] = -1,
                Some(data) => {
                    let at = self.cols[i].start * 8;
                    bytes_mut(&mut self.data)[at..at + data.len()].copy_from_slice(data);
                }
            }
        }
        Ok(())
    }
}

/// 缓冲区能容纳的列数。
fn capacity(da: &[u64]) -> usize {
    (std::mem::size_of_val(da) - offset_of!(XSqlda, sqlvar)) / size_of::<XSqlVar>()
}

/// 已描述的各列。
fn vars(da: &mut [u64]) -> &mut [XSqlVar] {
    let capacity = capacity(da);
    let header = da.as_mut_ptr().cast::<XSqlda>();
    // SAFETY: 缓冲区由 Sqlda::new 分配,其中有 capacity 个 XSQLVAR,紧接在头部之后;偏移 20 和类型的
    // 对齐都是 4。从整块缓冲区的指针推算,而不是从长度为 1 的 sqlvar 字段。
    unsafe {
        let count = usize::try_from((*header).sqld).unwrap_or(0).min(capacity);
        let first = header.cast::<u8>().add(offset_of!(XSqlda, sqlvar)).cast();
        std::slice::from_raw_parts_mut(first, count)
    }
}

/// 确定一个参数以什么类型发送,返回它的数据;空值返回 `None`,沿用描述的类型。
fn encode(var: &mut XSqlVar, param: &Value) -> Result<Option<Vec<u8>>, FbError> {
    let (described, scale, charset) = (var.sqltype & !1, var.sqlscale, var.sqlsubtype);
    let mut send = |sqltype, len: usize, sqlscale, sqlsubtype| {
        var.sqltype = sqltype;
        var.sqllen = i16::try_from(len).map_err(|_| FbError::ours(format!("参数过长: {len} 字节")))?;
        var.sqlscale = sqlscale;
        var.sqlsubtype = sqlsubtype;
        Ok::<(), FbError>(())
    };
    let out_of_range = |n: &i64| FbError::ours(format!("日期或时间超出范围: {n}"));
    Ok(Some(match param {
        Value::Null => return Ok(None),
        Value::Int(n) => match described {
            SQL_TYPE_DATE => i32::try_from(*n).map_err(|_| out_of_range(n))?.to_le_bytes().to_vec(),
            SQL_TYPE_TIME => u32::try_from(*n).map_err(|_| out_of_range(n))?.to_le_bytes().to_vec(),
            SQL_TIMESTAMP => [((n >> 32) as i32).to_le_bytes(), (*n as u32).to_le_bytes()].concat(),
            SQL_BLOB | SQL_ARRAY | SQL_QUAD => n.to_le_bytes().to_vec(),
            _ => {
                // 数值列:沿用描述的小数位数,这样读出的原始整数能原样写回。
                let scale = if matches!(described, SQL_SHORT | SQL_LONG | SQL_INT64) { scale } else { 0 };
                send(SQL_INT64, 8, scale, 0)?;
                n.to_le_bytes().to_vec()
            }
        },
        Value::Double(f) => {
            send(SQL_DOUBLE, 8, 0, 0)?;
            f.to_le_bytes().to_vec()
        }
        // 与描述一致,例如 DB_KEY 是 CHAR(8)。
        Value::Bytes(b) if described == SQL_TEXT => {
            send(SQL_TEXT, b.len(), 0, charset)?;
            b.clone()
        }
        Value::Bytes(b) => {
            let charset = if matches!(described, SQL_TEXT | SQL_VARYING) { charset } else { 0 };
            send(SQL_VARYING, b.len(), 0, charset)?;
            [&(b.len() as u16).to_le_bytes()[..], b].concat()
        }
    }))
}

fn bytes(data: &[u64]) -> &[u8] {
    // SAFETY: u64 的内存可以按字节读取,长度一致。
    unsafe { std::slice::from_raw_parts(data.as_ptr().cast(), std::mem::size_of_val(data)) }
}

fn bytes_mut(data: &mut [u64]) -> &mut [u8] {
    // SAFETY: 同 bytes;任何字节对 u64 都有效。
    unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr().cast(), std::mem::size_of_val(data)) }
}
