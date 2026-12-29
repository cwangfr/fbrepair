//! 直接改写文件,制造已知的损坏。

use std::{
    fs::{self, OpenOptions},
    io::{Cursor, Seek, SeekFrom, Write},
    ops::Range,
    path::Path,
};

use fbrepair::{
    fb::db::{Db, Value},
    rawpage::{candidate_records, db_key, max_records_per_page},
};

use super::{
    fixture::{tables, Table},
    open,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Damage {
    /// 一个索引页换成少一项的版本。页本身合法,数据完好。
    IndexGarbage,
    /// 索引页的页头以后全部是乱码。**会让引擎读到页外,可能使整个进程崩溃**,只能在 worker 中打开。
    IndexCrash,
    DataPageZeroed,
    /// 一条记录的压缩数据写乱:解压时越界,触发引擎内部错误。
    DataPageRowBad,
    PointerPageZeroed,
    /// 最后一个事务页清零。
    TipZeroed,
    /// 去掉文件末尾的四分之一。
    Truncated,
    /// 仅限 `PRODUCTS`:编号最大的产品,主键改成编号最小的产品的。
    DuplicateKey,
    /// 仅限 `ORDERS`:一个订单的产品改成不存在的。
    OrphanForeignKey,
    HeaderZeroed,
    /// `RDB$RELATIONS` 中含有这张表定义的页清零。
    SystemTableZeroed,
}

#[derive(Debug)]
pub struct Lost {
    /// 被改写或去掉的页。
    pub pages: Vec<u32>,
    /// 因此读不出、或内容与 `Fixture::expected` 不同的行,以其中的主键表示。不能事先知道时为 `None`。
    pub rows: Option<Vec<i64>>,
    /// 行本身不在这些页上,但有 BLOB 存放在上面:行能读出,BLOB 读不出。`rows` 为 `None` 时为空。
    pub blobs: Vec<i64>,
}

const TIP_PAGE: u8 = 3;
const POINTER_PAGE: u8 = 4;
const DATA_PAGE: u8 = 5;
const INDEX_PAGE: u8 = 7;
const BLOB_PAGE: u8 = 8;
const RDB_RELATIONS: u16 = 6;

const RECORD_HEADER_LEN: usize = 13;
// 记录头中的标志。
const DELETED: u16 = 1;
const CHAIN: u16 = 2;
const FRAGMENT: u16 = 4;
const BLOB: u16 = 16;

/// 损坏数据库中的一张表。数据库必须是刚由 `build` 建好的、没有影子文件,并且没有打开。
///
/// 引擎只打开副本:每次连接和每个事务都会改动文件,会使损坏的位置与预期不同。
pub fn inflict(path: &Path, table: &str, damage: Damage) -> Lost {
    assert!(!path.with_extension("SHD").exists(), "副本会写入原库的影子文件");
    let raw = Raw::read(path);
    let copy = path.with_extension("TMP");
    fs::copy(path, &copy).unwrap();
    let db = open(copy.to_str().unwrap());
    let table = tables(&db).into_iter().find(|t| t.name == table).unwrap_or_else(|| panic!("没有表 {table}"));
    let source = Source { raw: &raw, db: &db, table: &table, records: raw.records(table.id) };
    let zero = vec![0u8; raw.page_size];
    let lost = |page, rows| Lost { pages: vec![page], rows, blobs: Vec::new() };

    let (lost, content) = match damage {
        Damage::IndexGarbage => {
            let (page, content) = index_page_missing_an_entry(&source, path);
            (lost(page, Some(Vec::new())), content)
        }
        Damage::IndexCrash => {
            let page = raw.index_leaves(table.id)[0];
            let mut content = raw.page(page).to_vec();
            content[34..].fill(0xA5);
            (lost(page, Some(Vec::new())), content)
        }
        Damage::DataPageZeroed => (source.stored_on(vec![raw.middle_data_page(table.id)]), zero),
        Damage::DataPageRowBad => {
            let page = raw.middle_data_page(table.id);
            let records = raw.records_on(page, table.id);
            let record = records[records.len() / 2];
            let mut content = raw.page(page).to_vec();
            // 每两个字节表示“下一个字节重复 128 次”。
            content[raw.record_data(page, record)].fill(0x80);
            (lost(page, Some(vec![source.key(record)])), content)
        }
        Damage::PointerPageZeroed => {
            // 任何一个指针页读不出,引擎就读不出整张表,哪怕表有多个指针页,数据页也都完好。
            let pages = vec![raw.pointer_pages(table.id)[0]];
            (Lost { pages, ..source.stored_on(raw.data_pages(table.id)) }, zero)
        }
        Damage::TipZeroed => (lost(*raw.of_type(TIP_PAGE).last().unwrap(), None), zero),
        Damage::Truncated => {
            let pages: Vec<u32> = (raw.count() - raw.count() / 4..raw.count()).collect();
            let gone = |page: &u32| pages.contains(page);
            // 去掉指针页影响更大;BLOB 页上没有表号。这两种情况不能只看数据页。
            let known = !raw.pointer_pages(table.id).iter().any(gone)
                && !(table.has_blobs() && raw.of_type(BLOB_PAGE).iter().any(gone));
            let mut lost = source.stored_on(pages);
            if !known {
                (lost.rows, lost.blobs) = (None, Vec::new());
            }
            (lost, Vec::new())
        }
        Damage::DuplicateKey => {
            assert_eq!(table.name, "PRODUCTS");
            let first = source.code("SELECT FIRST 1 CODE FROM PRODUCTS ORDER BY CODE", &[]);
            let last = source.code("SELECT FIRST 1 CODE FROM PRODUCTS ORDER BY CODE DESC", &[]);
            source.replace_code(&last, &first)
        }
        Damage::OrphanForeignKey => {
            assert_eq!(table.name, "ORDERS");
            let code = source.code("SELECT PRODUCT_CODE FROM ORDERS WHERE ID = 1", &[]);
            source.replace_code(&code, b"Z9Y8X7W6")
        }
        Damage::HeaderZeroed => (lost(0, None), zero),
        Damage::SystemTableZeroed => {
            let sql = "SELECT RDB$DB_KEY FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = ?";
            let defined_at = source.code(sql, &[Value::Bytes(table.name.clone().into_bytes())]);
            let defines = |&page: &u32| {
                raw.records_on(page, RDB_RELATIONS).iter().any(|&r| db_key(RDB_RELATIONS, r) == defined_at)
            };
            (lost(raw.data_pages(RDB_RELATIONS).into_iter().find(defines).unwrap(), None), zero)
        }
    };
    db.close().unwrap();
    fs::remove_file(&copy).unwrap();

    let at = u64::from(lost.pages[0]) * raw.page_size as u64;
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    if damage == Damage::Truncated {
        file.set_len(at).unwrap();
    } else {
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(&content).unwrap();
    }
    lost
}

/// 让一条记录的旧版本指向它自己:引擎读到这里会一直循环。
pub fn endless_loop(path: &Path, table: &str) {
    let db = open(path.to_str().unwrap());
    let id = tables(&db).into_iter().find(|t| t.name == table).unwrap().id;
    db.close().unwrap();
    let raw = Raw::read(path);
    let page = raw.middle_data_page(id);
    let start = raw.record_data(page, raw.records_on(page, id)[0]).start - RECORD_HEADER_LEN;
    let line = (0..usize::from(raw.word(page, 22)))
        .find(|i| usize::from(raw.word(page, 24 + 4 * i)) == start)
        .unwrap() as u16;
    let mut content = raw.page(page).to_vec();
    content[start..start + 4].copy_from_slice(&0x00ff_ffffu32.to_le_bytes());
    content[start + 4..start + 8].copy_from_slice(&page.to_le_bytes());
    content[start + 8..start + 10].copy_from_slice(&line.to_le_bytes());
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(u64::from(page) * raw.page_size as u64)).unwrap();
    file.write_all(&content).unwrap();
}

/// 清除指针页中指向中间一个数据页的一项:引擎再也找不到这一页,也不报错。返回这一页上的记录数。
pub fn hide_data_page(path: &Path, table: &str) -> usize {
    let db = open(path.to_str().unwrap());
    let id = tables(&db).into_iter().find(|t| t.name == table).unwrap().id;
    db.close().unwrap();
    let raw = Raw::read(path);
    let page = raw.middle_data_page(id);
    let pointers = raw.pointer_pages(id).into_iter();
    let mut slots = pointers.flat_map(|p| (0..usize::from(raw.word(p, 24))).map(move |i| p as usize * raw.page_size + 32 + 4 * i));
    let slot = slots.find(|&at| raw.bytes[at..at + 4] == page.to_le_bytes()).unwrap();
    let mut bytes = raw.bytes.clone();
    bytes[slot..slot + 4].fill(0);
    fs::write(path, bytes).unwrap();
    raw.records_on(page, id).len()
}

/// 指针页的一项在文件中的位置。`slot` 是数据页的序号。
fn slot_at(raw: &Raw, table: u16, slot: u32) -> usize {
    let per_page = (raw.page_size as u32 - 32) * 8 / 34;
    let page = raw.pointer_pages(table).into_iter().find(|&p| raw.sequence(p) == u64::from(slot / per_page)).expect("没有这个指针页");
    page as usize * raw.page_size + 32 + 4 * (slot % per_page) as usize
}

/// 损坏 `table` 的指针页,数据页都完好。`other` 是另一张表。它们都是表的编号。
///
/// 返回引擎因此读不到的记录数(整张表都读不出来时没有意义),以及重复读出的、别的表的记录数。
pub fn damage_directory(path: &Path, table: u16, other: u16, how: &str) -> (usize, usize) {
    let raw = Raw::read(path);
    let mut bytes = raw.bytes.clone();
    let pointers = raw.pointer_pages(table);
    let rows = |page: u32| raw.records_on(page, raw.word(page, 20)).len();
    // 两个相邻的、有记录的数据页。
    let middle = raw.middle_data_page(table);
    let first = raw.sequence(middle) as u32;
    let next = raw.data_pages(table).into_iter().find(|&p| raw.sequence(p) == u64::from(first) + 1).unwrap();
    let mut set = |at: usize, page: u32| bytes[at..at + 4].copy_from_slice(&page.to_le_bytes());
    let at = |slot| slot_at(&raw, table, slot);
    let result = match how {
        "empty" => {
            set(at(first), 0);
            (rows(middle), 0)
        }
        "foreign" => {
            let page = raw.middle_data_page(other);
            set(at(first), page);
            (rows(middle), rows(page))
        }
        "twice" => {
            set(at(first + 1), middle);
            (rows(next), rows(middle))
        }
        "swapped" => {
            set(at(first), next);
            set(at(first + 1), middle);
            (0, 0)
        }
        // 只有 BLOB 的一页。
        "blob" => {
            let only_blobs = |&&p: &&u32| !raw.flags(p).is_empty() && raw.flags(p).iter().all(|f| f & BLOB != 0);
            let page = *raw.data_pages(table).iter().filter(only_blobs).nth(3).expect("没有只存放 BLOB 的页");
            set(at(raw.sequence(page) as u32), 0);
            (0, 0)
        }
        // 最后一个指针页的项数少了 5。
        "count" => {
            let last = *pointers.last().unwrap();
            let (count, start) = (raw.word(last, 24), last as usize * raw.page_size);
            assert!(count > 5);
            bytes[start + 24..start + 26].copy_from_slice(&(count - 5).to_le_bytes());
            let hidden = (count - 5..count).map(|i| start + 32 + 4 * usize::from(i));
            (hidden.map(|at| rows(u32::from_le_bytes(raw.bytes[at..at + 4].try_into().unwrap()))).sum(), 0)
        }
        _ => {
            let (how, n) = how.split_at(how.len() - 1);
            let page = pointers[n.parse::<usize>().unwrap()] as usize;
            let content = match how {
                "zeroed" => vec![0; raw.page_size],
                // 本应写到别处的一页写到了这里。
                "data" => raw.page(middle).to_vec(),
                "tip" => raw.page(raw.of_type(TIP_PAGE)[0]).to_vec(),
                "pointer" => raw.page(raw.pointer_pages(other)[0]).to_vec(),
                _ => panic!("未知的损坏 {how}"),
            };
            bytes[page * raw.page_size..][..raw.page_size].copy_from_slice(&content);
            (0, 0)
        }
    };
    fs::write(path, bytes).unwrap();
    result
}

/// 在另一个副本中删除最后一行,取删除后的主键索引页。它比原来的页少一项,放回原处后就缺了这一行。
fn index_page_missing_an_entry(source: &Source, path: &Path) -> (u32, Vec<u8>) {
    let Source { raw, table, records, .. } = source;
    let copy = &path.with_extension("TM2");
    fs::copy(path, copy).unwrap();
    let copy_path = copy.to_str().unwrap();
    let db = open(copy_path);
    let last = Value::Bytes(db_key(table.id, *records.last().unwrap()).to_vec());
    db.query(&format!("DELETE FROM {} WHERE RDB$DB_KEY = ?", table.ident), &[last]).unwrap();
    db.close().unwrap();
    // 重新读取整张表时,引擎才清除已删除的行和它的索引项。
    let db = open(copy_path);
    table.read_raw(&db).unwrap();
    db.close().unwrap();
    let changed_raw = Raw::read(copy);
    fs::remove_file(copy).unwrap();
    // 页头 16 字节中有修改次数,不比较。
    let changed = |&page: &u32| raw.page(page)[16..] != changed_raw.page(page)[16..];
    let page = raw.index_leaves(table.id).into_iter().find(changed).expect("索引项没有清除");
    (page, changed_raw.page(page).to_vec())
}

/// 损坏之前的一张表:文件内容,以及经引擎读取的途径。
struct Source<'a> {
    raw: &'a Raw,
    db: &'a Db<'a>,
    table: &'a Table,
    /// 全部候选记录号。
    records: Vec<u64>,
}

impl Source<'_> {
    /// 一条记录在 `Fixture::expected` 中的主键。
    fn key(&self, record: u64) -> i64 {
        let row = self.table.read_by_db_key(self.db, db_key(self.table.id, record)).unwrap().unwrap();
        // 没有主键的表以顺序号代替。
        self.table.key(&row).unwrap_or_else(|| self.records.binary_search(&record).unwrap() as i64)
    }

    /// 存放在这些页上的行和 BLOB。
    fn stored_on(&self, pages: Vec<u32>) -> Lost {
        let Source { raw, table, .. } = self;
        let data: Vec<u32> = raw.data_pages(table.id).into_iter().filter(|p| pages.contains(p)).collect();
        // 页上有别处记录的一部分或旧版本时,只看页内的主记录不够。
        if data.iter().any(|&p| raw.flags(p).iter().any(|f| f & (CHAIN | FRAGMENT) != 0)) {
            return Lost { pages, rows: None, blobs: Vec::new() };
        }
        let on_pages: Vec<u64> = data.iter().flat_map(|&p| raw.records_on(p, table.id)).collect();
        let rows: Vec<i64> = on_pages.iter().map(|&r| self.key(r)).collect();
        let sequences: Vec<u64> = data.iter().map(|&p| raw.sequence(p)).collect();
        let mut blobs = Vec::new();
        if table.has_blobs() {
            for row in table.read_raw(self.db).unwrap() {
                let key = table.key(&row).unwrap();
                let here = |&id: &i64| sequences.contains(&(blob_record(id) / raw.per_page()));
                if table.blob_ids(&row).iter().any(here) && !rows.contains(&key) {
                    blobs.push(key);
                }
            }
        }
        Lost { pages, rows: Some(rows), blobs }
    }

    /// 查询一个 8 字节的值。
    fn code(&self, sql: &str, params: &[Value]) -> [u8; 8] {
        match &self.db.query(sql, params).unwrap()[..] {
            [row] => match &row[0] {
                Value::Bytes(b) => b[..].try_into().unwrap(),
                other => panic!("{other:?}"),
            },
            rows => panic!("{sql}: {} 行", rows.len()),
        }
    }

    /// 把第一条含有 `old` 的记录中的它换成 `new`。
    fn replace_code(&self, old: &[u8; 8], new: &[u8; 8]) -> (Lost, Vec<u8>) {
        let Source { raw, table, .. } = self;
        for page in raw.data_pages(table.id) {
            for record in raw.records_on(page, table.id) {
                let data = raw.record_data(page, record);
                let Some(at) = raw.page(page)[data.clone()].windows(8).position(|w| w == old) else { continue };
                let mut content = raw.page(page).to_vec();
                content[data.start + at..][..8].copy_from_slice(new);
                let lost = Lost { pages: vec![page], rows: Some(vec![self.key(record)]), blobs: Vec::new() };
                return (lost, content);
            }
        }
        panic!("没有记录含有 {old:?}");
    }
}

/// BLOB 标识中的记录号。布局与 DB_KEY 相同,但记录号不加一。
fn blob_record(id: i64) -> u64 {
    let b = id.to_le_bytes();
    u64::from(b[3]) << 32 | u64::from(u32::from_le_bytes([b[4], b[5], b[6], b[7]]))
}

/// 整个文件的内容。
pub struct Raw {
    pub bytes: Vec<u8>,
    pub page_size: usize,
}

impl Raw {
    pub fn read(path: &Path) -> Raw {
        let bytes = fs::read(path).unwrap();
        let page_size = u16::from_le_bytes([bytes[16], bytes[17]]).into();
        Raw { bytes, page_size }
    }

    pub fn count(&self) -> u32 {
        (self.bytes.len() / self.page_size) as u32
    }

    pub fn page(&self, page: u32) -> &[u8] {
        &self.bytes[page as usize * self.page_size..][..self.page_size]
    }

    pub fn word(&self, page: u32, at: usize) -> u16 {
        u16::from_le_bytes([self.page(page)[at], self.page(page)[at + 1]])
    }

    pub fn of_type(&self, page_type: u8) -> Vec<u32> {
        (0..self.count()).filter(|&p| self.page(p)[0] == page_type).collect()
    }

    /// 属于一张表的某类页。`at` 是这类页中表号的偏移。
    pub fn of_table(&self, page_type: u8, at: usize, table: u16) -> Vec<u32> {
        self.of_type(page_type).into_iter().filter(|&p| self.word(p, at) == table).collect()
    }

    /// 全部数据页,包括只有 BLOB 或记录片段的。
    pub fn data_pages(&self, table: u16) -> Vec<u32> {
        self.of_table(DATA_PAGE, 20, table)
    }

    pub fn middle_data_page(&self, table: u16) -> u32 {
        let mut pages = self.data_pages(table);
        pages.retain(|&p| !self.records_on(p, table).is_empty());
        pages[pages.len() / 2]
    }

    pub fn pointer_pages(&self, table: u16) -> Vec<u32> {
        self.of_table(POINTER_PAGE, 26, table)
    }

    /// 编号最小的索引(主键)的叶页。
    pub fn index_leaves(&self, table: u16) -> Vec<u32> {
        let mut leaves = self.of_table(INDEX_PAGE, 28, table);
        leaves.retain(|&p| self.page(p)[33] == 0);
        let first = leaves.iter().map(|&p| self.page(p)[32]).min().expect("这张表没有索引");
        leaves.retain(|&p| self.page(p)[32] == first);
        leaves
    }

    pub fn per_page(&self) -> u64 {
        max_records_per_page(self.page_size as u16)
    }

    pub fn sequence(&self, data_page: u32) -> u64 {
        u32::from_le_bytes(self.page(data_page)[16..20].try_into().unwrap()).into()
    }

    /// 一张表的全部候选记录号。
    pub fn records(&self, table: u16) -> Vec<u64> {
        candidate_records(&mut Cursor::new(&self.bytes), self.page_size as u16, table).unwrap()
    }

    pub fn records_on(&self, page: u32, table: u16) -> Vec<u64> {
        candidate_records(&mut Cursor::new(self.page(page)), self.page_size as u16, table).unwrap()
    }

    /// 一条记录的压缩数据在页内的位置。
    pub fn record_data(&self, page: u32, record: u64) -> Range<usize> {
        let entry = 24 + 4 * (record % self.per_page()) as usize;
        let offset = usize::from(self.word(page, entry));
        offset + RECORD_HEADER_LEN..offset + usize::from(self.word(page, entry + 2))
    }

    /// 带有“已删除”标志的记录数。
    pub fn deleted(&self, table: u16) -> usize {
        self.data_pages(table).iter().flat_map(|&p| self.flags(p)).filter(|f| f & DELETED != 0).count()
    }

    /// 数据页上每一项的记录标志。
    pub fn flags(&self, page: u32) -> Vec<u16> {
        let offsets = (0..usize::from(self.word(page, 22))).map(|i| usize::from(self.word(page, 24 + 4 * i)));
        offsets.filter(|&o| o != 0).map(|o| self.word(page, o + 10)).collect()
    }
}
