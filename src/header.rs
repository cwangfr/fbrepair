//! 数据库文件头解析。输入按定义就是损坏的文件,所有偏移和长度都不可信。

/// 页头 16 字节、固定字段和可变数据区起点之前的全部内容。
const FIXED_LEN: usize = 96;
const PAGE_TYPE_HEADER: u8 = 1;
/// ODS 主版本字段的最高位:Firebird 2.0 起置位。
const ODS_FIREBIRD_FLAG: u16 = 0x8000;
const HDR_END: u8 = 0;
const HDR_SECONDARY_FILE: u8 = 3;

const FLAG_FORCE_WRITE: u16 = 0x2;
const FLAG_READ_ONLY: u16 = 0x200;
const FLAG_BACKUP_MASK: u16 = 0xC00;
const FLAG_SHUTDOWN_MASK: u16 = 0x1080;

pub(crate) fn valid_page_size(page_size: u16) -> bool {
    matches!(page_size, 1024 | 2048 | 4096 | 8192 | 16384)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub page_size: u16,
    /// 磁盘上的原值,含 Firebird 标志位 0x8000(2.5 写的是 0x800B)。
    pub ods_major: u16,
    pub ods_minor: u16,
    pub flags: u16,
    pub multi_file: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    NotFirebird,
    TooShort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Full,
    OldOds,
    /// 附带给运维人员看的原因。
    Unsupported(&'static str),
}

impl Header {
    /// 传入文件开头的内容,最好是整个第一页(至少 1024 字节)。
    pub fn parse(first_page: &[u8]) -> Result<Header, HeaderError> {
        if first_page.len() < FIXED_LEN {
            return Err(HeaderError::TooShort);
        }
        let word = |at: usize| u16::from_le_bytes([first_page[at], first_page[at + 1]]);
        let page_size = word(16);
        if first_page[0] != PAGE_TYPE_HEADER || !valid_page_size(page_size) {
            return Err(HeaderError::NotFirebird);
        }
        let end = first_page.len().min(page_size as usize);
        Ok(Header {
            page_size,
            ods_major: word(18),
            ods_minor: word(62),
            flags: word(42),
            multi_file: has_secondary_file(&first_page[FIXED_LEN..end]),
        })
    }

    pub fn forced_writes(&self) -> bool {
        self.flags & FLAG_FORCE_WRITE != 0
    }

    pub fn read_only(&self) -> bool {
        self.flags & FLAG_READ_ONLY != 0
    }

    pub fn shutdown(&self) -> bool {
        self.flags & FLAG_SHUTDOWN_MASK != 0
    }

    pub fn in_nbackup(&self) -> bool {
        self.flags & FLAG_BACKUP_MASK != 0
    }
}

pub fn support(h: &Header) -> Support {
    let major = h.ods_major & !ODS_FIREBIRD_FLAG;
    // ODS 10 及更早没有标志位,所以先按版本号判断“太旧”。
    if major < 11 {
        return Support::Unsupported(
            "这个数据库由很旧版本的数据库软件创建,本工具处理不了,请联系技术人员。",
        );
    }
    if h.ods_major & ODS_FIREBIRD_FLAG == 0 {
        return Support::Unsupported(
            "这不是本工具支持的 Firebird 2 数据库文件,请联系技术人员。",
        );
    }
    if major > 11 || h.ods_minor > 2 {
        return Support::Unsupported(
            "这个数据库由更新版本的数据库软件创建,本工具处理不了,请联系技术人员。",
        );
    }
    if h.multi_file {
        return Support::Unsupported(
            "这个数据库分成了多个文件存放,本工具处理不了,请联系技术人员。",
        );
    }
    if h.in_nbackup() {
        return Support::Unsupported(
            "这个数据库停在备份模式,还没有恢复正常,请先联系技术人员结束备份。",
        );
    }
    if h.ods_minor < 2 {
        Support::OldOds
    } else {
        Support::Full
    }
}

/// 可变数据区是一串“类型、长度、数据”,类型 0 结束。
/// 数据区损坏(越界、没有结束标记)时,只认损坏之前看到的内容。
fn has_secondary_file(mut items: &[u8]) -> bool {
    loop {
        match *items {
            [HDR_SECONDARY_FILE, ..] => return true,
            [HDR_END, ..] => return false,
            [_, len, ..] => items = items.get(2 + len as usize..).unwrap_or(&[]),
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(page_size: u16, ods: u16, minor: u16, flags: u16, clumplets: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 1024];
        p[0] = 1;
        p[16..18].copy_from_slice(&page_size.to_le_bytes());
        p[18..20].copy_from_slice(&ods.to_le_bytes());
        p[42..44].copy_from_slice(&flags.to_le_bytes());
        p[62..64].copy_from_slice(&minor.to_le_bytes());
        p[96..96 + clumplets.len()].copy_from_slice(clumplets);
        p
    }

    fn support_of(p: &[u8]) -> Support {
        support(&Header::parse(p).unwrap())
    }

    fn reason(p: &[u8]) -> &'static str {
        match support_of(p) {
            Support::Unsupported(r) => r,
            other => panic!("应为 Unsupported,实际 {other:?}"),
        }
    }

    #[test]
    fn parses_ods_11_2() {
        let h = Header::parse(&page(4096, 0x800B, 2, 0, &[])).unwrap();
        assert_eq!(
            h,
            Header { page_size: 4096, ods_major: 0x800B, ods_minor: 2, flags: 0, multi_file: false }
        );
        assert_eq!(support(&h), Support::Full);
    }

    #[test]
    fn ods_11_1_is_old() {
        assert_eq!(support_of(&page(4096, 0x800B, 1, 0, &[])), Support::OldOds);
        assert_eq!(support_of(&page(4096, 0x800B, 0, 0, &[])), Support::OldOds);
    }

    #[test]
    fn rejects_ods12_multifile_nbackup() {
        let newer = reason(&page(4096, 0x800C, 0, 0, &[]));
        assert_eq!(reason(&page(4096, 0x800B, 3, 0, &[])), newer);
        let older = reason(&page(4096, 10, 1, 0, &[]));
        let not_firebird = reason(&page(4096, 11, 2, 0, &[]));
        let multi = reason(&page(4096, 0x800B, 2, 0, &[HDR_SECONDARY_FILE, 1, b'x', HDR_END]));
        let backup = reason(&page(4096, 0x800B, 2, 0x400, &[]));
        assert_eq!(reason(&page(4096, 0x800B, 2, 0x800, &[])), backup);
        // 旧版本的多文件库同样不支持。
        assert_eq!(reason(&page(4096, 0x800B, 1, 0, &[HDR_SECONDARY_FILE, 0])), multi);

        let all = [newer, older, not_firebird, multi, backup];
        for (i, a) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(a), "原因文字重复:{a}");
            for jargon in ["ODS", "nbackup", "gfix", "gbak", "mend"] {
                assert!(!a.contains(jargon), "原因文字含术语:{a}");
            }
        }
    }

    #[test]
    fn rejects_garbage_short_and_bad_page_size() {
        assert_eq!(Header::parse(&[0; 1024]), Err(HeaderError::NotFirebird));
        assert_eq!(Header::parse(&[0; 10]), Err(HeaderError::TooShort));
        assert_eq!(Header::parse(&[]), Err(HeaderError::TooShort));
        let good = page(4096, 0x800B, 2, 0, &[]);
        assert_eq!(Header::parse(&good[..95]), Err(HeaderError::TooShort));
        assert!(Header::parse(&good[..96]).is_ok());
        for size in [0, 512, 1000, 4097, 32768] {
            let p = page(size, 0x800B, 2, 0, &[]);
            assert_eq!(Header::parse(&p), Err(HeaderError::NotFirebird), "{size}");
        }
        for size in [1024, 2048, 4096, 8192, 16384] {
            assert!(Header::parse(&page(size, 0x800B, 2, 0, &[])).is_ok(), "{size}");
        }
    }

    #[test]
    fn rejects_wrong_page_type() {
        let mut p = page(4096, 0x800B, 2, 0, &[]);
        p[0] = 5;
        assert_eq!(Header::parse(&p), Err(HeaderError::NotFirebird));
    }

    #[test]
    fn finds_secondary_file_after_other_items() {
        let p = page(4096, 0x800B, 2, 0, &[1, 2, b'a', b'b', HDR_SECONDARY_FILE, 1, b'c', HDR_END]);
        assert!(Header::parse(&p).unwrap().multi_file);
        // 结束标记之后的内容不算。
        let p = page(4096, 0x800B, 2, 0, &[HDR_END, HDR_SECONDARY_FILE, 0]);
        assert!(!Header::parse(&p).unwrap().multi_file);
    }

    #[test]
    fn survives_malformed_variable_data() {
        // 没有结束标记,长度一路越过缓冲区末尾。
        let mut p = page(4096, 0x800B, 2, 0, &[]);
        p[96..].fill(0xFF);
        assert!(!Header::parse(&p).unwrap().multi_file);
        // 类型字节是缓冲区最后一个字节,没有长度字节。
        assert!(!Header::parse(&p[..97]).unwrap().multi_file);
        // 损坏之前已经看到类型 3。
        p[96] = HDR_SECONDARY_FILE;
        assert!(Header::parse(&p).unwrap().multi_file);
        assert!(Header::parse(&p[..97]).unwrap().multi_file);
    }

    #[test]
    fn variable_data_stops_at_page_end() {
        let mut p = page(1024, 0x800B, 2, 0, &[]);
        p.extend_from_slice(&[0; 1024]);
        for i in (96..1024).step_by(2) {
            p[i] = 1;
        }
        p[1024] = HDR_SECONDARY_FILE;
        assert!(!Header::parse(&p).unwrap().multi_file);
    }

    #[test]
    fn flag_accessors() {
        let h = |flags| Header::parse(&page(4096, 0x800B, 2, flags, &[])).unwrap();
        assert!(h(0x2).forced_writes() && !h(0).forced_writes());
        assert!(h(0x200).read_only() && !h(0x2).read_only());
        assert!(h(0x80).shutdown() && h(0x1000).shutdown() && !h(0x200).shutdown());
        assert!(h(0x400).in_nbackup() && h(0x800).in_nbackup() && !h(0x1080).in_nbackup());
    }
}
