//! 不经过引擎扫描数据页,找出某表可能存在的记录号。
//! 文件可能已损坏,页里的每个数都不可信。

use std::{
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
};

use crate::header::valid_page_size;

pub(crate) const PAGE_TYPE_DATA: u8 = 5;
/// 数据页行目录的起点,每项为 offset u16、length u16。
const DIR_START: usize = 24;
/// 记录头长度(到行数据为止)。
pub(crate) const RECORD_HEADER_LEN: usize = 13;
/// chain、fragment、blob:这些行不是一条记录的主体。
///
/// deleted(1)不在其中:删除它的事务可能没有提交(程序崩溃、断电),那么这一行仍然有效。
/// 真正删除了的,引擎按 DB_KEY 查询时会说没有这一行。
pub(crate) const NOT_PRIMARY: u16 = OLD_VERSION | FRAGMENT | BLOB;
/// chain:一条记录的旧版本。
const OLD_VERSION: u16 = 2;
pub(crate) const FRAGMENT: u16 = 4;
pub(crate) const BLOB: u16 = 16;
/// DB_KEY 用 40 位保存“记录号 + 1”。
const MAX_RECORD_NO: u64 = (1 << 40) - 2;

pub fn max_records_per_page(page_size: u16) -> u64 {
    // 页头 24 字节加首个目录项共 28;每行至少占目录项 4 字节和记录头 13 字节。
    u64::from(page_size.saturating_sub(28)) / 17
}

/// `RDB$DB_KEY` 的 8 字节形式。`record_no` 不得超过 2^40 - 2;
/// [`candidate_records`] 返回的记录号都满足这一点。
pub fn db_key(relation_id: u16, record_no: u64) -> [u8; 8] {
    debug_assert!(record_no <= MAX_RECORD_NO, "记录号超出 DB_KEY 范围: {record_no}");
    let stored = (record_no + 1).to_le_bytes();
    let [r0, r1] = relation_id.to_le_bytes();
    [r0, r1, 0, stored[4], stored[0], stored[1], stored[2], stored[3]]
}

/// 从头逐页读取整个文件,`each` 返回 false 时停止。末尾不足一页的部分忽略。
pub(crate) fn each_page(
    f: &mut (impl Read + Seek),
    page_size: u16,
    each: impl FnMut(u32, &[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    each_page_from(f, page_size, 0, each)
}

/// 同 [`each_page`],从第 `first` 页开始。
pub(crate) fn each_page_from(
    f: &mut (impl Read + Seek),
    page_size: u16,
    first: u32,
    mut each: impl FnMut(u32, &[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    if !valid_page_size(page_size) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "页大小无效"));
    }
    f.seek(SeekFrom::Start(u64::from(first) * u64::from(page_size)))?;
    let mut page = vec![0u8; page_size as usize];
    for number in first.. {
        match f.read_exact(&mut page) {
            Ok(()) if each(number, &page)? => {}
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 扫描整个文件,返回某表的候选记录号,升序去重。
/// 内存不足时返回错误,而不是让 32 位进程中止。
pub fn candidate_records(
    f: &mut (impl Read + Seek),
    page_size: u16,
    relation_id: u16,
) -> io::Result<Vec<u64>> {
    let mut found = Vec::new();
    each_page(f, page_size, |_, page| {
        // 一页最多加入这么多项,scan_page 不会再分配内存。
        let most = max_records_per_page(page_size) as usize;
        found.try_reserve(most).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        scan_page(page, relation_id, &mut found);
        Ok(true)
    })?;
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// 一个数据页:属于哪张表,在表中的序号,在文件中的页号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageRef {
    pub relation: u16,
    pub sequence: u32,
    pub page: u32,
}

/// 数据页页头中的标志:只存放很长的记录的后半部分。引擎按页号直接找到它们,不登记在指针页中,序号总是 0。
const ONLY_FRAGMENTS: u8 = 1;

/// 同 [`data_page`],但不包括只存放长记录后半部分的页。
pub(crate) fn listed_page(page: &[u8], number: u32) -> Option<PageRef> {
    data_page(page, number).filter(|_| page[1] & ONLY_FRAGMENTS == 0)
}

/// 第 `number` 页如果是数据页,它属于哪张表。
pub(crate) fn data_page(page: &[u8], number: u32) -> Option<PageRef> {
    let sequence = i32::from_le_bytes([page[16], page[17], page[18], page[19]]);
    let sequence = u32::try_from(sequence).ok().filter(|_| page[0] == PAGE_TYPE_DATA)?;
    Some(PageRef { relation: u16::from_le_bytes([page[20], page[21]]), sequence, page: number })
}

/// 扫描整个文件,列出所有表的数据页,按 `(relation, sequence, page)` 升序。`each` 逐页调用。
/// 内存不足时返回错误。
pub fn data_pages(
    f: &mut (impl Read + Seek),
    page_size: u16,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Vec<PageRef>> {
    let mut found = Vec::new();
    each_page(f, page_size, |number, page| {
        each(page)?;
        if let Some(p) = data_page(page, number) {
            found.try_reserve(1).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            found.push(p);
        }
        Ok(true)
    })?;
    found.sort_unstable();
    Ok(found)
}

/// 一页上某表的候选记录号,升序。不是这张表的数据页时为空。`page` 必须是一整页。
pub fn records_on(page: &[u8], relation: u16) -> Vec<u64> {
    let mut found = Vec::new();
    scan_page(page, relation, &mut found);
    found
}

/// `RDB$FILES` 的表编号。它记录影子文件,也记录增量备份(nbackup)用过的差异文件。
const RDB_FILES: u16 = 10;
/// `RDB$FILES` 一条记录解压后的长度,以及其中 `RDB$SHADOW_NUMBER` 的位置和序号。
const FILES_LEN: usize = 276;
const FILES_SHADOW: usize = 274;
const FILES_SHADOW_FIELD: usize = 5;
/// 记录头标志:内容只是与另一版本的差异;内容分成多段。
pub(crate) const DELTA: u16 = 32;
pub(crate) const INCOMPLETE: u16 = 8;

/// 这一页是否定义了(或刚删除、还能看到)影子文件。不经过引擎:引擎一打开副本就会打开生产环境的影子文件。
///
/// 检查所有版本的记录:删除没有提交时,旧版本仍然有效。读不懂的记录一律当作影子文件。
pub(crate) fn page_has_shadow(page: &[u8]) -> bool {
    let word = |at: usize| u16::from_le_bytes([page[at], page[at + 1]]);
    if page[0] != PAGE_TYPE_DATA || word(20) != RDB_FILES {
        return false;
    }
    let rows = usize::from(word(22)).min(max_records_per_page(page.len() as u16) as usize);
    (0..rows).any(|slot| {
        let entry = DIR_START + 4 * slot;
        let (offset, len) = (usize::from(word(entry)), usize::from(word(entry + 2)));
        if offset == 0 {
            return false;
        }
        if len < RECORD_HEADER_LEN || offset + len > page.len() {
            return true;
        }
        let flags = word(offset + 10);
        // 删除标记本身没有内容,被删除的内容在它的旧版本中。
        if flags & 1 != 0 {
            return false;
        }
        if flags & (DELTA | INCOMPLETE | 4) != 0 {
            return true;
        }
        match unpack(&page[offset + RECORD_HEADER_LEN..offset + len], FILES_LEN) {
            Some(record) => {
                let null = record[0] & (1 << FILES_SHADOW_FIELD) != 0;
                !null && record[FILES_SHADOW..FILES_SHADOW + 2] != [0, 0]
            }
            None => true,
        }
    })
}

/// 解压一条记录:正数 n 之后是 n 个原样的字节,负数 -n 之后的一个字节重复 n 次。长度不是 `len` 时返回 None。
pub(crate) fn unpack(mut data: &[u8], len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let (&control, rest) = data.split_first()?;
        let n = usize::from((control as i8).unsigned_abs());
        if n == 0 || out.len() + n > len {
            return None;
        }
        if (control as i8) > 0 {
            out.extend_from_slice(rest.get(..n)?);
            data = &rest[n..];
        } else {
            out.resize(out.len() + n, *rest.first()?);
            data = &rest[1..];
        }
    }
    // 记录很短时引擎用 0 补足长度。
    data.iter().all(|&b| b == 0).then_some(out)
}

/// 同 [`unpack`],但不知道解压后的长度。压缩的内容不合法时在那里停止。
pub(crate) fn expand(mut data: &[u8], out: &mut Vec<u8>) {
    while let [control, rest @ ..] = data {
        let n = usize::from((*control as i8).unsigned_abs());
        // 记录很短时引擎用 0 补足长度。
        if n == 0 || rest.is_empty() || (*control as i8) > 0 && rest.len() < n {
            return;
        }
        if (*control as i8) > 0 {
            out.extend_from_slice(&rest[..n]);
            data = &rest[n..];
        } else {
            out.resize(out.len() + n, rest[0]);
            data = &rest[1..];
        }
    }
}

fn scan_page(page: &[u8], relation_id: u16, found: &mut Vec<u64>) {
    primary_rows(page, relation_id, |record, _| found.push(record));
}

/// 一页上某表的各条记录的主体:记录号,以及它在页中的位置(记录头一定在页内)。记录号升序。
/// `page` 必须是一整页(长度为合法页大小)。
pub(crate) fn primary_rows(page: &[u8], relation_id: u16, mut each: impl FnMut(u64, usize)) {
    let word = |at: usize| u16::from_le_bytes([page[at], page[at + 1]]);
    if page[0] != PAGE_TYPE_DATA || word(20) != relation_id {
        return;
    }
    let sequence = i32::from_le_bytes([page[16], page[17], page[18], page[19]]);
    let Ok(sequence) = u64::try_from(sequence) else {
        return;
    };
    let per_page = max_records_per_page(page.len() as u16);
    let first = sequence * per_page;
    // 行号达到每页上限的目录项会冒充下一页的记录号;该上限也保证目录不越出页尾。
    let rows = u64::from(word(22)).min(per_page);
    for slot in 0..rows {
        let offset = word(DIR_START + 4 * slot as usize) as usize;
        if offset == 0 || offset + RECORD_HEADER_LEN > page.len() {
            continue;
        }
        let record_no = first + slot;
        if word(offset + 10) & NOT_PRIMARY == 0 && record_no <= MAX_RECORD_NO {
            each(record_no, offset);
        }
    }
}

/// 一条记录在它所在的页中是第几行。
pub(crate) fn line_of(record: u64, page_size: u16) -> u16 {
    (record % max_records_per_page(page_size)) as u16
}

/// 数据页的第 `line` 行在页中的范围,包括记录头。没有这一行,或者超出页尾时返回 None。
pub(crate) fn row(page: &[u8], line: u16) -> Option<Range<usize>> {
    let word = |at: usize| usize::from(u16::from_le_bytes([page[at], page[at + 1]]));
    let rows = (word(22) as u64).min(max_records_per_page(page.len() as u16));
    if page[0] != PAGE_TYPE_DATA || u64::from(line) >= rows {
        return None;
    }
    let entry = DIR_START + 4 * usize::from(line);
    let (offset, len) = (word(entry), word(entry + 2));
    (offset != 0 && len >= RECORD_HEADER_LEN && offset + len <= page.len()).then_some(offset..offset + len)
}

/// 数据页上的各行,包括旧版本、BLOB 等。
pub(crate) fn rows(page: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let most = max_records_per_page(page.len() as u16) as u16;
    (0..most).filter_map(|line| row(page, line))
}

/// 某表的一条记录的旧版本:第 `line` 行在页中的位置(记录头一定在页内)。那里不是旧版本时返回 None。
/// `page` 必须是一整页。
pub(crate) fn old_version(page: &[u8], relation: u16, line: u16) -> Option<usize> {
    let word = |at: usize| u16::from_le_bytes([page[at], page[at + 1]]);
    let rows = u64::from(word(22)).min(max_records_per_page(page.len() as u16));
    if page[0] != PAGE_TYPE_DATA || word(20) != relation || u64::from(line) >= rows {
        return None;
    }
    let offset = usize::from(word(DIR_START + 4 * usize::from(line)));
    (offset != 0 && offset + RECORD_HEADER_LEN <= page.len() && word(offset + 10) & NOT_PRIMARY == OLD_VERSION).then_some(offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PS: u16 = 1024;

    /// 行:(目录里的 offset, 记录头 flags)。offset 越界时不写记录头。
    fn data_page(sequence: i32, relation: u16, rows: &[(u16, u16)]) -> Vec<u8> {
        let mut p = vec![0u8; PS as usize];
        p[0] = 5;
        p[16..20].copy_from_slice(&sequence.to_le_bytes());
        p[20..22].copy_from_slice(&relation.to_le_bytes());
        p[22..24].copy_from_slice(&(rows.len() as u16).to_le_bytes());
        for (i, &(offset, flags)) in rows.iter().enumerate() {
            let e = 24 + 4 * i;
            p[e..e + 2].copy_from_slice(&offset.to_le_bytes());
            p[e + 2..e + 4].copy_from_slice(&20u16.to_le_bytes());
            let at = offset as usize + 10;
            if offset != 0 && at + 2 <= p.len() {
                p[at..at + 2].copy_from_slice(&flags.to_le_bytes());
            }
        }
        p
    }

    fn scan(bytes: Vec<u8>, relation: u16) -> Vec<u64> {
        candidate_records(&mut Cursor::new(bytes), PS, relation).unwrap()
    }

    /// `RDB$FILES` 中的一条记录,压缩后放在页中。
    fn files_page(shadow: u16, flags: u16) -> Vec<u8> {
        let mut p = data_page(0, RDB_FILES, &[(512, flags)]);
        // 4 字节空值标志、270 字节的 1、2 字节影子编号。
        let mut data = vec![4, 0xC0, 0, 0, 0, 0x80, 1, 0x80, 1, 0xF2, 1, 2];
        data.extend(shadow.to_le_bytes());
        p[525..525 + data.len()].copy_from_slice(&data);
        p[26..28].copy_from_slice(&(13 + data.len() as u16).to_le_bytes());
        p
    }

    fn shadow(bytes: Vec<u8>) -> bool {
        page_has_shadow(&bytes)
    }

    #[test]
    fn shadow_is_told_from_backup_difference_file() {
        assert!(shadow(files_page(1, 0)));
        assert!(!shadow(files_page(0, 0)));
        // 旧版本同样要看。
        assert!(shadow(files_page(1, 2)));
        assert!(!shadow(data_page(0, RDB_FILES, &[(512, 1)])));
        // 其他表的内容不看。
        assert!(!shadow(data_page(0, 128, &[(512, 0)])));
    }

    #[test]
    fn unreadable_file_records_count_as_shadow() {
        assert!(shadow(files_page(0, 32)));
        assert!(shadow(files_page(0, 8)));
        assert!(shadow(data_page(0, RDB_FILES, &[(1020, 0)])));
        let mut p = files_page(0, 0);
        p[525] = 0;
        assert!(shadow(p));
    }

    #[test]
    fn max_records() {
        assert_eq!(max_records_per_page(4096), 239);
        assert_eq!(max_records_per_page(8192), 480);
        assert_eq!(max_records_per_page(16384), 962);
        assert_eq!(max_records_per_page(0), 0);
    }

    #[test]
    fn db_key_layout() {
        assert_eq!(db_key(128, 0), [0x80, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(db_key(1, 0xFFFF_FFFF), [1, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(db_key(0x0201, MAX_RECORD_NO), [1, 2, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn scan_skips_non_primary_rows() {
        let rows = [(100, 0), (200, 2), (300, 4), (400, 16), (500, 8)];
        assert_eq!(scan(data_page(0, 128, &rows), 128), [0, 4]);
        // 空目录项。
        assert_eq!(scan(data_page(0, 128, &[(0, 0), (300, 0)]), 128), [1]);
        // 带 deleted 标志的仍是候选,除非它同时是旧版本。
        assert_eq!(scan(data_page(0, 128, &[(100, 1), (200, 1 | 2), (300, 0)]), 128), [0, 2]);
    }

    #[test]
    fn scan_survives_bad_offsets() {
        // 1011 + 13 == 1024 刚好放得下,1012 放不下。
        let rows = [(1011, 0), (1012, 0), (2000, 0), (u16::MAX, 0), (100, 0)];
        assert_eq!(scan(data_page(0, 128, &rows), 128), [0, 4]);
    }

    #[test]
    fn scan_survives_bad_row_count() {
        let mut p = data_page(0, 128, &[]);
        p[22..24].copy_from_slice(&u16::MAX.to_le_bytes());
        p[24..].fill(0x40); // 每个目录项和记录头都“有效”:offset 0x4040 越界
        assert_eq!(scan(p.clone(), 128), [] as [u64; 0]);
        // 目录项全部指向页内:行号仍不得超过每页上限,否则会与下一页的记录号混淆。
        for e in p[24..].chunks_exact_mut(4) {
            e.copy_from_slice(&[100, 0, 20, 0]);
        }
        p[110..112].fill(0);
        let found = scan(p, 128);
        assert_eq!(found.len() as u64, max_records_per_page(PS));
    }

    #[test]
    fn scan_picks_data_pages_of_the_relation() {
        let mut file = vec![0u8; PS as usize];
        file.extend(data_page(0, 129, &[(100, 0)]));
        file.extend(data_page(2, 128, &[(100, 0)]));
        let mut index_page = data_page(1, 128, &[(100, 0)]);
        index_page[0] = 7;
        file.extend(index_page);
        assert_eq!(scan(file, 128), [2 * max_records_per_page(PS)]);
    }

    #[test]
    fn data_pages_are_listed_in_order() {
        let mut file = vec![0u8; PS as usize];
        file.extend(data_page(3, 129, &[(100, 0)]));
        file.extend(data_page(2, 128, &[(100, 0)]));
        file.extend(data_page(0, 129, &[]));
        // 同一序号有两页:都列出,由使用者合并。
        file.extend(data_page(2, 128, &[(100, 0), (200, 0)]));
        file.extend(data_page(-1, 128, &[(100, 0)]));
        let mut index_page = data_page(1, 128, &[(100, 0)]);
        index_page[0] = 7;
        file.extend(index_page);
        file.extend_from_slice(&data_page(9, 128, &[(100, 0)])[..600]);
        let pages = data_pages(&mut Cursor::new(&file), PS, |_| Ok(())).unwrap();
        let found: Vec<_> = pages.iter().map(|p| (p.relation, p.sequence, p.page)).collect();
        assert_eq!(found, [(128, 2, 2), (128, 2, 4), (129, 0, 3), (129, 3, 1)]);

        let page = |n: usize| &file[n * PS as usize..][..PS as usize];
        let per = max_records_per_page(PS);
        assert_eq!(records_on(page(4), 128), [2 * per, 2 * per + 1]);
        assert_eq!(records_on(page(4), 129), [] as [u64; 0]);
        assert_eq!(records_on(page(6), 128), [] as [u64; 0]);
    }

    #[test]
    fn data_pages_reports_errors() {
        let mut file = data_page(0, 128, &[(100, 0)]);
        file.extend(data_page(1, 128, &[(100, 0)]));
        let e = data_pages(&mut FailsAfterFirstPage(Cursor::new(file)), PS, |_| Ok(())).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(23));
        assert_eq!(data_pages(&mut Cursor::new([0; 64]), 1000, |_| Ok(())).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn scan_skips_truncated_last_page() {
        let mut file = data_page(0, 128, &[(100, 0)]);
        file.extend_from_slice(&data_page(1, 128, &[(100, 0)])[..600]);
        assert_eq!(scan(file, 128), [0]);
        assert_eq!(scan(Vec::new(), 128), [] as [u64; 0]);
    }

    /// 第一页之后的读取都失败的文件。
    struct FailsAfterFirstPage(Cursor<Vec<u8>>);

    impl Read for FailsAfterFirstPage {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.position() >= u64::from(PS) {
                return Err(io::Error::from_raw_os_error(23));
            }
            self.0.read(buf)
        }
    }

    impl Seek for FailsAfterFirstPage {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn scan_reports_read_errors() {
        let mut file = data_page(0, 128, &[(100, 0)]);
        file.extend(data_page(1, 128, &[(100, 0)]));
        // 23 = ERROR_CRC,坏扇区。不能当成文件结束,否则后面的记录会无声消失。
        let e = candidate_records(&mut FailsAfterFirstPage(Cursor::new(file)), PS, 128).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(23));
    }

    #[test]
    fn scan_starts_at_the_beginning_of_the_file() {
        let mut f = Cursor::new(data_page(0, 128, &[(100, 0)]));
        f.set_position(500);
        assert_eq!(candidate_records(&mut f, PS, 128).unwrap(), [0]);
    }

    #[test]
    fn scan_sorts_and_dedups_record_numbers() {
        let mut file = data_page(1, 128, &[(100, 0), (200, 0)]);
        file.extend(data_page(0, 128, &[(100, 0)]));
        file.extend(data_page(1, 128, &[(100, 0)]));
        let per = max_records_per_page(PS);
        assert_eq!(scan(file, 128), [0, per, per + 1]);
    }

    #[test]
    fn scan_rejects_negative_sequence() {
        let mut file = data_page(-1, 128, &[(100, 0)]);
        file.extend(data_page(i32::MIN, 128, &[(100, 0)]));
        assert_eq!(scan(file, 128), [] as [u64; 0]);
    }

    #[test]
    fn scan_never_yields_record_numbers_beyond_db_key() {
        // 16K 页时,最大的页序号换算出的记录号超过 40 位。
        let mut p = data_page(i32::MAX, 128, &[(100, 0)]);
        p.resize(16384, 0);
        let found = candidate_records(&mut Cursor::new(p), 16384, 128).unwrap();
        assert_eq!(found, [] as [u64; 0]);
    }

    #[test]
    fn scan_rejects_bad_page_size() {
        for size in [0, 1, 27, 1000] {
            let e = candidate_records(&mut Cursor::new(vec![0; 64]), size, 128).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{size}");
        }
    }
}
