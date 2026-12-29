//! 不经过引擎扫描数据页,找出某表可能存在的记录号。
//! 文件可能已损坏,页里的每个数都不可信。

use std::io::{self, Read, Seek, SeekFrom};

use crate::header::valid_page_size;

const PAGE_TYPE_DATA: u8 = 5;
/// 数据页行目录的起点,每项为 offset u16、length u16。
const DIR_START: usize = 24;
/// 记录头长度(到行数据为止)。
const RECORD_HEADER_LEN: usize = 13;
/// chain、fragment、blob:这些行不是一条记录的主体。
///
/// deleted(1)不在其中:删除它的事务可能没有提交(程序崩溃、断电),那么这一行仍然有效。
/// 真正删除了的,引擎按 DB_KEY 查询时会说没有这一行。
const NOT_PRIMARY: u16 = 2 | 4 | 16;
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

/// 扫描整个文件,返回某表的候选记录号,升序去重。
/// 末尾不足一页的部分忽略。内存不足时返回错误,而不是让 32 位进程中止。
pub fn candidate_records(
    f: &mut (impl Read + Seek),
    page_size: u16,
    relation_id: u16,
) -> io::Result<Vec<u64>> {
    if !valid_page_size(page_size) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "页大小无效"));
    }
    f.seek(SeekFrom::Start(0))?;
    let mut page = vec![0u8; page_size as usize];
    let mut found = Vec::new();
    loop {
        match f.read_exact(&mut page) {
            Ok(()) => {
                // 一页最多加入这么多项,scan_page 不会再分配内存。
                let most = max_records_per_page(page_size) as usize;
                found.try_reserve(most).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
                scan_page(&page, relation_id, &mut found);
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// `page` 必须是一整页(长度为合法页大小)。
fn scan_page(page: &[u8], relation_id: u16, found: &mut Vec<u64>) {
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
            found.push(record_no);
        }
    }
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
